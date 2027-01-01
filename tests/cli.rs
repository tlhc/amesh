#[path = "cli/platform/mod.rs"]
mod platform;

use platform::*;

#[path = "cli/codex_receipts.rs"]
mod codex_receipts_tests;

#[path = "cli/opencode.rs"]
mod opencode_tests;

/* Linux permits non-UTF-8 names on the filesystem. */
#[cfg(target_os = "linux")]
#[path = "cli/native_paths.rs"]
mod native_paths_tests;

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/* how long a test waits for what must happen: only a hang lasts this long, so the limit never
measures the machine. A slower way to the same result has to take longer than this, or it
stands in for the one under test */
const STUCK: Duration = Duration::from_secs(120);

/* how long a test watches for what must not come: a window too short can only miss a fault,
never report one */
const QUIET: Duration = Duration::from_secs(2);

/* takes the body a stand-in for the hub has no use for. amesh sends a body in a write of its own:
a stand-in that answers before it has come closes the connection on it, and Windows then drops the
answer amesh had not read yet */
type WholeRequest = axum::body::Bytes;

/* limits of a few seconds written out on the spot failed on slow runners again and again. What
must happen is waited for with STUCK; a window in which nothing may come is QUIET or has a name.
This is a search for the usual forms, not a proof that there is no other one */
#[test]
fn no_test_writes_out_a_time_limit() {
    fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                walk(&path, found);
            } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
                found.push(path);
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    walk(&root.join("src"), &mut files);
    files.retain(|file| {
        let place = file.strip_prefix(root).unwrap().to_string_lossy();
        place.contains("tests")
    });
    walk(&root.join("tests"), &mut files);
    assert!(files.len() > 50, "the walk found the tests: {files:?}");
    let mut written_out = Vec::new();
    for file in files {
        let text = fs::read_to_string(&file).unwrap();
        let lines = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"));
        let code: String = lines
            .collect::<Vec<_>>()
            .join("\n")
            .split("/*")
            .map(|part| part.split_once("*/").map_or(part, |(_, code)| code))
            .collect();
        let text: String = code.replace("std::time::", "").split_whitespace().collect();
        let parts: Vec<_> = text.split("Duration::from_").collect();
        for pair in parts.windows(2) {
            let limit = ["timeout(", "timeout(Some(", "now()+", "<", "<="]
                .iter()
                .any(|before| pair[0].ends_with(before));
            let number = pair[1].split('(').nth(1).unwrap_or_default();
            if limit && number.starts_with(|c: char| c.is_ascii_digit()) {
                let shown: String = pair[1].chars().take(30).collect();
                written_out.push(format!("{}: {shown}", file.display()));
            }
        }
    }
    assert!(written_out.is_empty(), "{}", written_out.join("\n"));
}

fn previous_amesh(root: &Path) -> String {
    if cfg!(windows) {
        root.join("old dir")
            .join("amesh")
            .to_str()
            .unwrap()
            .to_owned()
    } else {
        "/old dir/amesh".to_owned()
    }
}

fn checked_hook_line(line: &str, executable: &Path, words: &str) -> String {
    let word = line
        .strip_suffix(&format!(" hook {words}"))
        .unwrap_or_else(|| panic!("unexpected hook line: {line}"));
    let program = if cfg!(windows) {
        word.strip_prefix("& '")
            .and_then(|word| word.strip_suffix("'"))
            .map(|word| word.replace("''", "'"))
            .unwrap_or_else(|| word.to_owned())
    } else {
        assert_eq!(word, format!("'{}'", executable.display()));
        word.strip_prefix("'")
            .and_then(|word| word.strip_suffix("'"))
            .unwrap()
            .to_owned()
    };
    assert_eq!(
        fs::canonicalize(&program).unwrap(),
        fs::canonicalize(executable).unwrap(),
        "{line}"
    );
    if cfg!(windows) {
        assert!(
            !program.starts_with(r"\\?\"),
            "verbatim hook path: {program}"
        );
        assert!(
            !program.contains('/'),
            "forward slash in hook path: {program}"
        );
    }
    line.to_owned()
}

#[test]
fn cli_reports_the_build_version_without_a_hub() {
    let output = Command::new(env!("CARGO_BIN_EXE_amesh"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        concat!("amesh ", env!("CARGO_PKG_VERSION"))
    );
}

fn refused_agent_dir(sandbox: &Sandbox, value: &str) {
    let agent = sandbox.root.join("agent");
    fs::create_dir_all(agent.join("extensions")).unwrap();
    fs::create_dir_all(agent.join("amesh-inbox")).unwrap();
    fs::write(agent.join("extensions/amesh.ts"), "existing extension").unwrap();
    fs::write(agent.join("mcp.json"), "existing config").unwrap();
    fs::write(agent.join("amesh-inbox/held.jsonl"), "existing inbox").unwrap();
    let before = tree_of(&sandbox.root);
    let output = sandbox.run_text(&["setup", "pi"], "", &[("PI_CODING_AGENT_DIR", value)]);
    assert!(
        !output.status.success(),
        "{value} must be refused: {output:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    /* the message quotes the value with Debug, which is what shows a tab or a newline at its
    ends; on Windows that doubles the backslashes, so compare that form */
    assert!(
        stderr.contains("PI_CODING_AGENT_DIR") && stderr.contains(&format!("{value:?}")),
        "{value}: {stderr}"
    );
    assert_eq!(
        tree_of(&sandbox.root),
        before,
        "{value} wrote something under the sandbox"
    );
}

fn tree_of(root: &Path) -> Vec<(PathBuf, String)> {
    use sha2::{Digest, Sha256};
    fn walk(path: &Path, seen: &mut Vec<(PathBuf, String)>) {
        for entry in fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            let child = entry.path();
            let kind = entry.file_type().unwrap();
            let content = if kind.is_symlink() {
                format!("link:{:?}", fs::read_link(&child).unwrap())
            } else if kind.is_file() {
                format!("file:{:x}", Sha256::digest(fs::read(&child).unwrap()))
            } else {
                "directory".to_string()
            };
            seen.push((child.clone(), content));
            if kind.is_dir() {
                walk(&child, seen);
            }
        }
    }
    let mut seen = Vec::new();
    walk(root, &mut seen);
    seen.sort();
    seen
}

#[test]
fn setup_pi_writes_where_pi_looks_for_an_absolute_agent_dir() {
    let sandbox = Sandbox::new();
    let agent = sandbox.root.join("agent");
    let output = sandbox.run_text(
        &["setup", "pi"],
        "",
        &[("PI_CODING_AGENT_DIR", agent.to_str().unwrap())],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(agent.join("extensions/amesh.ts").is_file());
}

fn gc_with_unusable_agent_dir(sandbox: &Sandbox) -> (Output, PathBuf, TcpListener) {
    let dir = sandbox.root.join(".amesh");
    fs::create_dir_all(&dir).unwrap();
    let candidate = dir.join("hook-ws-amesh-cli-audit.log");
    fs::write(&candidate, "stale").unwrap();
    let hub = TcpListener::bind("127.0.0.1:0").unwrap();
    hub.set_nonblocking(true).unwrap();
    let bind = hub.local_addr().unwrap().to_string();
    let output = sandbox
        .command()
        .args(["gc", "--apply", "true"])
        .env_remove("AMESH_STATE")
        .env("AMESH_BIND", &bind)
        .env("PI_CODING_AGENT_DIR", "relative-agent")
        .output()
        .unwrap();
    (output, candidate, hub)
}

#[test]
fn gc_rejects_unusable_agent_dir_before_removing() {
    let sandbox = Sandbox::new();
    let (output, candidate, _hub) = gc_with_unusable_agent_dir(&sandbox);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(stderr.contains("PI_CODING_AGENT_DIR"), "{stderr}");
    assert_eq!(fs::read(&candidate).unwrap(), b"stale");
}

#[test]
fn gc_rejects_unusable_agent_dir_before_contacting_hub() {
    let sandbox = Sandbox::new();
    let (output, _candidate, hub) = gc_with_unusable_agent_dir(&sandbox);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(stderr.contains("PI_CODING_AGENT_DIR"), "{stderr}");
    assert_eq!(
        hub.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn doctor_rejects_unusable_agent_dir_before_contacting_hub() {
    let sandbox = Sandbox::new();
    let hub = TcpListener::bind("127.0.0.1:0").unwrap();
    hub.set_nonblocking(true).unwrap();
    let output = sandbox
        .command()
        .arg("doctor")
        .env("AMESH_BIND", hub.local_addr().unwrap().to_string())
        .env("PI_CODING_AGENT_DIR", "relative-agent")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(stderr.contains("PI_CODING_AGENT_DIR"), "{stderr}");
    assert_eq!(
        hub.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

fn all_runtimes_with_invalid_pi(action: &str) {
    let sandbox = Sandbox::new();
    let old = sandbox
        .root
        .join("earlier")
        .join(sandbox.amesh().file_name().unwrap());
    fs::create_dir(old.parent().unwrap()).unwrap();
    stage_executable(&sandbox.amesh(), &old).unwrap();
    let hooks = sandbox.root.join(".claude/settings.json");
    let extension = sandbox.root.join(".pi/agent/extensions/amesh.ts");
    assert!(sandbox
        .command_for(&old)
        .args(["setup", "pi"])
        .status()
        .unwrap()
        .success());
    let pi = fs::read(&extension).unwrap();
    if action != "setup" {
        assert!(sandbox
            .command_for(&old)
            .args(["setup", "claude-code"])
            .status()
            .unwrap()
            .success());
    }
    let args = match action {
        "setup" => vec!["setup"],
        "update" => vec!["setup", "--from", old.to_str().unwrap()],
        "uninstall" => vec!["uninstall", "--apply", "true"],
        _ => unreachable!(),
    };
    let output = sandbox.run_text(&args, "", &[("PI_CODING_AGENT_DIR", "relative-agent")]);
    assert!(output.status.success(), "{output:?}");
    let warning = String::from_utf8_lossy(&output.stderr);
    assert!(
        warning.contains("PI_CODING_AGENT_DIR") && warning.contains("amesh setup pi"),
        "{warning}"
    );
    assert_eq!(fs::read(extension).unwrap(), pi);
    assert!(!sandbox.root.join("relative-agent").exists());
    let settings = fs::read_to_string(hooks).unwrap();
    assert!(!settings.contains("earlier"), "{settings}");
    assert_eq!(
        settings.contains("--backend=claude-code"),
        action != "uninstall",
        "{settings}"
    );
}

#[test]
fn setup_all_skips_invalid_pi() {
    all_runtimes_with_invalid_pi("setup");
}

/* Windows setup --from also visits the account's known Codex profile. */
#[cfg(unix)]
#[test]
fn update_all_skips_invalid_pi() {
    all_runtimes_with_invalid_pi("update");
}

#[test]
fn uninstall_all_skips_invalid_pi() {
    all_runtimes_with_invalid_pi("uninstall");
}

#[test]
fn setup_from_rejects_unusable_agent_dir_before_writing() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.to_str().unwrap();
    assert!(sandbox
        .run(&["setup", "pi", "--home", root], None)
        .status
        .success());
    let before = tree_of(&sandbox.root);
    let binary = sandbox.amesh();
    let output = sandbox.run_text(
        &["setup", "pi", "--from", binary.to_str().unwrap()],
        "",
        &[("PI_CODING_AGENT_DIR", "relative-agent")],
    );
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("PI_CODING_AGENT_DIR"));
    assert_eq!(tree_of(&sandbox.root), before);
}

#[test]
fn uninstall_rejects_unusable_agent_dir_before_writing() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.to_str().unwrap();
    assert!(sandbox
        .run(&["setup", "pi", "--home", root], None)
        .status
        .success());
    let before = tree_of(&sandbox.root);
    let output = sandbox.run_text(
        &["uninstall", "pi", "--apply", "true"],
        "",
        &[("PI_CODING_AGENT_DIR", "relative-agent")],
    );
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("PI_CODING_AGENT_DIR"));
    assert_eq!(tree_of(&sandbox.root), before);
}

#[test]
fn hub_reports_unusable_agent_dir_and_keeps_serving() {
    let sandbox = Sandbox::new();
    let inbox = sandbox.root.join(".pi/agent/amesh-inbox");
    fs::create_dir_all(&inbox).unwrap();
    let record = inbox.join("held.jsonl");
    fs::write(&record, "").unwrap();
    let mut child = sandbox
        .command()
        .arg("serve")
        .env_remove("AMESH_STATE")
        .env("PI_CODING_AGENT_DIR", "relative-agent")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + STUCK;
    while health_name(&sandbox.bind).is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let healthy = health_name(&sandbox.bind).is_some();
    child.kill().unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(healthy, "{stderr}");
    assert!(
        stderr.contains("not sweeping the pi inbox") && stderr.contains("PI_CODING_AGENT_DIR"),
        "{stderr}"
    );
    assert!(record.exists());
}

#[test]
fn setup_pi_refuses_an_agent_dir_with_trailing_bom() {
    let sandbox = Sandbox::new();
    refused_agent_dir(
        &sandbox,
        &format!("{}\u{feff}", sandbox.root.join("agent").display()),
    );
}

#[test]
fn setup_pi_refuses_an_agent_dir_with_surrounding_whitespace() {
    let sandbox = Sandbox::new();
    refused_agent_dir(
        &sandbox,
        &format!("{} ", sandbox.root.join("agent").display()),
    );
}

#[test]
fn setup_pi_refuses_a_relative_agent_dir() {
    let sandbox = Sandbox::new();
    refused_agent_dir(&sandbox, "relative-agent");
}

#[test]
fn setup_pi_refuses_a_file_url_agent_dir() {
    let sandbox = Sandbox::new();
    refused_agent_dir(
        &sandbox,
        &format!("file://{}", sandbox.root.join("agent").display()),
    );
}

#[test]
fn setup_pi_refuses_a_user_tilde_agent_dir() {
    let sandbox = Sandbox::new();
    refused_agent_dir(&sandbox, "~someone/agent");
}

#[test]
fn setup_pi_refuses_a_parent_step_in_the_agent_dir() {
    let sandbox = Sandbox::new();
    let inside = sandbox.root.join("inside");
    fs::create_dir(&inside).unwrap();
    refused_agent_dir(&sandbox, &format!("{}/../agent", inside.display()));
}

#[test]
fn setup_pi_refuses_a_tilde_form_the_adapter_does_not_read() {
    let sandbox = Sandbox::new();
    let target = sandbox.root.join("agent");
    #[cfg(unix)]
    let rooted = target.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    let rooted = target
        .components()
        .skip(1)
        .collect::<PathBuf>()
        .to_string_lossy()
        .replace('\\', "/");
    refused_agent_dir(&sandbox, &format!("~/{rooted}"));
}

#[test]
fn setup_from_refreshes_only_the_installation_being_moved() {
    let sandbox = Sandbox::new();
    let root = &sandbox.root;
    let old = root.join("old ' path/amesh");
    let new = root.join("new").join("amesh");
    for path in [&old, &new] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        stage_executable(Path::new(env!("CARGO_BIN_EXE_amesh")), path).unwrap();
    }
    let custom_home = root.join("custom-home");
    let custom_codex = if cfg!(windows) {
        let path = custom_home.join(".codex");
        fs::create_dir_all(&path).unwrap();
        symlink_dir(&path, root.join("codex-link")).unwrap();
        path
    } else {
        symlink_dir("custom-codex", root.join("codex-link")).unwrap();
        root.join("custom-codex")
    };
    let run = |binary: &Path, args: &[&str]| {
        let result = isolate_session_env(&mut Command::new(binary), root)
            .env("AMESH_BIND", "127.0.0.1:9011")
            .env("HOME", root)
            .env(
                "CODEX_HOME",
                if binary == new {
                    PathBuf::from("codex-link")
                } else {
                    custom_codex.clone()
                },
            )
            .env("CLAUDE_CONFIG_DIR", root.join("custom-claude"))
            .current_dir(root)
            .arg("setup")
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
    };
    run(
        &old,
        &["--peer-id", "pinned-id", "--home", root.to_str().unwrap()],
    );
    run(&old, &["--peer-id", "pinned-id"]);
    let foreign = root.join(".claude.json");
    let raw = fs::read_to_string(&foreign).unwrap();
    let mut config: Value = serde_json::from_str(&raw).unwrap();
    config["mcpServers"]["amesh"]["command"] = json!("/other/bin/amesh");
    fs::write(&foreign, serde_json::to_vec(&config).unwrap()).unwrap();
    let before = fs::read(&foreign).unwrap();
    let trust_path = custom_codex.join("config.toml");
    let trust_hashes = || {
        fs::read_to_string(&trust_path)
            .unwrap()
            .lines()
            .filter(|line| line.starts_with("trusted_hash"))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let old_hashes = trust_hashes();
    let migrate = || {
        let previous = old.to_str().unwrap();
        if cfg!(windows) {
            for runtime in ["pi", "claude-code", "opencode"] {
                run(&new, &[runtime, "--from", previous]);
            }
            for home in [root, &custom_home] {
                run(
                    &new,
                    &[
                        "codex",
                        "--from",
                        previous,
                        "--home",
                        home.to_str().unwrap(),
                    ],
                );
            }
        } else {
            run(&new, &["--from", previous]);
        }
    };
    migrate();
    assert_eq!(fs::read(&foreign).unwrap(), before);
    let new_hashes = trust_hashes();
    assert_eq!(old_hashes.len(), 3);
    assert_eq!(new_hashes.len(), old_hashes.len());
    assert!(
        old_hashes
            .iter()
            .zip(&new_hashes)
            .all(|(old, new)| old != new),
        "all three Codex hook trust hashes should follow the migrated commands"
    );
    for (name, path) in [
        (
            ".pi/agent/extensions/amesh.ts",
            root.join(".pi/agent/extensions/amesh.ts"),
        ),
        (".claude/settings.json", root.join(".claude/settings.json")),
        (".codex/hooks.json", root.join(".codex/hooks.json")),
        (".codex/config.toml", root.join(".codex/config.toml")),
        (
            "custom-claude/settings.json",
            root.join("custom-claude/settings.json"),
        ),
        (
            "custom-claude/.claude.json",
            root.join("custom-claude/.claude.json"),
        ),
        ("custom-codex/hooks.json", custom_codex.join("hooks.json")),
        ("custom-codex/config.toml", custom_codex.join("config.toml")),
        (
            ".config/opencode/plugins/amesh/server.js",
            root.join(".config/opencode/plugins/amesh/server.js"),
        ),
    ] {
        let text = fs::read_to_string(&path).unwrap();
        if name.ends_with(".toml") {
            let config: toml_edit::DocumentMut = text.parse().unwrap();
            let program = config["mcp_servers"]["amesh"]["command"].as_str().unwrap();
            assert_eq!(
                fs::canonicalize(program).unwrap(),
                fs::canonicalize(&new).unwrap(),
                "{name}: {text}"
            );
        } else {
            let escaped = serde_json::to_string(new.to_str().unwrap()).unwrap();
            assert!(
                text.contains(&escaped[1..escaped.len() - 1]),
                "{name}: {text}"
            );
        }
        if !name.contains("opencode") {
            assert!(text.contains("pinned-id"), "{name}");
        }
        if name.contains("opencode") || name.ends_with(".toml") {
            assert!(text.contains("127.0.0.1:9011"), "{name}");
        }
        migrate();
        assert_eq!(fs::read_to_string(path).unwrap(), text, "{name}");
    }
}

/* an upgrade runs setup --from in place, so an entry an earlier amesh wrote learns to forward
CODEX_HOME and AMESH_TOKEN there, once, and by name only */
/* Windows CODEX_HOME fallback would address the real account profile */
#[cfg(unix)]
#[test]
fn setup_from_lets_an_earlier_codex_entry_forward_codex_home() {
    let sandbox = Sandbox::new();
    let root = &sandbox.root;
    let binary = root.join("bin/amesh");
    fs::create_dir_all(binary.parent().unwrap()).unwrap();
    stage_executable(Path::new(env!("CARGO_BIN_EXE_amesh")), &binary).unwrap();
    let config = root.join(".codex/config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(
        &config,
        format!(
            "[mcp_servers.amesh]\ncommand = {:?}\nargs = [\"mcp\"]\n\n[mcp_servers.amesh.env]\nAMESH_BACKEND = \"codex\"\n",
            binary.to_str().unwrap()
        ),
    )
    .unwrap();
    let run = || {
        let result = isolate_session_env(&mut Command::new(&binary), root)
            .env("HOME", root)
            .env("AMESH_TOKEN", "the-token-itself")
            .env_remove("CODEX_HOME")
            .current_dir(root)
            .args(["setup", "codex", "--from", binary.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        fs::read_to_string(&config).unwrap()
    };
    let upgraded = run();
    assert!(
        upgraded.contains("env_vars = [\"CODEX_HOME\", \"AMESH_TOKEN\"]")
            && !upgraded.contains("the-token-itself"),
        "{upgraded}"
    );
    assert_eq!(run(), upgraded);
}

/* setup --from takes over only the lines the earlier amesh wrote for this backend, and writes
them back in the same form, word for word */
#[test]
fn setup_from_moves_only_the_hook_lines_its_old_path_wrote() {
    let sandbox = Sandbox::new();
    let root = &sandbox.root;
    let previous = previous_amesh(root);
    let previous = previous.as_str();
    let new = root.join("new").join("amesh");
    fs::create_dir_all(new.parent().unwrap()).unwrap();
    stage_executable(Path::new(env!("CARGO_BIN_EXE_amesh")), &new).unwrap();
    let settings_path = root.join(".claude/settings.json");
    fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
    let handler = |command: &str| json!({"type": "command", "command": command, "timeout": 10});
    let settings = json!({"hooks": {
        "UserPromptSubmit": [{"hooks": [
            handler(&format!("'{}' hook prompt --backend=claude-code --peer-id='pinned-id'", previous)),
            handler("'/other/amesh' hook prompt --backend=claude-code"),
            handler(&format!("'{}' hook prompt --backend=codex", previous)),
        ]}],
        "Stop": [{"hooks": [handler(&format!("'{}' hook stop --backend=claude-code", previous))]}],
    }});
    fs::write(
        &settings_path,
        serde_json::to_vec_pretty(&settings).unwrap(),
    )
    .unwrap();
    let result = isolate_session_env(&mut Command::new(&new), root)
        .env("HOME", root)
        .current_dir(root)
        .args(["setup", "claude-code", "--from", previous, "--home"])
        .arg(root)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let settings: Value = serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
    let commands = |event: &str| -> Vec<String> {
        settings["hooks"][event][0]["hooks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|handler| handler["command"].as_str().unwrap().to_owned())
            .collect()
    };
    let prompt = commands("UserPromptSubmit");
    let words = if cfg!(windows) {
        "prompt --backend=claude-code --peer-id=pinned-id"
    } else {
        "prompt --backend=claude-code --peer-id='pinned-id'"
    };
    let moved = checked_hook_line(&prompt[0], &new, words);
    assert_eq!(
        prompt,
        [
            moved,
            "'/other/amesh' hook prompt --backend=claude-code".to_owned(),
            format!("'{}' hook prompt --backend=codex", previous)
        ]
    );
    let stop = commands("Stop");
    let moved = checked_hook_line(&stop[0], &new, "stop --backend=claude-code");
    assert_eq!(stop, [moved]);
}

/* an installation from before the compact source keeps its program but takes the trigger the
upgrade writes, and its trust follows the trigger the hook now runs on */
#[test]
fn setup_from_takes_the_compact_source_and_its_trust() {
    use sha2::{Digest, Sha256};
    let sandbox = Sandbox::new();
    let root = &sandbox.root;
    let previous = previous_amesh(root);
    let previous = previous.as_str();
    let new = root.join("new").join("amesh");
    fs::create_dir_all(new.parent().unwrap()).unwrap();
    stage_executable(Path::new(env!("CARGO_BIN_EXE_amesh")), &new).unwrap();
    let codex = resolved_path(root).join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let hooks_path = codex.join("hooks.json");
    let handler = |program: &str| json!({"type": "command", "command": format!("'{program}' hook session --backend=codex"), "timeout": 10});
    let trust = |program: &str, matcher: &str| {
        let mut handler = handler(program);
        handler["async"] = json!(false);
        let identity =
            json!({"matcher": matcher, "event_name": "session_start", "hooks": [handler]});
        format!(
            "sha256:{:x}",
            Sha256::digest(serde_json::to_vec(&identity).unwrap())
        )
    };
    let old = "startup|resume|clear";
    fs::write(
        &hooks_path,
        serde_json::to_vec_pretty(
            &json!({"hooks": {"SessionStart": [{"matcher": old, "hooks": [handler(previous)]}]}}),
        )
        .unwrap(),
    )
    .unwrap();
    let key = format!("{}:session_start:0:0", hooks_path.display());
    fs::write(
        codex.join("config.toml"),
        trust_records(&[(key.as_str(), trust(previous, old).as_str(), None)]),
    )
    .unwrap();
    let result = isolate_session_env(&mut Command::new(&new), root)
        .env("HOME", root)
        .current_dir(root)
        .args(["setup", "codex", "--from", previous, "--home"])
        .arg(root)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let after: Value = serde_json::from_slice(&fs::read(&hooks_path).unwrap()).unwrap();
    let group = &after["hooks"]["SessionStart"][0];
    assert_eq!(
        group["matcher"],
        json!("startup|resume|clear|compact"),
        "{after}"
    );
    let moved = checked_hook_line(
        group["hooks"][0]["command"].as_str().unwrap(),
        &new,
        "session --backend=codex",
    );
    let config: toml_edit::DocumentMut = fs::read_to_string(codex.join("config.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let written = config["hooks"]["state"][&key]["trusted_hash"]
        .as_str()
        .unwrap();
    let mut moved_handler = json!({"type": "command", "command": moved, "timeout": 10});
    moved_handler["async"] = json!(false);
    let identity = json!({"matcher": "startup|resume|clear|compact", "event_name": "session_start", "hooks": [moved_handler]});
    assert_eq!(
        written,
        format!(
            "sha256:{:x}",
            Sha256::digest(serde_json::to_vec(&identity).unwrap())
        ),
        "{config}"
    );
}

/* a SessionStart group that also holds another program's hook keeps its trigger through an
upgrade: the trigger decides when that hook runs, and its approval named that trigger */
#[test]
fn setup_from_leaves_a_shared_codex_trigger_alone() {
    use sha2::{Digest, Sha256};
    let sandbox = Sandbox::new();
    let root = &sandbox.root;
    let previous = previous_amesh(root);
    let previous = previous.as_str();
    let new = root.join("new").join("amesh");
    fs::create_dir_all(new.parent().unwrap()).unwrap();
    stage_executable(Path::new(env!("CARGO_BIN_EXE_amesh")), &new).unwrap();
    let codex = resolved_path(root).join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let hooks_path = codex.join("hooks.json");
    let amesh = |program: &str| json!({"type": "command", "command": format!("'{program}' hook session --backend=codex"), "timeout": 10});
    let other = json!({"type": "command", "command": "/usr/bin/true", "timeout": 5});
    let trust = |handler: &Value, matcher: &str| {
        let mut handler = handler.clone();
        handler["async"] = json!(false);
        let identity =
            json!({"matcher": matcher, "event_name": "session_start", "hooks": [handler]});
        format!(
            "sha256:{:x}",
            Sha256::digest(serde_json::to_vec(&identity).unwrap())
        )
    };
    let old = "startup|resume|clear";
    fs::write(
        &hooks_path,
        serde_json::to_vec_pretty(&json!({"hooks": {"SessionStart": [{"matcher": old, "hooks": [amesh(previous), other.clone()]}]}}))
            .unwrap(),
    )
    .unwrap();
    let key = |index: usize| format!("{}:session_start:0:{index}", hooks_path.display());
    fs::write(
        codex.join("config.toml"),
        trust_records(&[
            (key(0).as_str(), trust(&amesh(previous), old).as_str(), None),
            (key(1).as_str(), "sha256:other", None),
        ]),
    )
    .unwrap();
    let result = isolate_session_env(&mut Command::new(&new), root)
        .env("HOME", root)
        .current_dir(root)
        .args(["setup", "codex", "--from", previous, "--home"])
        .arg(root)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let after: Value = serde_json::from_slice(&fs::read(&hooks_path).unwrap()).unwrap();
    let group = &after["hooks"]["SessionStart"][0];
    assert_eq!(group["matcher"], json!(old), "{after}");
    assert_eq!(group["hooks"][1], other, "{after}");
    let config: toml_edit::DocumentMut = fs::read_to_string(codex.join("config.toml"))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        config["hooks"]["state"][&key(1)]["trusted_hash"].as_str(),
        Some("sha256:other"),
        "{config}"
    );
    let line = checked_hook_line(
        group["hooks"][0]["command"].as_str().unwrap(),
        &new,
        "session --backend=codex",
    );
    let mut moved = amesh(new.to_str().unwrap());
    moved["command"] = json!(line);
    assert_eq!(
        config["hooks"]["state"][&key(0)]["trusted_hash"].as_str(),
        Some(trust(&moved, old).as_str()),
        "{config}"
    );
}

#[test]
fn setup_from_turns_owned_exec_form_hooks_into_shell_lines() {
    let sandbox = Sandbox::new();
    let root = &sandbox.root;
    let previous = previous_amesh(root);
    let previous = previous.as_str();
    let new = root.join("new").join("amesh");
    fs::create_dir_all(new.parent().unwrap()).unwrap();
    stage_executable(Path::new(env!("CARGO_BIN_EXE_amesh")), &new).unwrap();
    let settings_path = root.join(".claude/settings.json");
    fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
    let handler = |program: &str, args: &[&str]| json!({"type": "command", "command": program, "args": args, "timeout": 10});
    let prompt = [
        "hook",
        "prompt",
        "--backend=claude-code",
        "--peer-id=pinned-id",
    ];
    let mut tool = handler(previous, &["hook", "tool", "--backend=claude-code"]);
    tool["async"] = json!(true);
    let settings = json!({"hooks": {
        "UserPromptSubmit": [{"hooks": [
            handler(previous, &prompt),
            handler("/other/amesh", &prompt),
        ]}],
        "PostToolUse": [{"matcher": "*", "hooks": [tool.clone()]}],
    }});
    fs::write(
        &settings_path,
        serde_json::to_vec_pretty(&settings).unwrap(),
    )
    .unwrap();
    let result = isolate_session_env(&mut Command::new(&new), root)
        .env("HOME", root)
        .current_dir(root)
        .args(["setup", "claude-code", "--from", previous, "--home"])
        .arg(root)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let after: Value = serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
    let prompt_handler = &after["hooks"]["UserPromptSubmit"][0]["hooks"][0];
    let tool_handler = &after["hooks"]["PostToolUse"][0]["hooks"][0];
    let moved_prompt = if cfg!(windows) {
        let program = prompt_handler["command"].as_str().unwrap();
        assert_eq!(
            fs::canonicalize(program).unwrap(),
            fs::canonicalize(&new).unwrap()
        );
        handler(program, &prompt)
    } else {
        let command = checked_hook_line(
            prompt_handler["command"].as_str().unwrap(),
            &new,
            "prompt --backend=claude-code --peer-id='pinned-id'",
        );
        json!({"type": "command", "command": command, "timeout": 10})
    };
    assert_eq!(
        after["hooks"]["UserPromptSubmit"][0]["hooks"],
        json!([moved_prompt, handler("/other/amesh", &prompt)])
    );
    if cfg!(windows) {
        let program = tool_handler["command"].as_str().unwrap();
        assert_eq!(
            fs::canonicalize(program).unwrap(),
            fs::canonicalize(&new).unwrap()
        );
        tool["command"] = json!(program);
    } else {
        tool.as_object_mut().unwrap().remove("args");
        tool["command"] = json!(checked_hook_line(
            tool_handler["command"].as_str().unwrap(),
            &new,
            "tool --backend=claude-code"
        ));
    }
    assert_eq!(
        after["hooks"]["PostToolUse"],
        json!([{"matcher": "*", "hooks": [tool]}])
    );
}

/* Codex trusts each hook by a hash of that handler alone in its group, so setup --from keeps
the trust of an amesh hook that shares its group with another program's, and leaves that
program's trust as it was */
#[test]
fn setup_from_keeps_codex_trust_for_a_hook_in_a_shared_group() {
    use sha2::{Digest, Sha256};
    let sandbox = Sandbox::new();
    let root = &sandbox.root;
    let previous = previous_amesh(root);
    let previous = previous.as_str();
    let new = root.join("new").join("amesh");
    fs::create_dir_all(new.parent().unwrap()).unwrap();
    stage_executable(Path::new(env!("CARGO_BIN_EXE_amesh")), &new).unwrap();
    let codex = resolved_path(root).join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let hooks_path = codex.join("hooks.json");
    let other = json!({"type": "command", "command": "/usr/bin/true", "timeout": 5});
    let amesh = |program: &str| json!({"type": "command", "command": format!("'{program}' hook prompt --backend=codex"), "timeout": 10});
    let trust = |handler: &Value| {
        let mut handler = handler.clone();
        handler["async"] = json!(false);
        let identity = json!({"event_name": "user_prompt_submit", "hooks": [handler]});
        format!(
            "sha256:{:x}",
            Sha256::digest(serde_json::to_vec(&identity).unwrap())
        )
    };
    let hooks =
        json!({"hooks": {"UserPromptSubmit": [{"hooks": [other.clone(), amesh(previous)]}]}});
    fs::write(&hooks_path, serde_json::to_vec_pretty(&hooks).unwrap()).unwrap();
    let key = |index: usize| format!("{}:user_prompt_submit:0:{index}", hooks_path.display());
    fs::write(
        codex.join("config.toml"),
        trust_records(&[
            (key(0).as_str(), "sha256:other", None),
            (key(1).as_str(), trust(&amesh(previous)).as_str(), None),
        ]),
    )
    .unwrap();
    let result = isolate_session_env(&mut Command::new(&new), root)
        .env("HOME", root)
        .current_dir(root)
        .args(["setup", "codex", "--from", previous, "--home"])
        .arg(root)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let after: Value = serde_json::from_slice(&fs::read(&hooks_path).unwrap()).unwrap();
    let line = checked_hook_line(
        after["hooks"]["UserPromptSubmit"][0]["hooks"][1]["command"]
            .as_str()
            .unwrap(),
        &new,
        "prompt --backend=codex",
    );
    let mut moved = amesh(new.to_str().unwrap());
    moved["command"] = json!(line);
    assert_eq!(
        after["hooks"]["UserPromptSubmit"][0]["hooks"],
        json!([other, moved])
    );
    let config: toml_edit::DocumentMut = fs::read_to_string(codex.join("config.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let trusted = |index: usize| {
        config["hooks"]["state"][&key(index)]["trusted_hash"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(trusted(0), "sha256:other");
    assert_eq!(trusted(1), trust(&moved));
}

/* Codex keys a hook's trust by where the hook sits, so when setup and uninstall move another
program's hooks, the records move with them unchanged; amesh's records go with amesh's hooks,
and no hook gains a record it did not have */
#[test]
fn codex_trust_follows_the_hooks_setup_and_uninstall_move() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.to_str().unwrap();
    let run = |args: &[&str]| {
        let output = sandbox.run(args, None);
        assert!(output.status.success(), "{output:?}");
    };
    let codex = resolved_path(&sandbox.root).join(".codex");
    let hooks_path = codex.join("hooks.json");
    let config_path = codex.join("config.toml");
    let key = |label: &str, group: usize| format!("{}:{label}:{group}:0", hooks_path.display());
    let state = || -> Value {
        let config: toml_edit::DocumentMut =
            fs::read_to_string(&config_path).unwrap().parse().unwrap();
        let state = config["hooks"]["state"].as_table_like().unwrap();
        Value::Object(
            state
                .iter()
                .map(|(key, record)| (key.to_owned(), json!(record.to_string().trim())))
                .collect(),
        )
    };
    /* a record an earlier amesh's uninstall left where setup puts its prompt hook, of a hook
    the user had turned off */
    fs::create_dir_all(&codex).unwrap();
    fs::write(
        &config_path,
        trust_records(&[(
            key("user_prompt_submit", 0).as_str(),
            "sha256:stale",
            Some(false),
        )]),
    )
    .unwrap();
    run(&["setup", "codex", "--home", root]);
    let written = state()[&key("user_prompt_submit", 0)].clone();
    assert!(
        written
            .as_str()
            .unwrap()
            .starts_with("trusted_hash = \"sha256:")
            && !written.as_str().unwrap().contains("stale")
            && !written.as_str().unwrap().contains("enabled"),
        "setup writes amesh's record whole: {written}"
    );
    let mut hooks: Value = serde_json::from_slice(&fs::read(&hooks_path).unwrap()).unwrap();
    let groups = hooks["hooks"]["UserPromptSubmit"].as_array_mut().unwrap();
    groups.insert(0, json!({"matcher": "user-placeholder", "hooks": []}));
    groups.push(json!({"hooks": [{"type": "command", "command": "/usr/bin/true", "timeout": 5}]}));
    groups.push(json!({"hooks": [{"type": "command", "command": "/usr/bin/false", "timeout": 5}]}));
    fs::write(&hooks_path, serde_json::to_vec_pretty(&hooks).unwrap()).unwrap();
    let setup_trust = fs::read_to_string(&config_path).unwrap();
    /* setup wrote amesh's prompt hook at group 0, now group 1 behind the placeholder; the
    test moves amesh's record with it, as Codex would have asked the user to approve again */
    let mut document: toml_edit::DocumentMut = setup_trust.parse().unwrap();
    let records = document["hooks"]["state"].as_table_like_mut().unwrap();
    let record = records
        .remove(&key("user_prompt_submit", 0))
        .expect("setup keyed amesh's record at group 0");
    records.insert(&key("user_prompt_submit", 1), record);
    let amesh_record = document.to_string();
    fs::write(
        &config_path,
        format!(
            "{amesh_record}\n{}",
            trust_records(&[(
                key("user_prompt_submit", 2).as_str(),
                "sha256:theirs",
                Some(false)
            )])
        ),
    )
    .unwrap();
    let theirs = state()[&key("user_prompt_submit", 2)].clone();
    let amesh = state()[&key("user_prompt_submit", 1)].clone();
    run(&["setup", "codex", "--home", root]);
    let after = state();
    assert_eq!(
        after[&key("user_prompt_submit", 1)],
        theirs,
        "the trusted hook moved from group 2 to group 1: {after}"
    );
    assert!(
        after.get(key("user_prompt_submit", 2)).is_none(),
        "the unapproved hook moved to group 2 without a record: {after}"
    );
    assert_eq!(
        after[&key("user_prompt_submit", 3)],
        amesh,
        "amesh's hook is back, last: {after}"
    );
    run(&["uninstall", "codex", "--home", root, "--apply", "true"]);
    let after = state();
    assert_eq!(after[&key("user_prompt_submit", 1)], theirs, "{after}");
    for gone in [
        key("user_prompt_submit", 2),
        key("user_prompt_submit", 3),
        key("session_start", 0),
        key("stop", 0),
    ] {
        assert!(after.get(&gone).is_none(), "{gone} stays: {after}");
    }
    let hooks: Value = serde_json::from_slice(&fs::read(&hooks_path).unwrap()).unwrap();
    assert_eq!(
        hooks["hooks"]["UserPromptSubmit"][0],
        json!({"matcher": "user-placeholder", "hooks": []}),
        "an empty group of the user's keeps its place"
    );
}

/* The trust records of a config.toml, built through toml_edit: Codex keys a record by a path,
and a Windows run spells that path with backslashes a hand-built basic string would read as
escapes. A `None` leaves the record's enabled flag out, as a fresh setup writes it */
fn trust_records(records: &[(&str, &str, Option<bool>)]) -> String {
    let mut state = toml_edit::Table::new();
    state.set_implicit(true);
    for (key, hash, enabled) in records {
        let mut record = toml_edit::Table::new();
        record.insert("trusted_hash", toml_edit::value(*hash));
        if let Some(enabled) = enabled {
            record.insert("enabled", toml_edit::value(*enabled));
        }
        state.insert(key, toml_edit::Item::Table(record));
    }
    let mut hooks = toml_edit::Table::new();
    hooks.set_implicit(true);
    hooks.insert("state", toml_edit::Item::Table(state));
    let mut config = toml_edit::DocumentMut::new();
    config.insert("hooks", toml_edit::Item::Table(hooks));
    config.to_string()
}

/* the trust records of a Codex hooks file, by key: the record's text, or Null */
fn codex_state(config: &Path) -> Value {
    let config: toml_edit::DocumentMut = fs::read_to_string(config)
        .unwrap_or_default()
        .parse()
        .unwrap();
    let Some(state) = config
        .get("hooks")
        .and_then(|hooks| hooks.get("state"))
        .and_then(|state| state.as_table_like())
    else {
        return json!({});
    };
    Value::Object(
        state
            .iter()
            .map(|(key, record)| (key.to_owned(), json!(record.to_string().trim())))
            .collect(),
    )
}

/* Codex names a configured CODEX_HOME by its canonical path, so setup and uninstall key the
records there both, even when CODEX_HOME is a link: uninstall finds amesh's records to drop
and moves another program's along with its hook */
#[test]
fn codex_trust_keys_follow_a_linked_codex_home_through_uninstall() {
    let sandbox = Sandbox::new();
    let real = sandbox.root.join("codex-real");
    fs::create_dir(&real).unwrap();
    let link = sandbox.root.join("codex-link");
    symlink_dir(&real, &link).unwrap();
    let run = |args: &[&str]| {
        let output = sandbox
            .command()
            .env("CODEX_HOME", &link)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    run(&["setup", "codex"]);
    let hooks_path = resolved_path(&real).join("hooks.json");
    let key = |label: &str, group: usize| format!("{}:{label}:{group}:0", hooks_path.display());
    let mut hooks: Value = serde_json::from_slice(&fs::read(&hooks_path).unwrap()).unwrap();
    hooks["hooks"]["UserPromptSubmit"]
        .as_array_mut()
        .unwrap()
        .push(json!({"hooks": [{"type": "command", "command": "/usr/bin/true", "timeout": 5}]}));
    fs::write(&hooks_path, serde_json::to_vec_pretty(&hooks).unwrap()).unwrap();
    let config = real.join("config.toml");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push('\n');
    text.push_str(&trust_records(&[(
        key("user_prompt_submit", 1).as_str(),
        "sha256:theirs",
        None,
    )]));
    fs::write(&config, text).unwrap();
    assert!(
        codex_state(&config)
            .get(key("user_prompt_submit", 0))
            .is_some(),
        "setup keyed amesh's record by the canonical path: {}",
        codex_state(&config)
    );
    run(&["uninstall", "codex", "--apply", "true"]);
    let after = codex_state(&config);
    assert_eq!(
        after,
        json!({key("user_prompt_submit", 0): "trusted_hash = \"sha256:theirs\""}),
        "amesh's records gone, the other hook's moved with it"
    );
}

/* With CODEX_HOME unset Codex keeps the home directory as it stands, so when HOME is a link the
keys name the link */
/* Windows uses the actual account profile with CODEX_HOME unset */
#[cfg(unix)]
#[test]
fn codex_trust_keys_keep_a_linked_home_as_it_stands() {
    let sandbox = Sandbox::new();
    let real = sandbox.root.join("home-real");
    fs::create_dir(&real).unwrap();
    let home = sandbox.root.join("home-link");
    std::os::unix::fs::symlink(&real, &home).unwrap();
    let output = sandbox
        .command()
        .env_remove("CODEX_HOME")
        .env("HOME", &home)
        .args(["setup", "codex"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let state = codex_state(&real.join(".codex/config.toml"));
    let keys: Vec<&String> = state.as_object().unwrap().keys().collect();
    let expected = format!("{}:", home.join(".codex/hooks.json").display());
    assert!(
        keys.len() == 3 && keys.iter().all(|key| key.starts_with(&expected)),
        "{keys:?} should all start with {expected}"
    );
}

/* Setup works out the hooks file and Codex's config before writing either; when the second
write fails, the first goes back to what it held, so a later setup starts from the records as
they were */
/* POSIX permission-mode fault injection */
#[cfg(unix)]
#[test]
fn a_failed_hooks_write_puts_codex_config_back() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new();
    let root = sandbox.root.to_str().unwrap();
    let codex = sandbox.root.join(".codex");
    let locked = sandbox.root.join("locked");
    fs::create_dir_all(&codex).unwrap();
    fs::create_dir_all(&locked).unwrap();
    fs::write(locked.join("hooks.json"), "{}").unwrap();
    std::os::unix::fs::symlink(locked.join("hooks.json"), codex.join("hooks.json")).unwrap();
    let config = codex.join("config.toml");
    let before = "[hooks.state.\"elsewhere:stop:0:0\"]\ntrusted_hash = \"sha256:theirs\"\n";
    fs::write(&config, before).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    let output = sandbox.run(&["setup", "codex", "--home", root], None);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        !output.status.success(),
        "the hooks file could not be written: {output:?}"
    );
    assert_eq!(fs::read_to_string(&config).unwrap(), before);
    assert_eq!(fs::read_to_string(locked.join("hooks.json")).unwrap(), "{}");
}

#[path = "cli/mcp_identity.rs"]
mod mcp_identity_tests;

#[path = "cli/events_mcp.rs"]
mod events_mcp_tests;

#[path = "cli/unbound_routing.rs"]
mod unbound_routing_tests;

#[path = "cli/knowledge_cli.rs"]
mod knowledge_cli_tests;

#[path = "cli/strict_flags.rs"]
mod strict_flags;

/* a claude-code hook inherits CLAUDE_CODE_MESSAGING_SOCKET from whatever launched it and
injects into that socket without checking which peer owns it, so any spawn that can reach
the amesh binary must drop the identity and messaging variables of the developer session
running the suite; otherwise sandbox traffic lands in that live session.

dropping the claude socket sends hook ws down the app_connect branch instead, and
bridge::app_server_socket falls back to HOME/.codex when CODEX_HOME is unset, so the codex
root is pointed inside the sandbox rather than removed. later .env calls still override it */
fn isolate_session_env<'a>(command: &'a mut Command, root: &Path) -> &'a mut Command {
    #[cfg(windows)]
    command
        .env("USERPROFILE", root)
        .env("HOME", root)
        .env("APPDATA", root.join("AppData/Roaming"))
        .env("LOCALAPPDATA", root.join("AppData/Local"));
    let command = command
        .env_remove("AMESH_PEER_ID")
        .env_remove("AMESH_CIRCLE")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("CLAUDE_CODE_MESSAGING_SOCKET")
        .env_remove("CLAUDE_CODE_MESSAGING_TOKEN")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CLAUDE_PID")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("OPENCODE_CONFIG_DIR")
        .env_remove("XDG_CONFIG_HOME")
        .env("CODEX_HOME", root.join(".codex"))
        /* a slow machine must not use up amesh's own patience, also when a host starts it, and
        nothing that comes round every few seconds may stand in for what a test waits for; a
        test about one of these sets its own */
        .env("AMESH_HUB_START_SECS", "60")
        .env("AMESH_GIT_SECS", "60")
        .env("AMESH_REQUEST_SECS", "60")
        .env("AMESH_CODEX_BIND_SECS", "3600")
        .env("AMESH_WS_BEAT_SECS", "3600")
        .env("AMESH_PEER_ONLINE_SECS", "3600")
        .env("AMESH_LEASE_SECS", "3600")
        .env("AMESH_UNREACHABLE_HUB_SECS", "3600");
    #[cfg(windows)]
    command.env("CLAUDE_CODE_MESSAGING_TOKEN", "cli-test-inbox-token");
    command
}

struct Sandbox {
    root: PathBuf,
    bind: String,
    tag: String,
    daemon: Option<Child>,
    _port: PortLease,
}

/* cargo publishes a build by removing the old file and linking the new one in its place, so
the binary can be missing for a moment; a sandbox made in that moment waits for the new one */
fn pin_binary(binary: &Path, pin: &Path) {
    let deadline = Instant::now() + STUCK;
    loop {
        #[cfg(unix)]
        let result =
            fs::hard_link(binary, pin).or_else(|_| stage_executable(binary, pin).map(drop));
        #[cfg(windows)]
        let result = stage_executable(binary, pin).map(drop);
        match result {
            Ok(()) => return,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("{} as {}: {error}", binary.display(), pin.display()),
        }
    }
}

/* a source published while the copy runs is either copied or still missing: taking the copy's
failure for a broken copy because the file is there a moment later ends the wait in pin_binary */
#[cfg(unix)]
#[test]
fn staging_reads_a_source_published_meanwhile_as_missing_or_copies_it() {
    let sandbox = Sandbox::new();
    for round in 0..200u64 {
        let from = sandbox.root.join(format!("published-{round}"));
        let publish = {
            let (from, staged) = (from.clone(), sandbox.root.join("published.new"));
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_micros(500 * (round % 7)));
                fs::write(&staged, "the new build").unwrap();
                fs::rename(&staged, &from).unwrap();
            })
        };
        let to = sandbox.root.join(format!("pinned-{round}"));
        let deadline = Instant::now() + STUCK;
        while let Err(error) = stage_executable(&from, &to) {
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::NotFound,
                "round {round}: {error}"
            );
            assert!(
                Instant::now() < deadline,
                "round {round}: the source was never published"
            );
        }
        publish.join().unwrap();
    }
}

/* a staged copy must start while other threads are forking: a copy this process makes leaves a
write descriptor that those forks inherit, and exec fails with ETXTBSY until they exec */
#[cfg(unix)]
#[test]
fn a_staged_executable_starts_while_other_threads_spawn() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new();
    let stop = Arc::new(AtomicBool::new(false));
    let spawners: Vec<_> = (0..3)
        .map(|_| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    if let Ok(mut child) = Command::new("/bin/true").spawn() {
                        let _ = child.wait();
                    }
                }
            })
        })
        .collect();
    /* a shell script is the smallest thing that proves the exec and exists on every Unix;
    copying the 132 MB test binary would make this the slowest test without adding a mode */
    let source = sandbox.root.join("true.sh");
    /* a megabyte of comment keeps the copy open long enough for another thread's fork to
    inherit its write descriptor; a 17-byte script closes it in microseconds */
    let mut script = String::from("#!/bin/sh\nexit 0\n");
    script.push_str(&"# padding\n".repeat(100_000));
    fs::write(&source, script).unwrap();
    let mut mode = fs::metadata(&source).unwrap().permissions();
    mode.set_mode(0o755);
    fs::set_permissions(&source, mode).unwrap();
    for index in 0..30 {
        let staged = sandbox.root.join(format!("staged-{index}"));
        stage_executable(&source, &staged).unwrap();
        let started = Command::new(&staged)
            .status()
            .expect("a staged copy starts while other threads fork");
        assert!(started.success(), "the staged copy runs");
    }
    stop.store(true, Ordering::SeqCst);
    for spawner in spawners {
        spawner.join().unwrap();
    }
}

#[test]
fn a_sandbox_made_while_cargo_publishes_a_build_waits_for_the_binary() {
    let sandbox = Sandbox::new();
    let binary = sandbox.root.join("published");
    let publish = {
        let (binary, staged) = (binary.clone(), sandbox.root.join("published.new"));
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            fs::write(&staged, "the new build").unwrap();
            fs::rename(&staged, &binary).unwrap();
        })
    };
    let pin = sandbox.root.join("pinned");
    pin_binary(&binary, &pin);
    publish.join().unwrap();
    assert_eq!(fs::read_to_string(&pin).unwrap(), "the new build");
}

impl Sandbox {
    fn new() -> Self {
        let sandbox = Self::empty();
        /* A build beside the suite must not restart its hubs by replacing the executable. */
        let program = Path::new(env!("CARGO_BIN_EXE_amesh"));
        #[cfg(not(target_os = "macos"))]
        pin_binary(program, &sandbox.amesh());
        #[cfg(target_os = "macos")]
        {
            /* Removing a hard link during exec can get the process killed on macOS.
            Keep one pin until the next suite sweeps its sandbox. */
            static PIN: std::sync::OnceLock<Sandbox> = std::sync::OnceLock::new();
            let pin = PIN.get_or_init(|| {
                let pin = Self::empty();
                pin_binary(program, &pin.amesh());
                pin
            });
            std::os::unix::fs::symlink(pin.amesh(), sandbox.amesh()).unwrap();
        }
        sandbox
    }

    /* in /tmp so a unix socket path inside fits SUN_LEN, and named after the port it leases,
    which is how a sweep tells a dead one */
    fn empty() -> Self {
        sweep_dead_sandboxes();
        let tag = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        let (port, lease) = sandbox_port();
        #[cfg(unix)]
        let root = {
            let root = PathBuf::from(format!("/tmp/amesh-cli-p{port}-{tag}"));
            fs::create_dir(&root).unwrap();
            root
        };
        #[cfg(windows)]
        let root = sandbox_root(port);
        Self {
            root,
            bind: format!("127.0.0.1:{port}"),
            tag,
            daemon: None,
            _port: lease,
        }
    }

    /* The test harness finds leftover drainers by their sandbox's peer ID. */
    fn id(&self, name: &str) -> &'static str {
        Box::leak(format!("{name}-{}", self.tag).into_boxed_str())
    }

    fn amesh(&self) -> PathBuf {
        self.root
            .join(format!("amesh{}", std::env::consts::EXE_SUFFIX))
    }

    fn command(&self) -> Command {
        self.command_for(&self.amesh())
    }

    fn command_for(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        isolate_session_env(&mut command, &self.root)
            .env("HOME", &self.root)
            .env("AMESH_BIND", &self.bind)
            .env("AMESH_TOKEN", "cli-test-token")
            .env("AMESH_STATE", self.root.join("state.json"))
            .env("AMESH_WS_RETRY_SECS", "2")
            .current_dir(&self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, args: &[&str], input: Option<Value>) -> Output {
        self.run_text(args, &input.map(|v| v.to_string()).unwrap_or_default(), &[])
    }

    fn run_text(&self, args: &[&str], input: &str, env: &[(&str, &str)]) -> Output {
        /* On macOS a concurrent spawn can inherit a pipe before Rust marks it close-on-exec.
        A foreground command with finite input and output can use files and still run concurrently. */
        let streams = self.root.join(format!("stdio-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&streams).unwrap();
        let stdin = streams.join("stdin");
        let stdout = streams.join("stdout");
        let stderr = streams.join("stderr");
        fs::write(&stdin, input).unwrap();
        let mut child = self
            .command()
            .args(args)
            .envs(env.iter().copied())
            .stdin(fs::File::open(stdin).unwrap())
            .stdout(fs::File::create(&stdout).unwrap())
            .stderr(fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap();
        /* only a backstop for a CLI that stopped making progress: it bounds its own waits, and
        tests assert the outcome, not the time */
        let deadline = Instant::now() + STUCK;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let pid = child.id();
                child.kill().unwrap();
                let _ = child.wait();
                panic!(
                    "CLI did not exit: {args:?}, pid={pid}, bind={}\nstdout: {}\nstderr: {}\nserve.log: {}",
                    self.bind,
                    read_diagnostic_file(&stdout, 8192),
                    read_diagnostic_file(&stderr, 8192),
                    read_diagnostic_file(&self.root.join("serve.log"), 8192),
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let output = Output {
            status,
            stdout: fs::read(stdout).unwrap(),
            stderr: fs::read(stderr).unwrap(),
        };
        fs::remove_dir_all(streams).unwrap();
        output
    }

    fn json(&self, args: &[&str], input: Option<Value>) -> Value {
        let output = self.run(args, input);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "{args:?}: {error}: {}",
                String::from_utf8_lossy(&output.stdout)
            )
        })
    }

    fn start(&mut self) {
        self.start_with(&[]);
    }

    fn start_with(&mut self, env: &[(&str, &str)]) {
        self.start_from(&self.amesh(), env);
    }

    fn start_from(&mut self, program: &Path, env: &[(&str, &str)]) {
        self.start_until(program, env, |bind| {
            health_name(bind).as_deref() == Some("amesh")
        });
    }

    fn start_until(&mut self, program: &Path, env: &[(&str, &str)], ready: impl Fn(&str) -> bool) {
        let daemon = self.daemon.insert(
            self.command_for(program)
                .arg("serve")
                .envs(env.iter().copied())
                .spawn()
                .unwrap(),
        );
        let pid = daemon.id().to_string();
        let started = Instant::now();
        let deadline = started + STUCK;
        loop {
            if let Some(status) = daemon.try_wait().unwrap() {
                let stderr = match daemon.stderr.take() {
                    Some(stderr) => {
                        let mut bytes = Vec::new();
                        match stderr.take(8193).read_to_end(&mut bytes) {
                            Ok(_) => {
                                let truncated = bytes.len() > 8192;
                                bytes.truncate(8192);
                                format!(
                                    "{}{}",
                                    String::from_utf8_lossy(&bytes),
                                    if truncated { " [truncated]" } else { "" }
                                )
                            }
                            Err(error) => format!("unavailable: {error}"),
                        }
                    }
                    None => "unavailable: stderr is not piped".into(),
                };
                panic!("the hub exited before it listened: {status}\nstderr: {stderr}");
            }
            #[cfg(unix)]
            let listening = TcpStream::connect(&self.bind).is_ok();
            #[cfg(windows)]
            let listening = !listen_pids(&self.bind).is_empty();
            if listening {
                let holders = listen_pids(&self.bind);
                assert!(
                    holders.contains(&pid),
                    "{} is held by {holders:?}, not pid {pid}",
                    self.bind
                );
                if ready(&self.bind) {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "daemon failed to start: {}",
                hub_diagnostics(daemon, &self.bind, None, started)
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/* the hub reads its settings after it took its port and before it answers, and a pipe in their
place holds it there for as long as the test likes; Windows has no pipe that looks like a file */
#[cfg(unix)]
#[test]
fn sandbox_start_waits_for_the_hub_to_answer() {
    let mut sandbox = Sandbox::new();
    let settings = sandbox.root.join("config.toml");
    let made = Command::new("mkfifo").arg(&settings).status().unwrap();
    assert!(made.success());
    let (returned, start) = std::sync::mpsc::channel();
    let (watched, early) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        /* this open lasts until the hub reads */
        let held = fs::File::options().write(true).open(settings).unwrap();
        watched.send(start.recv_timeout(QUIET).is_ok()).unwrap();
        drop(held);
    });
    sandbox.start();
    let _ = returned.send(());
    let early = early
        .recv_timeout(STUCK)
        .expect("the hub never read its settings");
    assert!(!early, "start returned while the hub could not answer");
}

fn read_diagnostic_file(path: &Path, limit: u64) -> String {
    let mut bytes = Vec::new();
    match fs::File::open(path).and_then(|file| file.take(limit + 1).read_to_end(&mut bytes)) {
        Ok(_) => {
            if bytes.is_empty() {
                return "<empty>".into();
            }
            let truncated = bytes.len() > limit as usize;
            bytes.truncate(limit as usize);
            format!(
                "{}{}",
                String::from_utf8_lossy(&bytes),
                if truncated { " [truncated]" } else { "" }
            )
        }
        Err(error) => format!("unavailable: {error}"),
    }
}

/* one request on a connection of its own, read until the hub closes it, so the tests reach the
hub whatever client the CLI uses; None when nobody listens or no complete response came back */
fn hub_http(bind: &str, method: &str, path: &str, body: Option<&Value>) -> Option<(u16, String)> {
    /* the kernel takes a connection however busy the hub is, while Windows needs two seconds
    to refuse one where nobody listens */
    let brief = Duration::from_millis(500);
    let mut stream = TcpStream::connect_timeout(&bind.parse().ok()?, brief).ok()?;
    stream.set_read_timeout(Some(STUCK)).ok()?;
    stream.set_write_timeout(Some(STUCK)).ok()?;
    let body = body.map(Value::to_string).unwrap_or_default();
    write!(stream, "{method} {path} HTTP/1.1\r\nHost: {bind}\r\nAuthorization: Bearer cli-test-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    let (head, body) = response.split_once("\r\n\r\n")?;
    let status = head.split(' ').nth(1)?.parse().ok()?;
    Some((status, body.to_string()))
}

fn health_name(bind: &str) -> Option<String> {
    let (status, body) = hub_http(bind, "GET", "/health", None)?;
    if status >= 400 {
        return None;
    }
    let body: Value = serde_json::from_str(&body).ok()?;
    if body["ok"] == true {
        body["name"].as_str().map(str::to_string)
    } else {
        None
    }
}

/* until a drainer the test just spawned is running */
fn wait_for_drainer(peer_id: &str) {
    let deadline = Instant::now() + STUCK;
    while !hook_ws_alive(peer_id) {
        assert!(Instant::now() < deadline, "drainer must start");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/* the hub has the drainer's socket, so what is sent from here on goes to the drainer */
fn wait_for_push(sandbox: &Sandbox, peer_id: &str) {
    let deadline = Instant::now() + STUCK;
    while snapshot_row(sandbox, peer_id)["push"] != true {
        assert!(Instant::now() < deadline, "the drainer connects");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn row_session(sandbox: &Sandbox, peer: &str) -> String {
    sandbox
        .json(&["peer", "list"], None)
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["peer_id"] == peer)
        .map(|row| row["session_id"].as_str().unwrap().to_string())
        .unwrap_or_default()
}

/* without an App Server a Codex MCP registers at its first tool call, under the thread Codex
stamps in _meta; a call without one comes from an older Codex */
fn codex_first_call(mcp: &mut Child, thread: Option<&str>) {
    let meta = thread.map_or(json!({}), |thread| json!({"threadId": thread}));
    let call = json!({"jsonrpc": "2.0", "id": "first", "method": "tools/call",
        "params": {"name": "amesh_whoami", "arguments": {}, "_meta": meta}});
    writeln!(mcp.stdin.as_mut().unwrap(), "{call}").unwrap();
}

#[test]
fn mcp_stdio_forwards_frames_and_binds_the_caller() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    for id in ["caller", "recipient"] {
        sandbox.json(&["peer", "register", "--name", id, "--peer-id", id], None);
    }
    let frames = [
        json!({"jsonrpc":"2.0", "id":0, "method":"initialize", "params":{}}),
        json!({"jsonrpc":"2.0", "method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0", "id":"who", "method":"tools/call", "params":{
            "name":"amesh_whoami", "arguments":{"peer_id":"recipient", "from_peer":"recipient"}
        }}),
        json!({"jsonrpc":"2.0", "id":2, "method":"tools/call", "params":{
            "name":"amesh_ask", "arguments":{"peer_name":"recipient", "query":"first\nsecond 中文", "from_peer":"recipient"}
        }}),
    ].iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
    let output = sandbox.run_text(&["mcp"], &frames, &[("AMESH_PEER_ID", "caller")]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 3, "notifications must not receive responses");
    assert_eq!(replies[0]["id"], 0);
    assert_eq!(replies[0]["result"]["serverInfo"]["name"], "amesh");
    assert_eq!(replies[1]["id"], "who");
    assert_eq!(replies[1]["result"]["content"][0]["text"], "caller");
    assert_eq!(replies[2]["id"], 2);
    let asks = sandbox.json(&["peer", "asks", "--peer-id", "recipient"], None);
    assert_eq!(asks["asks"][0]["from_peer"], "caller");
    assert_eq!(asks["asks"][0]["text"], "first\nsecond 中文");
    let who = sandbox.json(
        &["mcp", "--peer-id", "recipient"],
        Some(json!({"jsonrpc":"2.0", "id":3, "method":"tools/call", "params":{"name":"amesh_whoami"}})),
    );
    assert_eq!(who["result"]["content"][0]["text"], "recipient");
}

#[test]
fn mcp_oneshot_without_codex_backend_skips_keeper_join() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.json(
        &[
            "peer",
            "register",
            "--name",
            "worker",
            "--peer-id",
            "worker",
        ],
        None,
    );
    let frame = format!(
        "{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"amesh_list_peers","arguments":{}
        }})
    );
    for (args, env) in [
        (
            &["mcp", "--peer-id", "worker"][..],
            &[("AMESH_BACKEND", "pi")][..],
        ),
        (
            &["mcp"][..],
            &[
                ("AMESH_BACKEND", "claude-code"),
                ("AMESH_PEER_ID", "worker"),
            ][..],
        ),
    ] {
        /* a keeper in the way would hold the exit for a whole poll */
        let env = [env, &[("AMESH_KEEPER_POLL_SECS", "3600")][..]].concat();
        let output = sandbox.run_text(args, &frame, &env);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["id"], 1, "{args:?}");
        assert!(
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("worker"),
            "{args:?}: {reply}"
        );
    }
}

#[test]
fn mcp_codex_keeper_wakes_on_shutdown() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let expected = format!(
        "{}-codex",
        sandbox.root.file_name().unwrap().to_string_lossy()
    );
    let mut mcp = sandbox
        .command()
        .arg("mcp")
        .env("AMESH_BACKEND", "codex")
        .env("AMESH_KEEPER_POLL_SECS", "3600")
        .spawn()
        .unwrap();
    codex_first_call(&mut mcp, Some("T1"));
    let deadline = Instant::now() + STUCK;
    while !hook_ws_alive(&expected) {
        assert!(Instant::now() < deadline, "MCP must start hook ws");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(mcp.stdin.take());
    let deadline = Instant::now() + STUCK;
    while mcp.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if mcp.try_wait().unwrap().is_none() {
        mcp.kill().unwrap();
        let _ = mcp.wait();
        panic!("MCP keeper did not wake on shutdown");
    }
    let output = mcp.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn mcp_stdio_recovers_after_invalid_input() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let input = concat!(
        "{\n",
        "[]\n",
        "{\"jsonrpc\":\"2.0\",\"id\":\"bad-args\",\"method\":\"tools/call\",\"params\":{\"name\":\"amesh_whoami\",\"arguments\":[]}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/list\"}\n"
    );
    let output = sandbox.run_text(&["mcp", "--peer-id", "caller"], input, &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 4);
    assert_eq!(replies[0]["error"]["code"], -32700);
    assert_eq!(replies[0]["id"], Value::Null);
    assert_eq!(replies[1]["error"]["code"], -32600);
    assert_eq!(replies[2]["error"]["code"], -32602);
    assert_eq!(replies[2]["id"], "bad-args");
    assert_eq!(replies[3]["id"], 4);
    assert!(!replies[3]["result"]["tools"].as_array().unwrap().is_empty());
}

#[test]
fn mcp_stdio_starts_daemon_when_down_and_reports_auth_errors() {
    let sandbox = Sandbox::new();
    let input = "{\"jsonrpc\":\"2.0\",\"id\":\"request\",\"method\":\"initialize\"}\n";
    let missing = sandbox.run_text(&["mcp"], input, &[]);
    assert!(missing.status.success());
    let missing_reply: Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert_eq!(missing_reply["id"], "request");
    assert_eq!(missing_reply["result"]["serverInfo"]["name"], "amesh");
    assert_eq!(health_name(&sandbox.bind).as_deref(), Some("amesh"));
    let denied = sandbox.run_text(
        &["mcp", "--peer-id", "caller"],
        input,
        &[("AMESH_TOKEN", "wrong-token")],
    );
    assert!(denied.status.success());
    let reply: Value = serde_json::from_slice(&denied.stdout).unwrap();
    assert_eq!(reply["id"], "request");
    assert_eq!(reply["error"]["code"], -32000);
    assert!(reply["error"]["message"]
        .as_str()
        .unwrap()
        .contains("unauthorized"));
}

#[test]
fn mcp_stdio_flushes_before_stdin_closes() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let mut child = sandbox
        .command()
        .args(["mcp", "--peer-id", "caller"])
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut line = String::new();
        let result = BufReader::new(stdout).read_line(&mut line).map(|_| line);
        let _ = tx.send(result);
    });
    let sent = writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0", "id":7, "method":"initialize"})
    );
    let received = rx.recv_timeout(STUCK);
    drop(input);
    let _ = child.kill();
    let _ = child.wait();
    reader.join().unwrap();
    sent.unwrap();
    let line = received
        .expect("response must arrive while stdin remains open")
        .unwrap();
    let response: Value =
        serde_json::from_str(&line).expect("one complete JSON-RPC response per line");
    assert_eq!(response["id"], 7);
    assert_eq!(response["result"]["serverInfo"]["name"], "amesh");
}

#[test]
fn mcp_stdio_reclaims_dead_codex_peer_name() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let folder = sandbox.root.file_name().unwrap().to_string_lossy();
    let expected = format!("{folder}-codex");
    let mut child = sandbox
        .command()
        .arg("mcp")
        .env("AMESH_BACKEND", "codex")
        .spawn()
        .unwrap();
    codex_first_call(&mut child, None);
    let deadline = Instant::now() + STUCK;
    while !hook_ws_alive(&expected) {
        assert!(
            Instant::now() < deadline,
            "MCP must start hook ws at its first tool call"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let deadline = Instant::now() + STUCK;
    let db = rusqlite::Connection::open_with_flags(
        sandbox.root.join("state.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    while !db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM recv_peers WHERE peer_id = ?1)",
            [&expected],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
    {
        assert!(
            Instant::now() < deadline,
            "hook ws must connect before testing disconnect"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let peers = sandbox.json(&["peer", "list"], None);
    let listed = peers.as_array().unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0]["peer_id"], expected);
    assert_eq!(listed[0]["backend"], "codex");
    assert!(
        !hook_ws_alive(&expected),
        "MCP exit must kill hook ws for {expected}"
    );
    let deadline = Instant::now() + STUCK;
    loop {
        let peers = sandbox.json(&["peer", "list"], None);
        let listed = peers.as_array().unwrap();
        if listed.len() == 1 && listed[0]["status"] == "offline" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "dead predecessor must go offline before reclaim: {listed:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = sandbox.run_text(
        &["mcp"],
        &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"amesh_whoami"}})
            .to_string(),
        &[("AMESH_BACKEND", "codex")],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let who: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        who["result"]["content"][0]["text"],
        expected.as_str(),
        "{who}"
    );
    let peers = sandbox.json(&["peer", "list"], None);
    let ids: Vec<_> = peers
        .as_array()
        .unwrap()
        .iter()
        .map(|peer| peer["peer_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        ids,
        vec![expected.clone()],
        "a restarted Codex MCP reclaims its dead predecessor's name instead of drifting to -2: {ids:?}"
    );
}

#[test]
fn mcp_stdio_kills_codex_ws_after_invalid_utf8() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let expected = format!(
        "{}-codex",
        sandbox.root.file_name().unwrap().to_string_lossy()
    );
    let mut child = sandbox
        .command()
        .arg("mcp")
        .env("AMESH_BACKEND", "codex")
        .spawn()
        .unwrap();
    codex_first_call(&mut child, Some("T1"));
    let deadline = Instant::now() + STUCK;
    while !hook_ws_alive(&expected) {
        assert!(
            Instant::now() < deadline,
            "MCP must start hook ws at its first tool call"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    child.stdin.take().unwrap().write_all(b"\xff\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("valid UTF-8"));
    assert!(
        !hook_ws_alive(&expected),
        "MCP input errors must kill hook ws"
    );
}

#[test]
fn codex_mcp_joins_the_session_start_row_at_its_first_tool_call() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let expected = format!(
        "{}-codex",
        sandbox.root.file_name().unwrap().to_string_lossy()
    );
    let mut mcp = sandbox
        .command()
        .arg("mcp")
        .env("AMESH_BACKEND", "codex")
        .spawn()
        .unwrap();
    sandbox.json(
        &["hook", "session", "--backend", "codex"],
        Some(json!({
            "session_id": "01a072fd-thread",
            "cwd": sandbox.root,
            "hook_event_name": "SessionStart"
        })),
    );
    codex_first_call(&mut mcp, Some("01a072fd-thread"));
    let deadline = Instant::now() + STUCK;
    while !hook_ws_alive(&expected) {
        assert!(Instant::now() < deadline, "the MCP must take the row");
        std::thread::sleep(Duration::from_millis(10));
    }
    let peers = sandbox.json(&["peer", "list"], None);
    let codex: Vec<_> = peers
        .as_array()
        .unwrap()
        .iter()
        .filter(|peer| peer["backend"] == "codex")
        .cloned()
        .collect();
    drop(mcp.stdin.take());
    let _ = mcp.kill();
    let _ = mcp.wait();
    assert_eq!(codex.len(), 1, "{codex:?}");
    assert_eq!(codex[0]["peer_id"], expected);
    assert_eq!(codex[0]["session_id"], "01a072fd-thread");
}

#[test]
fn codex_hooks_never_take_an_unbound_peer() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let folder = sandbox.root.file_name().unwrap().to_string_lossy();
    let unbound = format!("{folder}-codex");
    let own = format!("{folder}-codex-2");
    let root = sandbox.root.canonicalize().unwrap();
    /* another thread's MCP that registered without its thread, the only peer in the folder */
    sandbox.json(
        &[
            "peer",
            "register",
            "--peer-id",
            &unbound,
            "--name",
            &unbound,
            "--backend",
            "codex",
            "--path",
            root.to_str().unwrap(),
        ],
        None,
    );
    let payload = json!({"session_id": "Y", "cwd": root});
    let start = sandbox.json(
        &["hook", "session", "--backend", "codex"],
        Some(payload.clone()),
    );
    let context = start["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        context.contains(&format!("you are {own} in circle")),
        "{context}"
    );
    let stop = sandbox.run(&["hook", "stop", "--backend", "codex"], Some(payload));
    assert!(
        stop.status.success(),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );
    let mut rows: Vec<(String, String)> = sandbox
        .json(&["peer", "list"], None)
        .as_array()
        .unwrap()
        .iter()
        .map(|peer| {
            (
                peer["peer_id"].as_str().unwrap().to_string(),
                peer["session_id"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    rows.sort();
    assert_eq!(
        rows,
        vec![(unbound, String::new()), (own, "Y".to_string())],
        "the unbound peer stays another thread's"
    );
}

#[test]
fn mcp_keeper_replaces_a_drainer_that_ended() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let mut mcp = KillChild(Some(
        sandbox
            .command()
            .arg("mcp")
            .env("AMESH_BACKEND", "codex")
            .spawn()
            .unwrap(),
    ));
    codex_first_call(mcp.0.as_mut().unwrap(), Some("T1"));
    /* a drainer writes down the port and the token it can be stopped with */
    let drainer_after = |last: &Value| {
        let deadline = Instant::now() + STUCK;
        loop {
            let owner = fs::read_dir(sandbox.root.join("drainers"))
                .into_iter()
                .flatten()
                .map(|entry| entry.unwrap().path())
                .find(|path| path.extension().is_some_and(|ext| ext == "owner"))
                .and_then(|path| serde_json::from_slice(&fs::read(path).ok()?).ok())
                .filter(|owner: &Value| owner != last);
            if let Some(owner) = owner {
                return owner;
            }
            assert!(Instant::now() < deadline, "no drainer after {last}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let first = drainer_after(&Value::Null);
    let stop = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = first["port"].as_u64().unwrap();
    stop.send_to(
        first["token"].as_str().unwrap().as_bytes(),
        format!("127.0.0.1:{port}"),
    )
    .unwrap();
    drainer_after(&first);
}

#[test]
fn mcp_stdio_registers_distinct_codex_peers_concurrently() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let children: Vec<_> = (0..8)
        .map(|_| {
            let mut child = sandbox
                .command()
                .arg("mcp")
                .env("AMESH_BACKEND", "codex")
                .spawn()
                .unwrap();
            codex_first_call(&mut child, None);
            child
        })
        .collect();
    /* all register while alive; one that exits first may hand its name to a later one */
    let deadline = Instant::now() + STUCK;
    while sandbox
        .json(&["peer", "list"], None)
        .as_array()
        .unwrap()
        .len()
        < 8
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    let outputs: Vec<_> = children
        .into_iter()
        .map(|child| child.wait_with_output().unwrap())
        .collect();
    for output in outputs {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let peers = sandbox.json(&["peer", "list"], None);
    assert_eq!(
        peers.as_array().unwrap().len(),
        8,
        "each MCP must have its own peer: {peers}"
    );
    let third = format!(
        "{}-codex-3",
        sandbox.root.file_name().unwrap().to_string_lossy()
    );
    assert!(peers
        .as_array()
        .unwrap()
        .iter()
        .any(|peer| peer["peer_id"] == third));
}

#[test]
fn mcp_whoami_resolves_unique_live_peer_when_derived_name_is_absent() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let folder = sandbox.root.file_name().unwrap().to_string_lossy();
    let live = format!("{folder}-claude-code-2");
    sandbox.json(
        &[
            "peer",
            "register",
            "--name",
            &live,
            "--peer-id",
            &live,
            "--backend",
            "claude-code",
        ],
        None,
    );
    let output = sandbox.run_text(
        &["mcp"],
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"amesh_whoami"}})
            .to_string(),
        &[("AMESH_BACKEND", "claude-code")],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["result"]["content"][0]["text"], live);
}

fn claude_hook(sandbox: &Sandbox, event: &str, session: &str, cwd: &Path, peer_id: Option<&str>) {
    let mut args = vec!["hook", event, "--backend", "claude-code"];
    args.extend(peer_id.iter().flat_map(|id| ["--peer-id", *id]));
    let payload = json!({"session_id": session, "cwd": cwd}).to_string();
    let output = sandbox.run_text(&args, &payload, &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/* whoami and a call that needs a registered caller, from a Claude MCP started in the root */
fn claude_mcp_identity(sandbox: &Sandbox, session: &str) -> (Value, Value) {
    let input = [
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"amesh_whoami"}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"amesh_list_peers","arguments":{"detail":true}}}),
    ]
    .map(|line| line.to_string())
    .join("\n");
    let output = sandbox.run_text(
        &["mcp"],
        &input,
        &[
            ("AMESH_BACKEND", "claude-code"),
            ("CLAUDE_CODE_SESSION_ID", session),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let replies: Vec<Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 2, "{replies:?}");
    (
        replies[0]["result"]["content"][0]["text"].clone(),
        replies[1].clone(),
    )
}

#[test]
fn claude_mcp_speaks_for_its_session_after_a_suffixed_session_moves() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let folder = sandbox.root.file_name().unwrap().to_string_lossy();
    let mine = format!("{folder}-claude-code-2");
    let moved = sandbox.root.join("sub");
    fs::create_dir(&moved).unwrap();
    claude_hook(&sandbox, "session", "mine", &sandbox.root, Some(&mine));
    claude_hook(&sandbox, "prompt", "mine", &moved, None);
    let (whoami, listed) = claude_mcp_identity(&sandbox, "mine");
    assert_eq!(whoami, mine.as_str());
    assert!(listed["error"].is_null(), "{listed}");
}

#[test]
fn claude_mcp_keeps_two_sessions_in_one_folder_apart() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let folder = sandbox.root.file_name().unwrap().to_string_lossy();
    claude_hook(&sandbox, "session", "first", &sandbox.root, None);
    claude_hook(&sandbox, "session", "second", &sandbox.root, None);
    assert_eq!(
        claude_mcp_identity(&sandbox, "second").0,
        format!("{folder}-claude-code-2").as_str()
    );
    assert_eq!(
        claude_mcp_identity(&sandbox, "first").0,
        format!("{folder}-claude-code").as_str()
    );
}

/* /clear, /resume and /branch put another session into a Claude window, while its MCP servers keep
the first one in their environment. The window stays one peer, and what is sent to it can be
answered. A session that has a name, or that something waits for, keeps it */
#[test]
fn a_claude_window_is_one_peer_whatever_session_it_shows() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let socket = claude_socket_path(&sandbox);
    let inbox = live_inbox(&socket);
    let window = [
        ("AMESH_BACKEND", "claude-code"),
        ("CLAUDE_CODE_SESSION_ID", "first"),
        ("CLAUDE_CODE_MESSAGING_SOCKET", socket.to_str().unwrap()),
    ];
    let files = ["hook-in", "hook-out"].map(|name| sandbox.root.join(name));
    let hook = |event: &str, mut input: Value| {
        input["cwd"] = json!(sandbox.root);
        fs::write(&files[0], input.to_string()).unwrap();
        let mut hook = sandbox.command();
        hook.args(["hook", event]).envs(window);
        hook.stdin(fs::File::open(&files[0]).unwrap());
        hook.stdout(fs::File::create(&files[1]).unwrap());
        assert!(hook.status().unwrap().success(), "{event}");
        fs::read_to_string(&files[1]).unwrap()
    };
    /* one MCP server runs all along, so that a call can come right after a hook has ended */
    let mut server = sandbox.command();
    let mut server = server.arg("mcp").envs(window).spawn().unwrap();
    let calls = server.stdin.take().unwrap();
    let stdout = BufReader::new(server.stdout.take().unwrap());
    let _server = KillChild(Some(server));
    let (tx, replies) = std::sync::mpsc::channel();
    std::thread::spawn(move || stdout.lines().try_for_each(|line| tx.send(line)));
    let tool = |name: &str, arguments: Value| {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}});
        writeln!(&calls, "{call}").unwrap();
        let reply = replies.recv_timeout(STUCK).unwrap().unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert!(reply["error"].is_null(), "{reply}");
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    };
    /* the tools speak under the name a start hook told as soon as it ends */
    let named = |told: &str| {
        let name = told.split("you are ").nth(1).expect(told);
        let name = name.split(' ').next().unwrap().trim_end_matches('.');
        assert_eq!(tool("amesh_whoami", json!({})), name);
        name.to_string()
    };
    let told = |session: &str, source: &str| {
        hook("session", json!({"session_id": session, "source": source}))
    };
    let start = |session: &str, source: &str| named(&told(session, source));
    /* an ask that reaches the inbox starts a turn of the session the window shows */
    let turn = |session: &str, name: &str| {
        let ask = ["peer", "ask", name, session, "--from-peer", "asker"];
        let ask = sandbox.json(&ask, None);
        let cid = ask["correlation_id"].as_str().unwrap().to_string();
        let deadline = Instant::now() + STUCK;
        let mut line = String::new();
        while !line.contains(&cid) {
            assert!(Instant::now() < deadline, "{session}: no ask came");
            match inbox.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    line.clear();
                    BufReader::new(stream).read_line(&mut line).unwrap();
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        hook("prompt", json!({"session_id": session, "prompt": line}));
        cid
    };
    let answer = |cid: &str| {
        let ack = json!({"correlation_id": cid, "message": "done"});
        tool("amesh_ack", ack);
    };
    let left = |peers: &[&String]| {
        let deadline = Instant::now() + STUCK;
        while peers.iter().any(|peer| peer_is_online(&sandbox, peer)) {
            assert!(
                Instant::now() < deadline,
                "the window still feeds {peers:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    claude_hook(&sandbox, "session", "other", &sandbox.root, None);
    sandbox.json(&["peer", "register", "--name", "asker"], None);

    let mine = start("first", "startup");
    answer(&turn("first", &mine));
    for (session, source) in [("second", "clear"), ("third", "resume"), ("fourth", "fork")] {
        assert_eq!(start(session, source), mine, "{source}");
        /* hooks about a session that has left the window change nothing */
        hook(
            "notification",
            json!({"session_id": "first", "notification_type": "idle_prompt"}),
        );
        hook("stop", json!({"session_id": "first"}));
        answer(&turn(session, &mine));
    }

    /* what comes for a session that left is kept for it before the hook prints, here to nobody */
    let open = turn("fourth", &mine);
    let (reader, unread) = std::io::pipe().unwrap();
    drop(reader);
    let mut silent = sandbox.command();
    silent.args(["hook", "session"]).envs(window).stdout(unread);
    let mut silent = silent.spawn().unwrap();
    let input = json!({"session_id": "fifth", "source": "clear", "cwd": sandbox.root});
    write!(silent.stdin.take().unwrap(), "{input}").unwrap();
    assert!(!silent.wait().unwrap().success());
    left(&[&mine]);
    let next = start("fifth", "clear");
    assert_ne!(next, mine, "an ask waits for the fourth session");
    answer(&turn("fifth", &next));
    /* and a stop that comes late does not take it */
    sandbox.json(&["peer", "notify", &mine, "meanwhile"], None);
    assert_eq!(hook("stop", json!({"session_id": "fourth"})), "");
    let activity = &snapshot_row(&sandbox, &mine)["activity"]["state"];
    assert_eq!(activity, "idle", "its turn has ended all the same");
    let back = told("fourth", "resume");
    assert!(back.contains("meanwhile"), "{back}");
    assert_eq!(named(&back), mine);
    /* a start hook that comes late adds a drainer, until the next prompt */
    let late = start("late", "startup");
    wait_for_push(&sandbox, &late);
    answer(&turn("fourth", &mine));
    answer(&open);

    let folder = sandbox.root.file_name().unwrap().to_string_lossy();
    let other = format!("{folder}-claude-code");
    assert_eq!(start("other", "resume"), other);
    answer(&turn("other", &other));
    left(&[&mine, &next, &late]);
}

#[test]
fn mcp_wait_honors_timeout_seconds_past_five() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.json(&["peer", "register", "--name", "a", "--peer-id", "a"], None);
    sandbox.json(&["peer", "register", "--name", "b", "--peer-id", "b"], None);
    let ask = sandbox.json(&["peer", "ask", "b", "stay-open", "--from-peer", "a"], None);
    let cid = ask["correlation_id"].as_str().unwrap();
    let mut child = sandbox
        .command()
        .args(["mcp"])
        .env("AMESH_PEER_ID", "a")
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut line = String::new();
        let result = BufReader::new(stdout).read_line(&mut line).map(|_| line);
        let _ = tx.send(result);
    });
    let started = Instant::now();
    writeln!(
        input,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "amesh_wait",
                "arguments": {"correlation_id": cid, "timeout_seconds": 8}
            }
        })
    )
    .unwrap();
    let received = rx.recv_timeout(STUCK);
    drop(input);
    let _ = child.kill();
    let _ = child.wait();
    reader.join().unwrap();
    let elapsed = started.elapsed();
    let line = received.expect("wait must return").unwrap();
    let response: Value = serde_json::from_str(&line).unwrap();
    assert!(
        response.get("error").is_none(),
        "mcp wait error: {response} elapsed={elapsed:?}"
    );
    assert!(
        elapsed >= Duration::from_secs(6),
        "wait returned in {elapsed:?}; still capped at 5s"
    );
}

struct KillChild(Option<Child>);

impl KillChild {
    fn stop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn stop_take(&mut self) -> Option<std::process::Output> {
        let mut child = self.0.take()?;
        let _ = child.kill();
        child.wait_with_output().ok()
    }
}

impl Drop for KillChild {
    fn drop(&mut self) {
        self.stop();
    }
}

/* setsid and lsof fixture */
#[cfg(unix)]
#[test]
fn drop_reaps_detached_child_holding_serve_log_before_bind() {
    let sandbox = Sandbox::new();
    let bind = sandbox.bind.clone();
    let log_path = sandbox.root.join("serve.log");
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .unwrap();
    let port: u16 = bind.rsplit(':').next().unwrap().parse().unwrap();
    /* the holder goes on to bind only once its stdin closes, so the test sets the order of
    Drop and bind and no clock does */
    let mut cmd = Command::new("python3");
    cmd.arg("-c")
        .arg(format!(
            "import os,socket,sys,time\nos.setsid()\nsys.stdout.write('ready\\n');sys.stdout.flush()\nsys.stdin.read()\nsys.stdout.write('bind\\n');sys.stdout.flush()\ns=socket.socket();s.bind(('127.0.0.1',{port}));s.listen(1)\ntime.sleep(30)\n"
        ))
        .stdin(Stdio::piped())
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log));
    let mut guard = KillChild(Some(cmd.spawn().unwrap()));
    let gate = guard.0.as_mut().unwrap().stdin.take().unwrap();
    let child_pid = guard.0.as_ref().unwrap().id();
    let deadline = Instant::now() + STUCK;
    let mut ready = false;
    while Instant::now() < deadline {
        if fs::read_to_string(&log_path)
            .unwrap_or_default()
            .contains("ready")
        {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let holders = log_holder_pids(&log_path).unwrap_or_else(|error| panic!("{error}"));
    let listening_before = listen_pids(&bind);
    /* this descriptor survives the sandbox's remove_dir_all, so the marker can be read from
    the log itself: no file outside the sandbox, nothing to clean up */
    let mut reader = fs::File::open(&log_path).unwrap();
    let started = Instant::now();
    drop(sandbox);
    let drop_took = started.elapsed();
    let reaped = guard
        .0
        .as_mut()
        .and_then(|child| child.try_wait().ok().flatten());
    /* a holder that outlived Drop binds now, and is given the time to show it */
    drop(gate);
    let mut after = String::new();
    let deadline = Instant::now() + STUCK;
    loop {
        reader.read_to_string(&mut after).unwrap();
        if reaped.is_some() || after.contains("bind") || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let reached_bind = after.contains("bind");
    if reaped.is_some() {
        guard.0 = None;
    }
    let listening_after = listen_pids(&bind);
    assert!(
        ready,
        "serve.log must contain ready written after os.setsid"
    );
    assert!(
        holders.contains(&child_pid),
        "lsof must see the child on serve.log after ready; holders={holders:?} pid={child_pid}"
    );
    assert!(
        listening_before.is_empty(),
        "bind must still be in the future: {listening_before:?}"
    );
    assert!(
        !reached_bind,
        "Drop let the holder reach its bind attempt before reaping it: {after:?}"
    );
    assert!(
        reaped.is_some(),
        "Drop must reap the detached serve.log holder before bind"
    );
    assert!(
        listening_after.is_empty(),
        "delayed bind must not appear after Drop: {listening_after:?}"
    );
    /* every test pays this Drop at its end. By default only a cleanup that waits out its own
    deadlines is caught; AMESH_TEST_DROP_MS sets a real budget on a quiet machine */
    let budget = std::env::var("AMESH_TEST_DROP_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .map_or(STUCK, Duration::from_millis);
    eprintln!("sandbox drop with a detached log holder: {drop_took:?} of {budget:?}");
    assert!(
        drop_took < budget,
        "Sandbox::drop took {drop_took:?} to reap a detached serve.log holder; its budget is {budget:?}"
    );
}

/* lsof and SIGSTOP */
#[cfg(unix)]
#[test]
fn lsof_sees_inherited_log_fd_while_child_stopped() {
    let sandbox = Sandbox::new();
    let log_path = sandbox.root.join("serve.log");
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .unwrap();
    let mut cmd = Command::new("python3");
    cmd.arg("-c")
        .arg("import os,time\nos.setsid()\ntime.sleep(120)\n")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log));
    let mut guard = KillChild(Some(cmd.spawn().unwrap()));
    let pid = guard.0.as_ref().unwrap().id();
    assert!(
        Command::new("kill")
            .args(["-STOP", &pid.to_string()])
            .status()
            .unwrap()
            .success(),
        "SIGSTOP {pid}"
    );
    let deadline = Instant::now() + STUCK;
    let mut holders = Vec::new();
    while Instant::now() < deadline {
        holders = log_holder_pids(&log_path).unwrap_or_else(|error| panic!("{error}"));
        if holders.contains(&pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        holders.contains(&pid),
        "lsof must see SIGSTOP child holding inherited serve.log; holders={holders:?} pid={pid}"
    );
    let _ = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status();
    if let Some(child) = guard.0.as_mut() {
        let _ = child.wait();
        guard.0 = None;
    }
}

/* setsid fixture */
#[cfg(unix)]
#[test]
fn drop_reaps_setsid_amesh_serve_after_bind() {
    let sandbox = Sandbox::new();
    let bind = sandbox.bind.clone();
    let root = sandbox.root.clone();
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("serve.log"))
        .unwrap();
    let exe = sandbox.amesh();
    let mut cmd = Command::new("python3");
    cmd.arg("-c")
        .arg(format!(
            "import os\nos.setsid()\nos.execv({exe:?}, [{exe:?}, 'serve'])"
        ))
        .env("AMESH_BIND", &bind)
        .env("AMESH_TOKEN", "cli-test-token")
        .env("AMESH_STATE", root.join("state.json"))
        .env_remove("AMESH_PEER_ID")
        .current_dir(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log));
    let mut guard = KillChild(Some(cmd.spawn().unwrap()));
    let pid = guard.0.as_ref().unwrap().id();
    let deadline = Instant::now() + STUCK;
    while health_name(&bind).as_deref() != Some("amesh") {
        assert!(Instant::now() < deadline, "setsid amesh serve must bind");
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(sandbox);
    let reaped = guard
        .0
        .as_mut()
        .and_then(|child| child.try_wait().ok().flatten());
    if reaped.is_some() {
        guard.0 = None;
    }
    assert!(
        reaped.is_some(),
        "Drop must reap setsid amesh serve pid={pid}"
    );
    assert!(
        listen_pids(&bind).is_empty(),
        "setsid amesh serve must not keep the port after Drop"
    );
    assert!(
        !root.exists(),
        "sandbox dir must go after reaping the setsid serve"
    );
}

#[test]
fn help_and_invalid_commands_exit() {
    let sandbox = Sandbox::new();
    let help = sandbox.run(&["--help"], None);
    assert!(help.status.success());
    let help_out = String::from_utf8_lossy(&help.stdout);
    let bare = sandbox.command().output().unwrap();
    assert!(bare.status.success());
    assert!(String::from_utf8_lossy(&bare.stdout).contains("serve"));
    assert!(help_out.contains("setup"));
    assert!(help_out.contains("uninstall"));
    assert!(help_out.contains("gc"));
    assert!(help_out.contains("bridge"));
    assert!(help_out.contains("thread-id"));
    assert!(help_out.contains("ask-many"));
    assert!(help_out.contains("wait"));
    assert!(!sandbox.run(&["bridge"], None).status.success());
    assert!(!sandbox
        .run(&["bridge", "--peer-id", "x"], None)
        .status
        .success());
    for args in [
        vec!["jobs", "run", "id"],
        vec!["schedule", "create", "peer", "text", "--cron", "* * * * *"],
        vec!["wat"],
    ] {
        assert!(!sandbox.run(&args, None).status.success(), "{args:?}");
    }
}

#[test]
fn doctor_reports_checks_when_the_daemon_is_down() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(sandbox.root.join(".codex")).unwrap();
    fs::write(
        sandbox.root.join(".codex/hooks.json"),
        r#"{"note":"amesh"}"#,
    )
    .unwrap();
    let output = sandbox.run(&["doctor", "--home", sandbox.root.to_str().unwrap()], None);
    assert!(!output.status.success());
    let report: Value =
        serde_json::from_slice(&output.stdout).expect("doctor must print its diagnostic report");
    assert_eq!(report["daemon"]["ok"], false);
    assert!(report["daemon"]["error"].as_str().is_some());
    assert_eq!(report["runtimes"]["codex"]["hooks_installed"], false);
    assert_eq!(report["runtimes"]["codex"]["mcp_installed"], false);
}

fn doctor_socket_length_case(overlong: bool, multibyte: bool) {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let limit = if cfg!(target_os = "macos") { 103 } else { 107 };
    let socket = |home: &Path| {
        home.join("app-server-control")
            .join("app-server-control.sock")
    };
    let base = socket(&sandbox.root.join("x"));
    let room = limit - base.as_os_str().as_encoded_bytes().len();
    let bytes = limit + usize::from(overlong);
    let name = if multibyte {
        format!("{}中", "x".repeat(room - 1))
    } else {
        "x".repeat(room + 1 + usize::from(overlong))
    };
    let home = sandbox.root.join(name);
    let path = socket(&home);
    assert_eq!(path.as_os_str().as_encoded_bytes().len(), bytes);
    let output = sandbox.run_text(&["doctor"], "", &[("CODEX_HOME", home.to_str().unwrap())]);
    assert!(output.status.success(), "{:?}", output);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["daemon"]["ok"], true);
    let check = &report["runtimes"]["codex"]["app_server_socket"];
    assert_eq!(check["path"], path.to_str().unwrap());
    assert_eq!(check["ok"], !overlong, "{path:?}: {check}");
    if overlong {
        assert_eq!(
            check["error"],
            format!(
                "App Server socket path '{}' is {bytes} bytes (limit {limit})",
                path.display()
            )
        );
    } else {
        assert!(check["error"].is_null(), "{check}");
    }
}

#[test]
fn doctor_socket_length_accepts_the_limit() {
    doctor_socket_length_case(false, false);
}

#[test]
fn doctor_socket_length_rejects_one_byte_over() {
    doctor_socket_length_case(true, false);
}

#[test]
fn doctor_socket_length_counts_multibyte_names() {
    doctor_socket_length_case(true, true);
}

#[test]
fn codex_delivery_reports_an_overlong_app_server_socket() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let worker = sandbox.id("worker");
    register_drain_peer(&sandbox, "codex");
    let home = sandbox.root.join("x".repeat(120));
    let path = home
        .join("app-server-control")
        .join("app-server-control.sock");
    let limit = if cfg!(target_os = "macos") { 103 } else { 107 };
    let expected = format!(
        "App Server socket path '{}' is {} bytes (limit {limit})",
        path.display(),
        path.as_os_str().as_encoded_bytes().len()
    );
    let log = sandbox.root.join("overlong.log");
    let _hook = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", worker, "--backend", "codex"])
            .env("CODEX_HOME", &home)
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    ));
    sandbox.json(&["peer", "notify", worker, "socket-path-marker"], None);
    let deadline = Instant::now() + STUCK;
    loop {
        let output = fs::read_to_string(&log).unwrap();
        if output.contains(&expected) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "expected {expected}; got {output}"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn doctor_pi_case(case: &str) {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let home = sandbox.root.join("profile with spaces");
    fs::create_dir_all(&home).unwrap();
    let home_arg = home.to_str().unwrap();
    let mut setup = vec!["setup", "pi", "--home", home_arg];
    if case == "pinned" {
        setup.extend(["--peer-id", "pinned-id"]);
    }
    assert!(sandbox.run(&setup, None).status.success());
    let path = home.join(".pi/agent/extensions/amesh.ts");
    let original = fs::read_to_string(&path).unwrap();
    let source = match case {
        "current" => original,
        "legacy" => original
            .lines()
            .filter(|line| !line.starts_with("const agentDir = "))
            .collect::<Vec<_>>()
            .join("\n"),
        "legacy-missing" => original
            .lines()
            .filter(|line| {
                !line.starts_with("const agentDir = ") && !line.starts_with("const build = ")
            })
            .collect::<Vec<_>>()
            .join("\n"),
        "legacy-invalid" => original
            .lines()
            .filter(|line| !line.starts_with("const agentDir = "))
            .map(|line| {
                if line.starts_with("const build = ") {
                    "const build = broken;"
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        "unowned" => "export default function NotAmesh() {}\n".to_string(),
        "missing" => original
            .lines()
            .filter(|line| !line.starts_with("const build = "))
            .collect::<Vec<_>>()
            .join("\n"),
        "invalid" => original
            .lines()
            .map(|line| {
                if line.starts_with("const build = ") {
                    "const build = broken;"
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        "foreign" => {
            let foreign = sandbox.root.join("foreign amesh");
            stage_executable(&sandbox.amesh(), &foreign).unwrap();
            original
                .lines()
                .map(|line| {
                    if line.starts_with("const executable = ") {
                        format!("const executable = {};", json!(foreign))
                    } else if line.starts_with("const build = ") {
                        "const build = \"stale\";".to_string()
                    } else {
                        line.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        "relative" => original
            .lines()
            .map(|line| {
                if line.starts_with("const executable = ") {
                    "const executable = \"./amesh\";"
                } else if line.starts_with("const build = ") {
                    "const build = \"stale\";"
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => original
            .lines()
            .map(|line| {
                if line.starts_with("const build = ") {
                    "const build = \"stale\";"
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
    };
    fs::write(&path, source.as_bytes()).unwrap();
    let before = fs::read(&path).unwrap();
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    let result = sandbox.json(&["doctor", "--home", home_arg], None);
    assert_eq!(fs::read(&path).unwrap(), before, "doctor must not write");
    assert_eq!(
        fs::metadata(&path).unwrap().modified().unwrap(),
        modified,
        "doctor must not rewrite"
    );
    let extension = &result["runtimes"]["pi"]["extension"];
    match case {
        "unowned" => assert!(extension.is_null(), "{result}"),
        "current" => assert_eq!(extension["stale"], false, "{result}"),
        "missing" | "invalid" => {
            assert!(extension["stale"].is_null(), "{result}");
            assert_eq!(extension["executable"], json!(sandbox.amesh()), "{result}");
            assert!(extension["refresh"].is_null(), "{result}");
        }
        "foreign" => {
            assert_eq!(extension["stale"], true, "{result}");
            assert_eq!(
                extension["executable"],
                json!(sandbox.root.join("foreign amesh"))
            );
            assert!(extension["refresh"].is_null(), "{result}");
        }
        "relative" => {
            assert_eq!(extension["stale"], true, "{result}");
            assert_eq!(extension["executable"], "./amesh", "{result}");
            assert!(extension["refresh"].is_null(), "{result}");
            assert!(extension["restart"].is_null(), "{result}");
        }
        _ => {
            assert_eq!(extension["stale"], true, "{result}");
            let exe = sandbox.amesh();
            let canonical_home = resolved_path(&home);
            let mut expected = vec![
                exe.to_str().unwrap(),
                "setup",
                "pi",
                "--home",
                canonical_home.to_str().unwrap(),
            ];
            if case == "pinned" {
                expected.extend(["--peer-id", "pinned-id"]);
            }
            assert_eq!(extension["refresh"], json!(expected), "{result}");
            assert_eq!(
                extension["restart"],
                "start new Pi sessions after setup; running Pi sessions keep the old extension",
                "{result}"
            );
        }
    }
}

#[test]
fn doctor_pi_current() {
    doctor_pi_case("current");
}
#[test]
fn doctor_pi_legacy_extension_requires_refresh() {
    doctor_pi_case("legacy");
}

#[test]
fn doctor_pi_legacy_without_build_requires_refresh() {
    doctor_pi_case("legacy-missing");
}

#[test]
fn doctor_pi_legacy_with_invalid_build_requires_refresh() {
    doctor_pi_case("legacy-invalid");
}

#[test]
fn setup_from_refreshes_a_legacy_pi_extension() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let home = sandbox.root.join("legacy home");
    fs::create_dir_all(&home).unwrap();
    let home_arg = home.to_str().unwrap();
    let setup = sandbox.run(
        &["setup", "pi", "--home", home_arg, "--peer-id", "pinned-id"],
        None,
    );
    assert!(setup.status.success(), "{setup:?}");
    let extension = home.join(".pi/agent/extensions/amesh.ts");
    let source = fs::read_to_string(&extension).unwrap();
    let legacy = source
        .lines()
        .filter(|line| !line.starts_with("const agentDir = "))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&extension, legacy).unwrap();
    let executable = sandbox.amesh();
    let result = sandbox.run(
        &[
            "setup",
            "pi",
            "--home",
            home_arg,
            "--from",
            executable.to_str().unwrap(),
        ],
        None,
    );
    assert!(result.status.success(), "{result:?}");
    let refreshed = fs::read_to_string(&extension).unwrap();
    let directory = refreshed
        .lines()
        .find_map(|line| line.strip_prefix("const agentDir = ")?.strip_suffix(';'))
        .unwrap();
    let directory: String = serde_json::from_str(directory).unwrap();
    assert_eq!(
        fs::canonicalize(directory).unwrap(),
        fs::canonicalize(home.join(".pi/agent")).unwrap()
    );
    assert!(refreshed.contains("const peerId = \"pinned-id\";"));
    let report = sandbox.json(&["doctor", "--home", home_arg], None);
    assert_eq!(report["runtimes"]["pi"]["extension"]["stale"], false);
}
#[test]
fn doctor_pi_stale_pinned() {
    doctor_pi_case("pinned");
}
#[test]
fn doctor_pi_stale_unpinned() {
    doctor_pi_case("unpinned");
}
#[test]
fn doctor_pi_foreign() {
    doctor_pi_case("foreign");
}
#[test]
fn doctor_pi_relative_executable_has_no_refresh() {
    doctor_pi_case("relative");
}
#[test]
fn doctor_pi_unowned() {
    doctor_pi_case("unowned");
}
#[test]
fn doctor_pi_missing_build() {
    doctor_pi_case("missing");
}
#[test]
fn doctor_pi_invalid_build() {
    doctor_pi_case("invalid");
}

#[test]
fn configured_profiles_receive_setup() {
    let sandbox = Sandbox::new();
    let profile = sandbox.root.join("profile");
    let mut missing = Vec::new();
    for (runtime, key, files) in [
        ("codex", "CODEX_HOME", ["hooks.json", "config.toml"]),
        (
            "claude-code",
            "CLAUDE_CONFIG_DIR",
            ["settings.json", ".claude.json"],
        ),
    ] {
        let output = sandbox.run_text(&["setup", runtime], "", &[(key, profile.to_str().unwrap())]);
        assert!(output.status.success(), "{output:?}");
        for file in files {
            if !profile.join(file).is_file() {
                missing.push((runtime, file));
            }
        }
    }
    assert!(missing.is_empty(), "missing profile files: {missing:?}");
}

#[test]
fn codex_setup_trusts_hooks_at_the_resolved_profile_path() {
    let sandbox = Sandbox::new();
    let profile = sandbox.root.join("profile");
    let mut failed = Vec::new();
    for configured in ["profile", "codex-link"] {
        if configured == "codex-link" {
            symlink_dir(&profile, sandbox.root.join(configured)).unwrap();
        }
        let output = sandbox.run_text(&["setup", "codex"], "", &[("CODEX_HOME", configured)]);
        assert!(output.status.success(), "{output:?}");
        let config: toml_edit::DocumentMut = fs::read_to_string(profile.join("config.toml"))
            .unwrap()
            .parse()
            .unwrap();
        let hooks = resolved_path(&profile).join("hooks.json");
        let records = config["hooks"]["state"].as_table_like().unwrap();
        for label in ["session_start", "user_prompt_submit", "stop"] {
            if !records.contains_key(&format!("{}:{label}:0:0", hooks.display())) {
                failed.push((configured, label));
            }
        }
        fs::remove_file(profile.join("config.toml")).unwrap();
    }
    assert!(
        failed.is_empty(),
        "missing canonical trust keys: {failed:?}"
    );
}

#[test]
fn configured_profiles_are_used_for_doctor_and_uninstall() {
    let sandbox = Sandbox::new();
    let profile = sandbox.root.join("profile");
    fs::create_dir(&profile).unwrap();
    let home = sandbox.root.to_str().unwrap();
    let env = [
        ("CODEX_HOME", profile.to_str().unwrap()),
        ("CLAUDE_CONFIG_DIR", profile.to_str().unwrap()),
        ("PATH", profile.to_str().unwrap()),
    ];
    let output = sandbox.run_text(&["setup", "--home", home], "", &env);
    assert!(output.status.success(), "{output:?}");
    /* the App Server is looked for under CODEX_HOME, which is not the profile --home names */
    fs::write(profile.join("codex"), "").unwrap();
    let named = sandbox.run_text(&["doctor", "--home", home], "", &env);
    let named: Value = serde_json::from_slice(&named.stdout).unwrap();
    assert_eq!(named["runtimes"]["codex"]["app_server_socket"]["ok"], true);
    fs::remove_file(profile.join("codex")).unwrap();
    for (source, destination) in [
        (".codex/hooks.json", "hooks.json"),
        (".codex/config.toml", "config.toml"),
        (".claude/settings.json", "settings.json"),
        (".claude.json", ".claude.json"),
    ] {
        fs::rename(sandbox.root.join(source), profile.join(destination)).unwrap();
    }
    let doctor = || -> Value {
        let doctor = sandbox.run_text(&["doctor"], "", &env);
        serde_json::from_slice(&doctor.stdout).unwrap()
    };
    /* hooks alone bring Codex no message, so a missing App Server is an error, but not where there
    is no Codex: a bare setup writes its hooks there too */
    let server = || doctor()["runtimes"]["codex"]["app_server_socket"]["ok"].clone();
    assert_eq!(server(), true, "no Codex");
    fs::write(profile.join("codex"), "").unwrap();
    assert_eq!(server(), false, "a Codex without an App Server");
    let socket = profile.join("app-server-control/app-server-control.sock");
    fs::create_dir(socket.parent().unwrap()).unwrap();
    fs::write(&socket, "").unwrap();
    assert_eq!(server(), true, "a Codex with an App Server");
    let report = doctor();
    let mut removed = 0;
    for runtime in ["codex", "claude-code"] {
        let uninstall = sandbox.run_text(&["uninstall", runtime, "--apply", "true"], "", &env);
        assert!(uninstall.status.success(), "{uninstall:?}");
        let removal: Value = serde_json::from_slice(&uninstall.stdout).unwrap();
        removed += removal["would_remove"].as_array().unwrap().len();
    }
    assert_eq!(
        (
            &report["runtimes"]["codex"]["hooks_installed"],
            &report["runtimes"]["codex"]["mcp_installed"],
            &report["runtimes"]["claude-code"]["hooks_installed"],
            &report["runtimes"]["claude-code"]["mcp_installed"],
            removed,
        ),
        (&json!(true), &json!(true), &json!(true), &json!(true), 4)
    );
    fs::remove_file(socket).unwrap();
    assert_eq!(server(), true, "a Codex without the hooks");
    let report = doctor();
    for runtime in ["codex", "claude-code"] {
        assert_eq!(report["runtimes"][runtime]["hooks_installed"], false);
        assert_eq!(report["runtimes"][runtime]["mcp_installed"], false);
    }
}

#[test]
fn doctor_checks_mcp_ownership() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(sandbox.root.join(".codex")).unwrap();
    fs::write(
        sandbox.root.join(".codex/config.toml"),
        "[mcp_servers.amesh]\ncommand = '/usr/bin/false'\nargs = ['mcp']\n[mcp_servers.other.env]\nAMESH_BACKEND = 'codex'\n",
    )
    .unwrap();
    fs::write(
        sandbox.root.join(".claude.json"),
        r#"{"mcpServers":{"amesh":{"command":"/usr/bin/false","args":["mcp"]}}}"#,
    )
    .unwrap();
    let doctor = sandbox.run(&["doctor"], None);
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(
        (
            &report["runtimes"]["codex"]["mcp_installed"],
            &report["runtimes"]["claude-code"]["mcp_installed"],
        ),
        (&json!(false), &json!(false)),
    );
}

#[test]
fn claude_setup_accepts_the_backend_alias() {
    let sandbox = Sandbox::new();
    let output = sandbox.run(&["setup", "claude"], None);
    assert!(output.status.success(), "{output:?}");
    let settings = fs::read_to_string(sandbox.root.join(".claude/settings.json")).unwrap();
    assert!(settings.contains("--backend=claude-code"));
}

#[test]
fn claude_hook_accepts_the_backend_alias() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let output = sandbox.run(
        &[
            "hook",
            "session",
            "--backend",
            "claude",
            "--peer-id",
            "alias",
        ],
        Some(json!({"session_id":"claude-alias", "cwd": sandbox.root})),
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(snapshot_row(&sandbox, "alias")["backend"], "claude-code");
}

#[test]
fn doctor_reports_state_db_from_amesh_state_and_home() {
    let mut sandbox = Sandbox::new();
    let home = sandbox.root.to_str().unwrap().to_string();
    let env_db = sandbox.root.join("state.db");
    let down = sandbox.run(&["doctor", "--home", &home], None);
    let report: Value = serde_json::from_slice(&down.stdout).unwrap();
    assert_eq!(report["state"]["ok"], false);
    assert_eq!(
        report["state"]["path"].as_str().unwrap(),
        env_db.to_str().unwrap()
    );
    sandbox.start();
    let up = sandbox.json(&["doctor", "--home", &home], None);
    assert_eq!(up["state"]["ok"], true);
    assert_eq!(
        up["state"]["path"].as_str().unwrap(),
        env_db.to_str().unwrap()
    );
    let home_db = sandbox.root.join(".amesh").join("state.db");
    fs::create_dir_all(home_db.parent().unwrap()).unwrap();
    fs::write(&home_db, []).unwrap();
    let output = sandbox
        .command()
        .env_remove("AMESH_STATE")
        .args(["doctor", "--home", &home])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["state"]["ok"], true);
    assert_eq!(
        report["state"]["path"].as_str().unwrap(),
        home_db.canonicalize().unwrap().to_str().unwrap()
    );
}

#[test]
fn setup_merges_hooks_and_preserves_existing_settings() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(sandbox.root.join(".claude")).unwrap();
    fs::create_dir_all(sandbox.root.join(".codex")).unwrap();
    let keep = json!({"model": "keep", "hooks": {"Stop": [{"hooks": [
        {"type": "command", "command": "keep-me"},
        {"type": "command", "command": "echo amesh hook stop"}
    ]}]}});
    fs::write(sandbox.root.join(".claude/settings.json"), keep.to_string()).unwrap();
    fs::write(sandbox.root.join(".codex/hooks.json"), keep.to_string()).unwrap();
    fs::write(
        sandbox.root.join(".codex/config.toml"),
        "# preserve\nmodel = 'keep'\n[features]\nhooks=false\n",
    )
    .unwrap();
    fs::write(
        sandbox.root.join(".claude.json"),
        json!({
            "theme": "keep",
            "mcpServers": {
                "other": {"command": "keep-me"},
                "amesh": {
                    "command": "old",
                    "env": {"USER_EXTRA": "keep", "AMESH_BACKEND": "stale"}
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let root = sandbox.root.to_str().unwrap();
    for _ in 0..2 {
        let output = sandbox.run(&["setup", "--home", root], None);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    for path in [".claude/settings.json", ".codex/hooks.json"] {
        let config: Value =
            serde_json::from_slice(&fs::read(sandbox.root.join(path)).unwrap()).unwrap();
        assert_eq!(config["model"], "keep");
        assert_eq!(config["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert_eq!(config["hooks"]["Stop"][0]["hooks"][0]["command"], "keep-me");
        assert_eq!(
            config["hooks"]["Stop"][0]["hooks"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(config["hooks"]["SessionStart"].as_array().unwrap().len(), 1);
        assert_eq!(
            config["hooks"]["UserPromptSubmit"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
    let config = fs::read_to_string(sandbox.root.join(".codex/config.toml")).unwrap();
    assert!(config.contains("# preserve"));
    assert!(config.contains("model = 'keep'"));
    assert!(config.contains("hooks = true"));
    assert!(config.contains("trusted_hash"));
    assert!(config.contains("[mcp_servers.amesh]"));
    assert!(config.contains("args = [\"mcp\"]"));
    assert!(config.contains("AMESH_BIND"));
    assert!(config.contains("AMESH_BACKEND"));
    let extension = fs::read_to_string(sandbox.root.join(".pi/agent/extensions/amesh.ts")).unwrap();
    assert!(extension.contains("const peerId"));
    {
        use sha2::{Digest, Sha256};
        let template =
            fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/src/cli/pi_hook.js")).unwrap();
        let catalog = extension
            .lines()
            .find_map(|line| line.strip_prefix("const catalog = ")?.strip_suffix(';'))
            .expect("the installed extension embeds the Hub catalogue");
        let mut digest = Sha256::new();
        digest.update(template);
        digest.update(catalog.as_bytes());
        let digest = format!("{:x}", digest.finalize());
        let build = format!("const build = \"pi-{}\";", &digest[..16]);
        assert!(
            extension.contains(&build),
            "the extension names the template and catalogue it was rendered from"
        );
    }
    let doctor = sandbox.run(&["doctor", "--home", root], None);
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(report["runtimes"]["pi"]["hooks_installed"], true);
    assert_eq!(report["runtimes"]["claude-code"]["hooks_installed"], true);
    assert_eq!(report["runtimes"]["codex"]["hooks_installed"], true);
    assert_eq!(report["runtimes"]["codex"]["mcp_installed"], true);
    assert_eq!(report["runtimes"]["claude-code"]["mcp_installed"], true);
    let claude_mcp: Value =
        serde_json::from_slice(&fs::read(sandbox.root.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(claude_mcp["theme"], "keep");
    assert_eq!(claude_mcp["mcpServers"]["other"]["command"], "keep-me");
    assert_eq!(claude_mcp["mcpServers"]["amesh"]["args"], json!(["mcp"]));
    assert_eq!(
        claude_mcp["mcpServers"]["amesh"]["env"]["AMESH_BACKEND"],
        "claude-code"
    );
    assert_eq!(
        claude_mcp["mcpServers"]["amesh"]["env"]["USER_EXTRA"],
        "keep"
    );
    assert!(extension.contains("session_start"));
    assert!(extension.contains("before_agent_start"));
    assert!(extension.contains("agent_end"));
    assert!(!sandbox.root.join(".amesh/config.yaml").exists());
    let with_id = sandbox.run(&["setup", "--home", root, "--peer-id", "alice"], None);
    assert!(
        with_id.status.success(),
        "{}",
        String::from_utf8_lossy(&with_id.stderr)
    );
    assert!(String::from_utf8_lossy(&with_id.stderr).contains("--peer-id not applied"));
    let opencode = fs::read_to_string(
        sandbox
            .root
            .join(".config/opencode/plugins/amesh/server.js"),
    )
    .unwrap();
    assert!(!opencode.contains("alice"));
    let config = fs::read_to_string(sandbox.root.join(".codex/config.toml")).unwrap();
    assert!(config.contains("AMESH_PEER_ID"));
    assert!(config.contains("AMESH_BACKEND"));
    assert!(config.contains("alice"));
    let claude = fs::read_to_string(sandbox.root.join(".claude/settings.json")).unwrap();
    assert!(claude.contains("--peer-id='alice'") || claude.contains("--peer-id=alice"));
    let claude_mcp: Value =
        serde_json::from_slice(&fs::read(sandbox.root.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(
        claude_mcp["mcpServers"]["amesh"]["env"]["AMESH_PEER_ID"],
        "alice"
    );
    let extension = fs::read_to_string(sandbox.root.join(".pi/agent/extensions/amesh.ts")).unwrap();
    assert!(extension.contains("alice"));
    /* not as amesh lays it out, so a rewrite shows */
    let compact = claude_mcp.to_string();
    fs::write(sandbox.root.join(".claude.json"), &compact).unwrap();
    let again = sandbox.run(&["setup", "--home", root], None);
    assert!(
        again.status.success(),
        "{}",
        String::from_utf8_lossy(&again.stderr)
    );
    let text = fs::read_to_string(sandbox.root.join(".claude.json")).unwrap();
    assert_eq!(text, compact, "setup had nothing to change here");
    let claude_mcp: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        claude_mcp["mcpServers"]["amesh"]["env"]["AMESH_PEER_ID"],
        "alice"
    );
    assert_eq!(
        claude_mcp["mcpServers"]["amesh"]["env"]["USER_EXTRA"],
        "keep"
    );
}

#[test]
fn setup_pi_disables_amesh_in_pi_mcp_config() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.to_str().unwrap();
    let config = sandbox.root.join(".pi/agent/mcp.json");

    /* a pi without an MCP config gets none */
    assert!(sandbox
        .run(&["setup", "pi", "--home", root], None)
        .status
        .success());
    assert!(!config.exists());

    fs::write(
        &config,
        json!({
            "imports": ["claude-code"],
            "mcpServers": {"context7": {"command": "context7-mcp", "env": {"KEY": "${KEY}"}}},
            "settings": {"toolPrefix": "server"}
        })
        .to_string(),
    )
    .unwrap();
    let output = sandbox.run(&["setup", "pi", "--home", root], None);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let written: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    assert_eq!(written["mcpServers"]["amesh"], json!({"disabled": true}));
    assert_eq!(written["mcpServers"]["context7"]["env"]["KEY"], "${KEY}");
    assert_eq!(written["imports"], json!(["claude-code"]));
    assert_eq!(written["settings"]["toolPrefix"], "server");

    /* already disabled: the file is not rewritten */
    let inode = file_identity(&config);
    assert!(sandbox
        .run(&["setup", "pi", "--home", root], None)
        .status
        .success());
    assert_eq!(file_identity(&config), inode);

    /* an amesh entry the user wrote keeps its fields */
    fs::write(
        &config,
        json!({"mcpServers": {"amesh": {"command": "amesh", "args": ["mcp"], "disabled": false}}})
            .to_string(),
    )
    .unwrap();
    assert!(sandbox
        .run(&["setup", "pi", "--home", root], None)
        .status
        .success());
    let written: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    assert_eq!(
        written["mcpServers"]["amesh"],
        json!({"command": "amesh", "args": ["mcp"], "disabled": true})
    );
}

#[test]
fn setup_pi_leaves_an_unusable_mcp_config_alone() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.to_str().unwrap();
    let config = sandbox.root.join(".pi/agent/mcp.json");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    let mut failures = Vec::new();
    for (name, text) in [
        (
            "comments",
            "{\n  // pi-mcp-adapter accepts comments\n  \"imports\": [\"claude-code\"]\n}\n",
        ),
        ("servers not an object", "{\"mcpServers\": \"oops\"}"),
        (
            "amesh not an object",
            "{\"mcpServers\": {\"amesh\": \"x\"}}",
        ),
        ("config not an object", "[1]"),
    ] {
        fs::write(&config, text).unwrap();
        let output = sandbox.run(&["setup", "pi", "--home", root], None);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success()
            || fs::read_to_string(&config).unwrap() != text
            || (cfg!(windows) && stderr.contains(r"\\?\"))
            || !stderr.contains("\"disabled\": true")
        {
            failures.push(format!("{name}: {:?} {stderr}", output.status.code()));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
    assert!(sandbox.root.join(".pi/agent/extensions/amesh.ts").exists());
}

#[test]
fn setup_pi_writes_through_a_symlinked_mcp_config() {
    /* POSIX mode preservation */
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new();
    let root = sandbox.root.to_str().unwrap();
    let real = sandbox.root.join("dotfiles/mcp.json");
    fs::create_dir_all(real.parent().unwrap()).unwrap();
    fs::write(&real, "{\"imports\": [\"claude-code\"]}").unwrap();
    /* POSIX mode preservation */
    #[cfg(unix)]
    fs::set_permissions(&real, fs::Permissions::from_mode(0o644)).unwrap();
    let link = sandbox.root.join(".pi/agent/mcp.json");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink_file(&real, &link).unwrap();

    assert!(sandbox
        .run(&["setup", "pi", "--home", root], None)
        .status
        .success());
    assert!(fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    let written: Value = serde_json::from_slice(&fs::read(&real).unwrap()).unwrap();
    assert_eq!(written["mcpServers"]["amesh"], json!({"disabled": true}));
    /* POSIX mode preservation */
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&real).unwrap().permissions().mode() & 0o777,
        0o644
    );
}

#[test]
fn setup_pi_creates_the_target_of_a_dangling_mcp_link() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.to_str().unwrap();
    /* a dotfiles checkout whose mcp.json does not exist yet; a shared config makes setup
    write one */
    fs::create_dir_all(sandbox.root.join("dotfiles")).unwrap();
    let link = sandbox.root.join(".pi/agent/mcp.json");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    let target = Path::new("..").join("..").join("dotfiles").join("mcp.json");
    symlink_file(target, &link).unwrap();
    let shared = sandbox.root.join(".config/mcp/mcp.json");
    fs::create_dir_all(shared.parent().unwrap()).unwrap();
    fs::write(&shared, "{}").unwrap();

    let setup = sandbox.run(&["setup", "pi", "--home", root], None);
    assert!(setup.status.success(), "{setup:?}");
    assert!(fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    let written: Value =
        serde_json::from_slice(&fs::read(sandbox.root.join("dotfiles/mcp.json")).unwrap()).unwrap();
    assert_eq!(written["mcpServers"]["amesh"], json!({"disabled": true}));
}

#[test]
fn setup_claude_follows_a_dangling_two_link_chain() {
    let sandbox = Sandbox::new();
    let first = sandbox.root.join(".claude/settings.json");
    let second = sandbox.root.join("links/next.json");
    let target = sandbox.root.join("target/settings.json");
    fs::create_dir_all(first.parent().unwrap()).unwrap();
    fs::create_dir_all(second.parent().unwrap()).unwrap();
    symlink_file(Path::new("..").join("links").join("next.json"), &first).unwrap();
    symlink_file(
        Path::new("..").join("target").join("settings.json"),
        &second,
    )
    .unwrap();
    let setup = sandbox.run(
        &[
            "setup",
            "claude-code",
            "--home",
            sandbox.root.to_str().unwrap(),
        ],
        None,
    );
    assert!(setup.status.success(), "{setup:?}");
    assert!(fs::symlink_metadata(&first)
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(fs::symlink_metadata(&second)
        .unwrap()
        .file_type()
        .is_symlink());
    let written: Value = serde_json::from_slice(&fs::read(target).unwrap()).unwrap();
    assert!(written["hooks"].is_object());
}

#[test]
fn setup_pi_disables_amesh_for_a_shared_mcp_config() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.to_str().unwrap();
    let shared = sandbox.root.join(".config/mcp/mcp.json");
    fs::create_dir_all(shared.parent().unwrap()).unwrap();
    let text = "{\"mcpServers\": {\"amesh\": {\"command\": \"amesh\", \"args\": [\"mcp\"]}}}";
    fs::write(&shared, text).unwrap();

    assert!(sandbox
        .run(&["setup", "pi", "--home", root], None)
        .status
        .success());
    let written: Value =
        serde_json::from_slice(&fs::read(sandbox.root.join(".pi/agent/mcp.json")).unwrap())
            .unwrap();
    assert_eq!(
        written,
        json!({"mcpServers": {"amesh": {"disabled": true}}})
    );
    assert_eq!(fs::read_to_string(&shared).unwrap(), text);
}

#[test]
fn setup_pi_follows_pi_coding_agent_dir() {
    let sandbox = Sandbox::new();
    let home = sandbox.root.to_str().unwrap();
    let mut failures = Vec::new();
    for (name, configured, dir) in [
        (
            "absolute",
            sandbox.root.join("alt").to_str().unwrap().to_string(),
            sandbox.root.join("alt"),
        ),
        (
            "tilde",
            "~/tilde-alt".to_string(),
            sandbox.root.join("tilde-alt"),
        ),
    ] {
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("mcp.json"), "{}").unwrap();
        let env = [("HOME", home), ("PI_CODING_AGENT_DIR", configured.as_str())];
        let setup = sandbox.run_text(&["setup", "pi"], "", &env);
        let doctor = sandbox.run_text(&["doctor"], "", &env);
        let report: Value = serde_json::from_slice(&doctor.stdout).unwrap_or(Value::Null);
        let written: Value =
            serde_json::from_slice(&fs::read(dir.join("mcp.json")).unwrap()).unwrap();
        if !setup.status.success()
            || !dir.join("extensions/amesh.ts").exists()
            || written["mcpServers"]["amesh"] != json!({"disabled": true})
            || report["runtimes"]["pi"]["hooks_installed"] != true
        {
            failures.push(name);
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
    assert!(
        !sandbox.root.join(".pi").exists(),
        "nothing lands under ~/.pi"
    );

    /* an explicit --home wins over the variable */
    let env = [("PI_CODING_AGENT_DIR", "/nonexistent-pi-agent")];
    let setup = sandbox.run_text(&["setup", "pi", "--home", home], "", &env);
    assert!(setup.status.success());
    assert!(sandbox.root.join(".pi/agent/extensions/amesh.ts").exists());
    /* --home is looked at first, so the variable is not read at all - not even to warn */
    assert!(!String::from_utf8_lossy(&setup.stderr).contains("PI_CODING_AGENT_DIR"));
}

#[test]
fn uninstall_strips_owned_amesh_and_skips_foreign() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.to_str().unwrap();
    let setup = sandbox.run(&["setup", "--home", root, "--peer-id", "alice"], None);
    assert!(
        setup.status.success(),
        "{}",
        String::from_utf8_lossy(&setup.stderr)
    );
    let mut settings: Value =
        serde_json::from_slice(&fs::read(sandbox.root.join(".claude/settings.json")).unwrap())
            .unwrap();
    settings["hooks"]["Stop"].as_array_mut().unwrap().extend([
        json!({"hooks": [{"type": "command", "command": "keep-me"}]}),
        json!({
            "hooks": [{
                "type": "command",
                "command": "'/tmp/amesh' hook stop --backend=claude-code"
            }]
        }),
        json!({"matcher": "user-placeholder", "hooks": []}),
        json!({"matcher": "odd"}),
    ]);
    fs::write(
        sandbox.root.join(".claude/settings.json"),
        serde_json::to_vec_pretty(&settings).unwrap(),
    )
    .unwrap();
    let snapshot = [
        ".pi/agent/extensions/amesh.ts",
        ".claude.json",
        ".claude/settings.json",
        ".codex/hooks.json",
        ".codex/config.toml",
    ]
    .map(|path| fs::read(sandbox.root.join(path)).unwrap());
    let dry = sandbox.json(&["uninstall", "--home", root], None);
    assert_eq!(dry["ok"], true);
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["apply"], false);
    assert!(dry["would_remove"].as_array().unwrap().len() >= 4);
    let after_dry = [
        ".pi/agent/extensions/amesh.ts",
        ".claude.json",
        ".claude/settings.json",
        ".codex/hooks.json",
        ".codex/config.toml",
    ]
    .map(|path| fs::read(sandbox.root.join(path)).unwrap());
    assert_eq!(snapshot, after_dry);
    let applied = sandbox.json(&["uninstall", "--home", root, "--apply", "true"], None);
    assert_eq!(applied["ok"], true);
    assert_eq!(applied["dry_run"], false);
    assert_eq!(applied["apply"], true);
    assert!(!sandbox.root.join(".pi/agent/extensions/amesh.ts").exists());
    let claude_mcp: Value =
        serde_json::from_slice(&fs::read(sandbox.root.join(".claude.json")).unwrap()).unwrap();
    assert!(claude_mcp["mcpServers"].get("amesh").is_none());
    assert_eq!(claude_mcp["theme"], serde_json::Value::Null);
    let settings: Value =
        serde_json::from_slice(&fs::read(sandbox.root.join(".claude/settings.json")).unwrap())
            .unwrap();
    let stop = settings["hooks"]["Stop"].as_array().unwrap();
    assert!(stop.iter().all(|group| {
        group["hooks"]
            .as_array()
            .map(|handlers| {
                handlers
                    .iter()
                    .all(|handler| !handler["command"].as_str().unwrap_or("").contains("amesh"))
            })
            .unwrap_or(true)
    }));
    assert!(stop.iter().any(|group| {
        group["hooks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|handler| handler["command"] == "keep-me")
    }));
    assert!(stop.iter().any(|group| {
        group["matcher"] == "user-placeholder"
            && group["hooks"]
                .as_array()
                .is_some_and(|handlers| handlers.is_empty())
    }));
    assert!(stop
        .iter()
        .any(|group| group["matcher"] == "odd" && group.get("hooks").is_none()));
    let toml = fs::read_to_string(sandbox.root.join(".codex/config.toml")).unwrap();
    assert!(!toml.contains("[mcp_servers.amesh]"));
    assert!(toml.contains("hooks = true"));
    assert!(
        !toml.contains("trusted_hash"),
        "amesh's trust records go with its hooks: {toml}"
    );
    let again = sandbox.json(&["uninstall", "--home", root, "--apply", "true"], None);
    assert_eq!(again["would_remove"], json!([]));
    let empty = Sandbox::new();
    let missing = empty.json(&["uninstall", "--home", empty.root.to_str().unwrap()], None);
    assert_eq!(missing["would_remove"], json!([]));
    assert!(!empty.root.join(".claude.json").exists());
    fs::create_dir_all(sandbox.root.join(".pi/agent/extensions")).unwrap();
    fs::write(
        sandbox.root.join(".pi/agent/extensions/amesh.ts"),
        "export {}",
    )
    .unwrap();
    fs::write(
        sandbox.root.join(".claude.json"),
        json!({
            "theme": "keep",
            "mcpServers": {
                "other": {"command": "keep-me"},
                "amesh": {"command": "not-amesh", "args": ["mcp"]}
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        sandbox.root.join(".codex/config.toml"),
        "# preserve\nmodel = 'keep'\n[features]\nhooks = true\n[mcp_servers.amesh]\ncommand = 'other'\nargs = [\"mcp\"]\n",
    )
    .unwrap();
    let skipped = sandbox.json(&["uninstall", "--home", root, "--apply", "true"], None);
    assert_eq!(skipped["would_remove"], json!([]));
    assert_eq!(skipped["skipped"].as_array().unwrap().len(), 3);
    assert!(sandbox.root.join(".pi/agent/extensions/amesh.ts").exists());
    let claude_mcp: Value =
        serde_json::from_slice(&fs::read(sandbox.root.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(claude_mcp["theme"], "keep");
    assert_eq!(claude_mcp["mcpServers"]["amesh"]["command"], "not-amesh");
    assert_eq!(claude_mcp["mcpServers"]["other"]["command"], "keep-me");
    let toml = fs::read_to_string(sandbox.root.join(".codex/config.toml")).unwrap();
    assert!(toml.contains("# preserve"));
    assert!(toml.contains("command = 'other'"));
    fs::write(
        sandbox.root.join(".claude.json"),
        json!({
            "mcpServers": {
                "amesh": {
                    "command": "/tmp/amesh",
                    "args": ["jobs", "show", "mcp"]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        sandbox.root.join(".codex/config.toml"),
        "[mcp_servers.amesh]\ncommand = '/tmp/amesh'\nargs = [\"jobs\", \"show\", \"mcp\"]\n",
    )
    .unwrap();
    let trailing = sandbox.json(&["uninstall", "--home", root, "--apply", "true"], None);
    assert_eq!(trailing["would_remove"], json!([]));
    assert!(trailing["skipped"].as_array().unwrap().len() >= 2);
    let claude_mcp: Value =
        serde_json::from_slice(&fs::read(sandbox.root.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(
        claude_mcp["mcpServers"]["amesh"]["args"],
        json!(["jobs", "show", "mcp"])
    );
}

#[test]
fn hook_registers_custom_peer_id() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let payload = json!({"session_id": "custom", "cwd": sandbox.root});
    let out = sandbox.run_text(
        &["hook", "session", "--backend", "pi", "--peer-id", "alice"],
        &payload.to_string(),
        &[],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["peer_id"], "alice");
    let env_id = sandbox.run_text(
        &["hook", "session", "--backend", "pi"],
        &payload.to_string(),
        &[("AMESH_PEER_ID", "bob")],
    );
    assert!(env_id.status.success());
    let env_body: Value = serde_json::from_slice(&env_id.stdout).unwrap();
    assert_eq!(env_body["peer_id"], "bob");
}

#[test]
fn hook_exits_quietly_when_spawn_is_forbidden() {
    let sandbox = Sandbox::new();
    let payload = json!({"session_id": "offline", "cwd": sandbox.root}).to_string();
    let out = sandbox.run_text(
        &["hook", "session", "--backend", "claude-code"],
        &payload,
        &[("AMESH_BIND", "10.0.0.1:1")],
    );
    assert!(
        out.status.success(),
        "hook must not fail the runtime: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
    let log = fs::read_to_string(sandbox.root.join("serve.log")).unwrap();
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(
        log.contains("cannot start a local hub at 10.0.0.1:1"),
        "{log}"
    );
    assert!(listen_pids(&sandbox.bind).is_empty());
}

#[test]
fn hook_rejects_bad_events_without_starting_a_daemon() {
    let sandbox = Sandbox::new();
    let payload = json!({"session_id": "offline", "cwd": sandbox.root}).to_string();
    let unknown = sandbox.run_text(&["hook", "nope", "--backend", "claude-code"], &payload, &[]);
    assert!(!unknown.status.success(), "unknown events must still fail");
    let backend = sandbox.run_text(&["hook", "stop", "--backend", "nope"], &payload, &[]);
    assert!(!backend.status.success(), "bad backends must still fail");
    let malformed = sandbox.run_text(&["hook", "stop", "--backend", "claude-code"], "{", &[]);
    assert!(!malformed.status.success(), "bad payloads must still fail");
    assert!(listen_pids(&sandbox.bind).is_empty());
}

#[test]
fn hook_session_starts_the_daemon_when_down() {
    let sandbox = Sandbox::new();
    let payload = json!({"session_id": "boot", "cwd": sandbox.root}).to_string();
    let out = sandbox.run_text(
        &["hook", "session", "--backend", "pi", "--peer-id", "boot"],
        &payload,
        &[],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["peer_id"], "boot");
    assert_eq!(health_name(&sandbox.bind).as_deref(), Some("amesh"));
    let log = fs::read_to_string(sandbox.root.join("serve.log")).unwrap();
    assert!(log.contains("amesh http"), "{log}");
    assert_eq!(listen_pids(&sandbox.bind).len(), 1);
    let again = sandbox.run_text(
        &["hook", "session", "--backend", "pi", "--peer-id", "boot"],
        &payload,
        &[],
    );
    assert!(again.status.success());
    assert_eq!(listen_pids(&sandbox.bind).len(), 1);
}

#[test]
fn hook_derives_peer_id_from_directory() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let folder = sandbox.root.file_name().unwrap().to_string_lossy();
    let payload = json!({"session_id": "derived", "cwd": sandbox.root});
    let out = sandbox.run_text(
        &["hook", "session", "--backend", "pi"],
        &payload.to_string(),
        &[],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["peer_id"], format!("{folder}-pi"));
    let peers = sandbox.json(&["peer", "list"], None);
    let peer = peers
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["peer_id"] == body["peer_id"])
        .unwrap();
    let circle = peer["circle"].as_str().unwrap();
    assert!(circle.starts_with("project-"), "{circle}");
    assert_eq!(circle.len(), "project-".len() + 12);
}

#[test]
fn hook_amesh_circle_overrides_project_hash() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let payload = json!({"session_id": "circ", "cwd": sandbox.root});
    let out = sandbox.run_text(
        &["hook", "session", "--backend", "pi", "--peer-id", "circ"],
        &payload.to_string(),
        &[("AMESH_CIRCLE", "feat-a")],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let peers = sandbox.json(&["peer", "list"], None);
    let peer = peers
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["peer_id"] == "circ")
        .unwrap();
    assert_eq!(peer["circle"], "feat-a");
}

#[test]
fn hook_all_backends_share_cwd_circle_and_worktrees_share_git_common_dir() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let git = |dir: &std::path::Path, args: &[&str]| {
        let status = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "amesh")
            .env("GIT_AUTHOR_EMAIL", "amesh@test")
            .env("GIT_COMMITTER_NAME", "amesh")
            .env("GIT_COMMITTER_EMAIL", "amesh@test")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&sandbox.root, &["init", "-q"]);
    git(&sandbox.root, &["config", "user.email", "amesh@test"]);
    git(&sandbox.root, &["config", "user.name", "amesh"]);
    fs::write(sandbox.root.join("f"), "x").unwrap();
    git(&sandbox.root, &["add", "f"]);
    git(&sandbox.root, &["commit", "-q", "-m", "i"]);
    git(&sandbox.root, &["worktree", "add", "-q", "wt", "HEAD"]);
    let payload = |cwd: &std::path::Path, session: &str| {
        json!({"session_id": session, "cwd": cwd}).to_string()
    };
    for (backend, id) in [("pi", "p"), ("claude-code", "c"), ("codex", "x")] {
        let out = sandbox.run_text(
            &["hook", "session", "--backend", backend, "--peer-id", id],
            &payload(&sandbox.root, backend),
            &[],
        );
        assert!(
            out.status.success(),
            "{backend}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let wt = sandbox.run_text(
        &["hook", "session", "--backend", "pi", "--peer-id", "wt"],
        &payload(&sandbox.root.join("wt"), "wt"),
        &[],
    );
    assert!(
        wt.status.success(),
        "{}",
        String::from_utf8_lossy(&wt.stderr)
    );
    let peers = sandbox.json(&["peer", "list"], None);
    let circle_of = |id: &str| {
        peers
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["peer_id"] == id)
            .unwrap()["circle"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let circle = circle_of("p");
    assert!(circle.starts_with("project-"), "{circle}");
    assert_eq!(circle_of("c"), circle);
    assert_eq!(circle_of("x"), circle);
    assert_eq!(circle_of("wt"), circle);
}

#[test]
fn hook_git_init_keeps_the_directory_circle() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let register = |id: &str| {
        let out = sandbox.run_text(
            &["hook", "session", "--backend", "pi", "--peer-id", id],
            &json!({"session_id": id, "cwd": &sandbox.root}).to_string(),
            &[],
        );
        assert!(
            out.status.success(),
            "{id}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    register("before");
    let status = Command::new("git")
        .current_dir(&sandbox.root)
        .args(["init", "-q"])
        .status()
        .unwrap();
    assert!(status.success());
    register("after");
    let peers = sandbox.json(&["peer", "list"], None);
    let circle_of = |id: &str| {
        peers
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["peer_id"] == id)
            .unwrap()["circle"]
            .clone()
    };
    assert_eq!(circle_of("after"), circle_of("before"));
    /* peers, jobs and knowledge are stored under this value: it must not move */
    use sha2::Digest;
    let root = fs::canonicalize(&sandbox.root).unwrap();
    let hex = format!(
        "{:x}",
        sha2::Sha256::digest(root.to_str().unwrap().as_bytes())
    );
    assert_eq!(circle_of("after"), format!("project-{}", &hex[..12]));
}

/* GIT_DIR names the repository as the user wrote it: with a space in front it is another
directory than the same name without one */
#[test]
fn hook_circle_keeps_whitespace_at_the_ends_of_the_git_directory() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let circle_of = |id: &str, git_dir: &str| {
        let status = Command::new("git")
            .current_dir(&sandbox.root)
            .args(["init", "-q", "--bare", git_dir])
            .status()
            .unwrap();
        assert!(status.success(), "git init {git_dir:?}");
        let out = sandbox.run_text(
            &["hook", "session", "--backend", "pi", "--peer-id", id],
            &json!({"session_id": id, "cwd": &sandbox.root}).to_string(),
            &[("GIT_DIR", git_dir)],
        );
        assert!(
            out.status.success(),
            "{id}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        sandbox
            .json(&["peer", "list"], None)
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["peer_id"] == id)
            .unwrap()["circle"]
            .clone()
    };
    let plain = circle_of("plain", "x.git");
    assert_ne!(plain, circle_of("leading", " x.git"));
    /* Win32 keeps no name that ends in a space or holds a control character */
    #[cfg(unix)]
    for (id, name) in [("trailing", "x.git "), ("carriage-return", "x.git\r")] {
        assert_ne!(plain, circle_of(id, name), "{name:?}");
    }
}

#[test]
fn setup_rejects_invalid_settings_without_overwriting() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(sandbox.root.join(".claude")).unwrap();
    let path = sandbox.root.join(".claude/settings.json");
    fs::write(&path, "{broken").unwrap();
    let output = sandbox.run(
        &[
            "setup",
            "claude-code",
            "--home",
            sandbox.root.to_str().unwrap(),
        ],
        None,
    );
    assert!(!output.status.success());
    assert_eq!(fs::read_to_string(path).unwrap(), "{broken");
    assert!(String::from_utf8_lossy(&output.stderr).contains("settings.json"));
}

#[test]
fn cli_ack_preserves_an_explicit_empty_message() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.json(
        &[
            "peer",
            "register",
            "--name",
            "worker",
            "--backend",
            "pi",
            "--peer-id",
            "worker",
        ],
        None,
    );
    for failed in ["false", "true"] {
        let ask = sandbox.json(
            &["peer", "ask", "worker", "empty ACK", "--watch", "false"],
            None,
        );
        let cid = ask["correlation_id"].as_str().unwrap();
        for flag in ["--from-peer=", "--failed="] {
            assert!(!sandbox
                .run(&["peer", "ack", cid, flag], None)
                .status
                .success());
            let open = sandbox.json(&["peer", "wait", cid, "--timeout-seconds", "0"], None);
            assert_eq!(open["open"], true);
            assert_eq!(open["reply"], Value::Null);
        }
        assert_eq!(
            sandbox.json(
                &["peer", "ack", cid, "--message=", "--failed", failed],
                None
            )["ok"],
            true
        );
        let closed = sandbox.json(&["peer", "wait", cid, "--timeout-seconds", "1"], None);
        assert_eq!(closed["open"], false);
        assert_eq!(closed["reply"], "");
        assert_eq!(closed["failed"], failed == "true");
    }
}

#[test]
fn cli_ack_preserves_inline_option_like_messages() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.json(
        &[
            "peer",
            "register",
            "--name",
            "worker",
            "--backend",
            "pi",
            "--peer-id",
            "worker",
        ],
        None,
    );
    for message in ["--help", "-h", "--- summary\n中文正文"] {
        let ask = sandbox.json(
            &["peer", "ask", "worker", "literal ACK", "--watch", "false"],
            None,
        );
        let cid = ask["correlation_id"].as_str().unwrap();
        let inline = format!("--message={message}");
        assert_eq!(
            sandbox.json(&["peer", "ack", cid, &inline], None)["ok"],
            true
        );
        let closed = sandbox.json(&["peer", "wait", cid, "--timeout-seconds", "1"], None);
        assert_eq!(closed["open"], false, "{message:?}");
        assert_eq!(closed["reply"], message, "{message:?}");
        assert_eq!(closed["failed"], false, "{message:?}");
    }
}

#[test]
fn cli_routes_peer_jobs_and_schedule_to_the_daemon() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    assert_eq!(sandbox.json(&["status"], None)["daemon"]["ok"], true);
    let registered = sandbox.json(
        &[
            "peer",
            "register",
            "--name",
            "worker",
            "--backend",
            "pi",
            "--peer-id",
            "worker-id",
        ],
        None,
    );
    assert_eq!(registered["peer_id"], "worker-id");
    let ask = sandbox.json(
        &["peer", "ask", "worker", "ping", "--from-peer", "cli"],
        None,
    );
    let cid = ask["correlation_id"].as_str().unwrap();
    assert_eq!(
        sandbox.json(&["peer", "asks", "--peer-id", "worker-id"], None)["asks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        sandbox.json(&["peer", "ack", cid, "--message", "pong"], None)["ok"],
        true
    );
    let literal = sandbox.json(&["peer", "ask", "worker", "--", "--help"], None);
    assert!(literal["correlation_id"].as_str().is_some());
    assert_eq!(
        sandbox.json(&["peer", "notify", "worker", "hello"], None)["ok"],
        true
    );
    let job = sandbox.json(
        &[
            "jobs",
            "create",
            "CLI job",
            "--backend",
            "codex",
            "--assigned-peer",
            "worker-id",
        ],
        None,
    );
    let jid = job["job_id"].as_str().unwrap();
    assert_eq!(
        sandbox.json(&["jobs", "update", jid, "--coordinator", "worker"], None)["from_peer"],
        "worker-id",
        "a coordinator-only update needs no --state and stores the peer id"
    );
    let moved = sandbox.run(&["jobs", "update", jid, "--assigned-peer", "worker"], None);
    assert!(
        String::from_utf8_lossy(&moved.stderr).contains("Use state=queued to change"),
        "{moved:?}"
    );
    assert_eq!(
        sandbox.json(
            &[
                "jobs",
                "update",
                jid,
                "--state",
                "done",
                "--result-summary",
                "ok"
            ],
            None
        )["state"],
        "done"
    );
    assert_eq!(
        sandbox.json(&["jobs", "show", jid], None)["result_summary"],
        "ok"
    );
    assert_eq!(
        sandbox.json(&["jobs", "cancel", jid], None)["state"],
        "cancelled"
    );
    assert_eq!(
        sandbox
            .json(&["jobs", "list"], None)
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(sandbox.json(&["jobs", "delete", jid], None)["ok"], true);
    assert_eq!(
        sandbox
            .json(&["jobs", "list"], None)
            .as_array()
            .unwrap()
            .len(),
        0
    );
    let schedule = sandbox.json(
        &[
            "schedule",
            "create",
            "worker",
            "wake",
            "--in-seconds",
            "3600",
            "--every-seconds",
            "60",
            "--kind",
            "ask",
        ],
        None,
    );
    assert_eq!(schedule["every_seconds"], 60);
    let sid = schedule["schedule_id"].as_str().unwrap();
    assert_eq!(
        sandbox
            .json(&["schedule", "list"], None)
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(sandbox.json(&["schedule", "delete", sid], None)["ok"], true);
    assert_eq!(
        sandbox.json(&["doctor", "--home", sandbox.root.to_str().unwrap()], None)["daemon"]["ok"],
        true
    );
}

/* the daemon's own loop moves the jobs, and the CLI hands the hub the types it expects:
an id list for --depends-on and a boolean for --failed */
#[test]
fn cli_jobs_dispatch_in_dependency_order() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    for id in ["boss", "worker"] {
        sandbox.json(
            &[
                "peer",
                "register",
                "--name",
                id,
                "--backend",
                "pi",
                "--peer-id",
                id,
            ],
            None,
        );
    }
    let a = sandbox.json(
        &[
            "jobs",
            "create",
            "audit",
            "--prompt",
            "look",
            "--assigned-peer",
            "worker",
            "--from-peer",
            "boss",
        ],
        None,
    );
    let a_id = a["job_id"].as_str().unwrap().to_string();
    assert_eq!(a["dispatch"], true);
    assert_eq!(a["from_peer"], "boss");
    let b = sandbox.json(
        &[
            "jobs",
            "create",
            "fix",
            "--assigned-peer",
            "worker",
            "--from-peer",
            "boss",
            "--depends-on",
            &format!("{a_id}, {a_id}"),
        ],
        None,
    );
    let b_id = b["job_id"].as_str().unwrap().to_string();
    assert_eq!(b["depends_on"], json!([a_id]));

    let wait_state = |id: &str, want: &str| -> Value {
        let deadline = Instant::now() + STUCK;
        loop {
            let job = sandbox.json(&["jobs", "show", id], None);
            if job["state"] == want {
                return job;
            }
            assert!(
                Instant::now() < deadline,
                "{id} never reached {want}: {job}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let first = wait_state(&a_id, "running")["ask_id"]
        .as_str()
        .unwrap()
        .to_string();
    let invalid = sandbox.run(
        &[
            "peer",
            "ack",
            &first,
            "--failed",
            "tru",
            "--from-peer",
            "worker",
        ],
        None,
    );
    let pending = sandbox.json(&["peer", "asks", "--peer-id", "worker"], None);
    assert!(
        pending["asks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|ask| ask["correlation_id"] == first),
        "{pending}"
    );
    assert_eq!(
        sandbox.json(&["jobs", "show", &a_id], None)["state"],
        "running"
    );
    assert!(!invalid.status.success(), "{invalid:?}");
    assert_eq!(
        sandbox.json(&["jobs", "show", &b_id], None)["state"],
        "queued"
    );

    let refused = sandbox.run(
        &[
            "peer",
            "ack",
            &first,
            "--message",
            "mine",
            "--from-peer",
            "boss",
        ],
        None,
    );
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(!refused.status.success(), "{said}");
    assert!(said.contains("only the recipient can ack"), "{said}");

    let acked = sandbox.json(
        &[
            "peer",
            "ack",
            &first,
            "--message",
            "no fixture",
            "--failed",
            "true",
            "--from-peer",
            "worker",
        ],
        None,
    );
    assert_eq!(acked["ok"], true);
    assert_eq!(wait_state(&a_id, "failed")["result_summary"], "no fixture");
    assert_eq!(
        sandbox.json(&["jobs", "show", &b_id], None)["state"],
        "queued"
    );

    sandbox.json(&["jobs", "update", &a_id, "--state", "queued"], None);
    let second = wait_state(&a_id, "running")["ask_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(first, second);
    sandbox.json(
        &[
            "peer",
            "ack",
            &second,
            "--message",
            "fixed",
            "--from-peer",
            "worker",
        ],
        None,
    );
    wait_state(&a_id, "done");
    assert!(wait_state(&b_id, "running")["ask_id"].is_string());
}

#[test]
fn cli_routes_ask_many_and_wait() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    for id in ["alpha", "beta"] {
        sandbox.json(&["peer", "register", "--name", id, "--peer-id", id], None);
    }
    let empty = sandbox.run(&["peer", "ask-many", "alpha,", "ping"], None);
    assert!(!empty.status.success());
    assert!(String::from_utf8_lossy(&empty.stderr).contains("empty peer"));
    let many = sandbox.json(
        &[
            "peer",
            "ask-many",
            "alpha,beta",
            "ping both",
            "--from-peer",
            "cli",
        ],
        None,
    );
    assert_eq!(many["ok"], true);
    assert!(many["parent_id"].as_str().unwrap().starts_with("batch-"));
    let cids = many["asks"].as_array().unwrap();
    assert_eq!(cids.len(), 2);
    let cid = cids[0].as_str().unwrap();
    let still_open = sandbox.json(&["peer", "wait", cid, "--timeout-seconds", "0"], None);
    assert_eq!(still_open["correlation_id"], cid);
    assert_eq!(still_open["open"], true);
    assert_eq!(still_open["text"], "ping both");
    assert_eq!(
        sandbox.json(&["peer", "ack", cid, "--message", "pong"], None)["ok"],
        true
    );
    let closed = sandbox.json(&["peer", "wait", cid], None);
    assert_eq!(closed["open"], false);
    assert_eq!(closed["reply"], "pong");
    assert!(!sandbox
        .run(&["peer", "wait", "ask-missing"], None)
        .status
        .success());
    assert!(!sandbox
        .run(&["peer", "wait", cid, "--timeout-seconds", "-1"], None)
        .status
        .success());
}

#[test]
fn cli_peer_wait_chains_hub_slices_until_the_ack() {
    use axum::{extract::State, routing::post, Json, Router};
    let sandbox = Sandbox::new();
    let slices = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        /* the first two slices find the ask open, the third carries the ack */
        let app = Router::new()
            .route(
                "/asks/{id}/wait",
                post(
                    |State(slices): State<Arc<std::sync::Mutex<Vec<u64>>>>,
                     Json(body): Json<Value>| async move {
                        let mut slices = slices.lock().unwrap();
                        slices.push(body["timeout_seconds"].as_u64().unwrap());
                        let open = slices.len() < 3;
                        Json(json!({
                            "correlation_id": "ask-1",
                            "open": open,
                            "reply": (!open).then_some("pong")
                        }))
                    },
                ),
            )
            .with_state(slices.clone());
        let listener = tokio::net::TcpListener::bind(&sandbox.bind).await.unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
    });
    let single = sandbox.json(&["peer", "wait", "ask-1", "--timeout-seconds", "0"], None);
    assert_eq!(
        single["open"], true,
        "a budget within the hub cap is one wait: {single}"
    );
    let chained = sandbox.json(&["peer", "wait", "ask-1", "--timeout-seconds", "120"], None);
    assert_eq!(
        chained["open"], false,
        "the chain ends on the ack: {chained}"
    );
    assert_eq!(chained["reply"], "pong");
    let short = sandbox.json(&["peer", "wait", "ask-1", "--timeout-seconds", "1"], None);
    assert_eq!(short["open"], false);
    assert_eq!(
        *slices.lock().unwrap(),
        vec![0, 50, 50, 1],
        "each slice asks the hub for at most its cap, rounded up to whole seconds"
    );
}

#[test]
fn cli_peer_wait_rides_out_an_unreachable_hub() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    let sandbox = Sandbox::new();
    let served = Arc::new(AtomicUsize::new(0));
    let dropped_bytes = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Vec::new()));
    let started = Instant::now();
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind(&sandbox.bind).await.unwrap();
        let dropped_bytes = dropped_bytes.clone();
        let served = served.clone();
        let trace = trace.clone();
        tokio::spawn(async move {
            let note = |event| trace.lock().unwrap().push(format!("{:?} {event}", started.elapsed()));
            /* the first request is read and dropped unanswered, as a restarting hub leaves it;
            the connector's probe carries nothing and is skipped, so what is dropped here is a
            request and the count below says so */
            let (first, peer) = next_request_async(&listener).await.unwrap();
            let mut request = [0u8; 4096];
            let bytes = first.try_read(&mut request).unwrap_or(0);
            dropped_bytes.store(bytes, Ordering::SeqCst);
            note(format!("{peer} first request {bytes} bytes: {:?}; dropping unanswered",
                String::from_utf8_lossy(&request[..bytes]).lines().next()));
            drop(first);
            loop {
                let (stream, peer) = listener.accept().await.unwrap();
                note(format!("{peer} accepted"));
                let (trace, served) = (trace.clone(), served.clone());
                tokio::spawn(async move {
                    let note = |event| trace.lock().unwrap().push(format!("{:?} {peer} {event}", started.elapsed()));
                    let mut reader = tokio::io::BufReader::new(stream);
                    let mut head = String::new();
                    let read = async {
                        while !head.ends_with("\r\n\r\n") {
                            if reader.read_line(&mut head).await? == 0 { return Ok(None); }
                        }
                        let length = head.lines().filter_map(|line| line.split_once(':'))
                            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, value)| value.trim().parse::<usize>().ok()).unwrap_or(0);
                        reader.read_exact(&mut vec![0; length]).await?;
                        Ok::<_, std::io::Error>(Some(head.len() + length))
                    }.await;
                    note(format!("request read={read:?}, header_bytes={}, line={:?}", head.len(), head.lines().next()));
                    if !matches!(read, Ok(Some(_))) || !head.starts_with("POST /asks/ask-1/wait ") { return; }
                    let count = served.fetch_add(1, Ordering::SeqCst) + 1;
                    note(format!("handler attempt {count}"));
                    let body = json!({"correlation_id": "ask-1", "open": false, "reply": "pong"}).to_string();
                    let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let write = reader.get_mut().write_all(response.as_bytes()).await.map(|_| response.len());
                    note(format!("response write={write:?}"));
                    let shutdown = reader.get_mut().shutdown().await;
                    note(format!("server write shutdown={shutdown:?}"));
                    note(format!("peer read after write shutdown={:?}", reader.read(&mut [0u8; 1]).await));
                });
            }
        });
    });
    let output = sandbox.run(&["peer", "wait", "ask-1", "--timeout-seconds", "120"], None);
    let evidence = || {
        format!(
            "stderr: {}\n{}",
            String::from_utf8_lossy(&output.stderr),
            trace.lock().unwrap().join("\n")
        )
    };
    assert!(output.status.success(), "{}", evidence());
    let result: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("invalid wait reply: {error}; {}", evidence()));
    assert_eq!(
        result["open"],
        false,
        "the wait resumes once the hub answers again: {result}\n{}",
        evidence()
    );
    assert_eq!(result["reply"], "pong", "{}", evidence());
    assert!(
        dropped_bytes.load(Ordering::SeqCst) > 0,
        "the connection the fixture drops is a request, not the connector probe\n{}",
        evidence()
    );
    assert_eq!(
        served.load(Ordering::SeqCst),
        1,
        "the dropped request is sent again once\n{}",
        evidence()
    );
}

#[test]
fn cli_peer_wait_gives_up_at_the_deadline_and_on_hub_errors() {
    use axum::{extract::State, http::StatusCode, routing::post, Json, Router};
    let sandbox = Sandbox::new();
    let dropped = Arc::new(AtomicUsize::new(0));
    let served = Arc::new(AtomicUsize::new(0));
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let app = Router::new()
            .route(
                "/asks/{id}/wait",
                post(
                    |State(served): State<Arc<AtomicUsize>>, _: WholeRequest| async move {
                        served.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"error": "unknown ask"})),
                        )
                    },
                ),
            )
            .with_state(served.clone());
        let listener = tokio::net::TcpListener::bind(&sandbox.bind).await.unwrap();
        let dropped = dropped.clone();
        tokio::spawn(async move {
            /* the first request is read and dropped at once, the second is held past the budget */
            let (first, _) = next_request_async(&listener).await.unwrap();
            dropped.fetch_add(1, Ordering::SeqCst);
            first.readable().await.unwrap();
            let _ = first.try_read(&mut [0; 4096]);
            drop(first);
            let (second, _) = next_request_async(&listener).await.unwrap();
            dropped.fetch_add(1, Ordering::SeqCst);
            second.readable().await.unwrap();
            let _ = second.try_read(&mut [0; 4096]);
            tokio::time::sleep(Duration::from_secs(3)).await;
            drop(second);
            axum::serve(listener, app).await.unwrap();
        });
    });
    let unreachable = |output: &Output| {
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("amesh hub response incomplete"),
            "the original error is reported: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let backoff = sandbox.run(&["peer", "wait", "ask-1", "--timeout-seconds", "2"], None);
    unreachable(&backoff);
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        1,
        "no request once the backoff reaches the deadline"
    );
    let held = sandbox.run(&["peer", "wait", "ask-1", "--timeout-seconds", "2"], None);
    unreachable(&held);
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        2,
        "no retry after a request that outlived the deadline"
    );
    assert_eq!(served.load(Ordering::SeqCst), 0);
    let rejected = sandbox.run(&["peer", "wait", "ask-1", "--timeout-seconds", "10"], None);
    assert!(
        !rejected.status.success(),
        "a hub error is returned: {rejected:?}"
    );
    assert_eq!(
        served.load(Ordering::SeqCst),
        1,
        "a hub error is not retried"
    );
}

#[test]
fn cli_peer_wait_rejects_an_oversized_budget() {
    let sandbox = Sandbox::new();
    let huge = sandbox.run(
        &[
            "peer",
            "wait",
            "ask-1",
            "--timeout-seconds",
            "18446744073709551615",
        ],
        None,
    );
    assert!(!huge.status.success());
    assert!(
        String::from_utf8_lossy(&huge.stderr).contains("--timeout-seconds is too large"),
        "an overflowing budget is an error, not a panic: {}",
        String::from_utf8_lossy(&huge.stderr)
    );
}

#[test]
fn cli_routes_peer_events_and_attach() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    assert!(!sandbox.run(&["peer", "events"], None).status.success());
    let event = sandbox.json(
        &[
            "peer",
            "events",
            "hello",
            "world",
            "--peer-id",
            "worker",
            "--role",
            "user",
        ],
        None,
    );
    assert_eq!(event["ok"], true);
    assert!(event["id"].as_str().unwrap().starts_with("evt-"));
    let file = sandbox.root.join("note.txt");
    fs::write(&file, "hello").unwrap();
    let attached = sandbox.json(&["peer", "attach", file.to_str().unwrap()], None);
    assert_eq!(attached["filename"], "note.txt");
    let stored = attached["path"].as_str().unwrap();
    assert_eq!(fs::read_to_string(stored).unwrap(), "hello");
    let _ = fs::remove_file(stored);
    assert!(!sandbox
        .run(&["peer", "attach", sandbox.root.to_str().unwrap()], None)
        .status
        .success());
    assert!(!sandbox
        .run(&["peer", "attach", "missing.txt"], None)
        .status
        .success());
}

#[test]
fn hooks_register_stable_sessions_and_remind_only_the_recipient() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let payload =
        json!({"session_id": "session-a", "cwd": sandbox.root, "hook_event_name": "SessionStart"});
    let start = sandbox.json(
        &["hook", "session", "--backend", "claude-code"],
        Some(payload.clone()),
    );
    assert!(start["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .contains("amesh"));
    let quiet = sandbox.run(
        &["hook", "prompt", "--backend", "claude-code"],
        Some(payload.clone()),
    );
    assert!(quiet.status.success());
    assert!(quiet.stdout.is_empty());
    sandbox.json(
        &["hook", "session", "--backend", "claude-code"],
        Some(payload.clone()),
    );
    let peers = sandbox.json(&["peer", "list"], None);
    assert_eq!(peers.as_array().unwrap().len(), 1);
    let peer_id = peers[0]["peer_id"].as_str().unwrap().to_string();
    let other =
        json!({"session_id": "session-b", "cwd": sandbox.root, "hook_event_name": "SessionStart"});
    sandbox.json(
        &["hook", "session", "--backend", "claude-code"],
        Some(other.clone()),
    );
    let listed = sandbox.json(&["peer", "list"], None);
    let peers = listed.as_array().unwrap();
    assert_eq!(peers.len(), 2);
    let folder = sandbox.root.file_name().unwrap().to_string_lossy();
    let ids: Vec<_> = peers
        .iter()
        .map(|peer| peer["peer_id"].as_str().unwrap().to_string())
        .collect();
    assert!(ids.contains(&format!("{folder}-claude-code")));
    assert!(ids.contains(&format!("{folder}-claude-code-2")));
    let ask = sandbox.json(&["peer", "ask", &peer_id, "handle-this"], None);
    let stop = sandbox.json(
        &["hook", "stop", "--backend", "claude-code"],
        Some(payload.clone()),
    );
    assert_eq!(stop["decision"], "block");
    assert!(stop["reason"]
        .as_str()
        .unwrap()
        .contains(ask["correlation_id"].as_str().unwrap()));
    let other_stop = sandbox.run(&["hook", "stop", "--backend", "claude-code"], Some(other));
    assert!(other_stop.status.success());
    assert!(other_stop.stdout.is_empty());
    let mut repeated = payload;
    repeated["stop_hook_active"] = json!(true);
    assert!(sandbox
        .run(
            &["hook", "stop", "--backend", "claude-code"],
            Some(repeated)
        )
        .stdout
        .is_empty());
}

#[test]
fn hooks_emit_ask_completion_instructions() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let clauses = [
        "Before final, review the pending asks already in your context",
        "reviewing them takes no tool call",
        "Check permission under current user instructions separately.",
        "original correlation_id and actual result",
        "Confirm ok:true for that ID before claiming closure.",
        "On failure or uncertainty, report the unconfirmed ack when permitted",
        "An empty receipt ack also closes the ask",
        "A no-reply instruction on a notify, ack, or broadcast applies to that message",
        "Keep asks open when user instructions prohibit a reply or defer the work.",
        "When permitted, use amesh_notify_peer to give the asker the reason and correlation_id once per deferred ask.",
        "Stop is a reminder within existing authorization.",
    ];
    let mut missing = Vec::new();
    for backend in ["claude-code", "codex", "pi"] {
        let output = sandbox.json(
            &["hook", "session", "--backend", backend],
            Some(json!({"session_id": format!("primer-{backend}"), "cwd": sandbox.root})),
        );
        let context = if backend == "pi" {
            &output["context"]
        } else {
            &output["hookSpecificOutput"]["additionalContext"]
        }
        .as_str()
        .expect("hook must emit primer context");
        let before = missing.len();
        for clause in clauses {
            if !context.contains(clause) {
                missing.push(format!("{backend}: {clause}"));
            }
        }
        eprintln!("{backend}: {} missing clauses", missing.len() - before);
    }
    assert!(
        missing.is_empty(),
        "missing primer instructions:\n{}",
        missing.join("\n")
    );
}

#[test]
fn codex_stop_blocks_when_ask_is_open() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let payload =
        json!({"session_id": "codex-a", "cwd": sandbox.root, "hook_event_name": "SessionStart"});
    sandbox.json(
        &["hook", "session", "--backend", "codex"],
        Some(payload.clone()),
    );
    let empty = sandbox.run(
        &["hook", "stop", "--backend", "codex"],
        Some(payload.clone()),
    );
    assert!(empty.status.success());
    assert!(empty.stdout.is_empty());
    let peer_id = sandbox.json(&["peer", "list"], None)[0]["peer_id"]
        .as_str()
        .unwrap()
        .to_string();
    let ask = sandbox.json(&["peer", "ask", &peer_id, "codex-ping"], None);
    let stop = sandbox.json(
        &["hook", "stop", "--backend", "codex"],
        Some(payload.clone()),
    );
    assert_eq!(stop["decision"], "block");
    assert!(stop["reason"]
        .as_str()
        .unwrap()
        .contains(ask["correlation_id"].as_str().unwrap()));
    let reason = stop["reason"].as_str().unwrap();
    assert!(
        reason.contains("When permitted, use amesh_notify_peer to give the asker the reason and correlation_id once per deferred ask."),
        "{reason}"
    );
    let mut repeated = payload;
    repeated["stop_hook_active"] = json!(true);
    assert!(sandbox
        .run(&["hook", "stop", "--backend", "codex"], Some(repeated))
        .stdout
        .is_empty());
    let bad = sandbox.run(
        &["hook", "stop", "--backend", "unsupported-runtime"],
        Some(json!({"session_id": "codex-a", "cwd": sandbox.root})),
    );
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("unsupported hook backend"));
}

/* the pending read alone, never settled: what a reader whose answer or settle was lost
leaves behind */
fn pending_read(sandbox: &Sandbox, peer: &str) -> Value {
    let path = format!("/asks/pending?peer_id={peer}");
    let (_, body) = hub_http(&sandbox.bind, "GET", &path, None).unwrap();
    serde_json::from_str(&body).unwrap()
}

/* a peer with no socket, so what it is sent waits in the hub's inbox */
fn notify_unattached_worker(sandbox: &Sandbox, message: &str) {
    let register = [
        "peer",
        "register",
        "--peer-id",
        "worker",
        "--backend",
        "codex",
    ];
    sandbox.json(&register, None);
    sandbox.json(&["peer", "notify", "worker", message], None);
}

#[test]
fn an_unsettled_pending_read_hands_the_same_records_out_again() {
    let mut sandbox = Sandbox::new();
    sandbox.start_with(&[("AMESH_LEASE_SECS", "1")]);
    notify_unattached_worker(&sandbox, "kept");
    let first = pending_read(&sandbox, "worker");
    assert_eq!(first["inbox"][0]["message"], "kept", "{first}");
    assert!(first["lease"].is_string(), "{first}");
    std::thread::sleep(Duration::from_millis(1500));
    let again = pending_read(&sandbox, "worker");
    assert_eq!(
        again["inbox"], first["inbox"],
        "a lease nobody settled runs out and the same records come back"
    );
    assert!(again["lease"].is_string(), "{again}");
}

#[test]
fn peer_asks_settles_what_it_printed() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    notify_unattached_worker(&sandbox, "listed-once");
    let listed = sandbox.json(&["peer", "asks", "--peer-id", "worker"], None);
    assert_eq!(listed["inbox"][0]["message"], "listed-once", "{listed}");
    assert_eq!(
        inbox_count(&sandbox, "worker"),
        0,
        "peer asks settles what it printed"
    );
}

fn codex_hook_peer(sandbox: &Sandbox, payload: &Value) -> String {
    sandbox.json(
        &["hook", "session", "--backend", "codex"],
        Some(payload.clone()),
    );
    sandbox.json(&["peer", "list"], None)[0]["peer_id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn hook_shows(output: &Output, text: &str) {
    let value: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    assert!(
        value["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .is_some_and(|context| context.contains(text)),
        "{text} missing: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_hook_settles_the_inbox_it_showed() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let payload = json!({"session_id": "lease-shown", "cwd": sandbox.root});
    let peer_id = codex_hook_peer(&sandbox, &payload);
    sandbox.json(&["peer", "notify", &peer_id, "shown-once"], None);
    let shown = sandbox.run(
        &["hook", "prompt", "--backend", "codex"],
        Some(payload.clone()),
    );
    hook_shows(&shown, "shown-once");
    assert_eq!(
        inbox_count(&sandbox, &peer_id),
        0,
        "the hook settles what it printed"
    );
    let next = sandbox.run(&["hook", "prompt", "--backend", "codex"], Some(payload));
    assert!(next.status.success());
    assert!(
        next.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&next.stdout)
    );
}

/* an ask shows its text to the model once: a hook that hands records over in its Inbox does not
list the same asks again, and a prompt that is the ask's own peer message (a drainer started
or steered the turn with it) leaves it out of the list; the rest stay listed */
#[test]
fn a_hook_lists_an_ask_its_context_does_not_already_carry() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let payload = json!({"session_id": "listed-once", "cwd": sandbox.root});
    let peer_id = codex_hook_peer(&sandbox, &payload);
    let root = sandbox.root.to_str().unwrap().to_string();
    sandbox.json(
        &[
            "peer",
            "register",
            "--name",
            "s",
            "--peer-id",
            "s",
            "--path",
            &root,
        ],
        None,
    );
    let ask = |text: &str| {
        sandbox.json(
            &[
                "peer",
                "ask",
                &peer_id,
                text,
                "--from-peer",
                "s",
                "--watch",
                "false",
            ],
            None,
        )["correlation_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let first = ask("first question");
    ask("second question");
    let context = |prompt: &str| {
        let shown = sandbox.run(
            &["hook", "prompt", "--backend", "codex"],
            Some(json!({"session_id": "listed-once", "cwd": sandbox.root, "prompt": prompt})),
        );
        let value: Value = serde_json::from_slice(&shown.stdout).unwrap_or_default();
        value["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let times = |context: &str, text: &str| context.matches(text).count();
    let handed = context("hello");
    assert_eq!(
        (
            times(&handed, "first question"),
            times(&handed, "second question")
        ),
        (1, 1),
        "the Inbox hands both over and the list repeats neither:\n{handed}"
    );
    let delivered = format!(
        "<peer-message from=\"@s\" to=\"@{peer_id}\" type=\"ask\" correlation-id=\"{first}\">\nfirst question\n</peer-message>"
    );
    let steered = context(&delivered);
    assert_eq!(
        (
            times(&steered, "first question"),
            times(&steered, "second question")
        ),
        (0, 0),
        "the ask the prompt carries is not listed again:\n{steered}"
    );
    let later = context("next");
    assert_eq!(
        (
            times(&later, "first question"),
            times(&later, "second question")
        ),
        (0, 0),
        "open asks the context does not carry are named:\n{later}"
    );
}

/* once a Claude Code session has been shown an ask whole, a later reminder names it without its
text: the stop that holds the turn for an open ask the model put off says which one, and the
text stays a wait away */
#[test]
fn a_reminder_names_an_ask_the_session_was_already_shown() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let payload = json!({"session_id": "claude-shown", "cwd": sandbox.root});
    sandbox.json(
        &["hook", "session", "--backend", "claude-code"],
        Some(payload.clone()),
    );
    let peer_id = sandbox.json(&["peer", "list"], None)[0]["peer_id"]
        .as_str()
        .unwrap()
        .to_string();
    let root = sandbox.root.to_str().unwrap().to_string();
    sandbox.json(
        &[
            "peer",
            "register",
            "--name",
            "s",
            "--peer-id",
            "s",
            "--path",
            &root,
        ],
        None,
    );
    let cid = sandbox.json(
        &[
            "peer",
            "ask",
            &peer_id,
            "the deferred question",
            "--from-peer",
            "s",
            "--watch",
            "false",
        ],
        None,
    )["correlation_id"]
        .as_str()
        .unwrap()
        .to_string();
    let hook = |event: &str, extra: Value| {
        let mut input = payload.clone();
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let out = sandbox.run(&["hook", event, "--backend", "claude-code"], Some(input));
        serde_json::from_slice::<Value>(&out.stdout).unwrap_or_default()
    };
    let handed = hook("prompt", json!({"prompt": "hello"}));
    let context = handed["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert_eq!(
        context.matches("the deferred question").count(),
        1,
        "handed over once:\n{context}"
    );
    let held = hook("stop", json!({"stop_hook_active": false}));
    let reason = held["reason"].as_str().unwrap_or_default();
    assert_eq!(
        held["decision"], "block",
        "an open ask still holds the turn: {held}"
    );
    assert!(
        reason.contains(&cid),
        "the reminder names the ask: {reason}"
    );
    assert!(
        !reason.contains("the deferred question"),
        "and leaves its text out: {reason}"
    );
}

/* a Claude Code session that resumes with an ask owed is handed it by its SessionStart hook, once
and in a text short enough to be read; the next prompt's list names the ask without its text, and
the recipient's look, which does not wait, brings the text back */
#[test]
fn a_session_start_hands_a_backlog_over_once() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let payload = json!({"session_id": "claude-start", "cwd": sandbox.root});
    sandbox.json(
        &["hook", "session", "--backend", "claude-code"],
        Some(payload.clone()),
    );
    let peer_id = sandbox.json(&["peer", "list"], None)[0]["peer_id"]
        .as_str()
        .unwrap()
        .to_string();
    let root = sandbox.root.to_str().unwrap().to_string();
    sandbox.json(
        &[
            "peer",
            "register",
            "--name",
            "s",
            "--peer-id",
            "s",
            "--path",
            &root,
        ],
        None,
    );
    let cid = sandbox.json(
        &[
            "peer",
            "ask",
            &peer_id,
            &format!("the backlog question {}", "x".repeat(6000)),
            "--from-peer",
            "s",
            "--watch",
            "false",
        ],
        None,
    )["correlation_id"]
        .as_str()
        .unwrap()
        .to_string();
    let context = |event: &str, extra: Value| {
        let mut input = payload.clone();
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let out = sandbox.run(&["hook", event, "--backend", "claude-code"], Some(input));
        let value: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        value["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let started = context("session", json!({"source": "resume"}));
    assert!(
        started.len() < 10_000,
        "Claude Code would cut it:\n{started}"
    );
    assert_eq!(
        started.matches("the backlog question").count(),
        1,
        "handed over once:\n{started}"
    );
    let next = context("prompt", json!({"prompt": "hello"}));
    assert!(
        next.contains(&cid) && !next.contains("the backlog question"),
        "named, not repeated:\n{next}"
    );
    let look = sandbox.json(
        &["mcp", "--peer-id", &peer_id],
        Some(
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "amesh_wait", "arguments": {"correlation_id": cid, "timeout_seconds": 0}}}),
        ),
    );
    let text = look["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        text.contains("the backlog question"),
        "the look brings the text back: {look}"
    );
}
/* Another installation of amesh owns its own SessionStart group: an upgrade that moves one
program leaves that group's trigger and its approval exactly as they were, and the group is not
rewritten at all */
#[test]
fn setup_from_leaves_another_installations_codex_group_alone() {
    use sha2::{Digest, Sha256};
    let sandbox = Sandbox::new();
    let root = &sandbox.root;
    let previous = previous_amesh(root);
    let previous = previous.as_str();
    let new = root.join("new").join("amesh");
    fs::create_dir_all(new.parent().unwrap()).unwrap();
    stage_executable(Path::new(env!("CARGO_BIN_EXE_amesh")), &new).unwrap();
    let codex = resolved_path(root).join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let hooks_path = codex.join("hooks.json");
    let amesh = |program: &str| json!({"type": "command", "command": format!("'{program}' hook session --backend=codex"), "timeout": 10});
    let trust = |handler: &Value, matcher: &str| {
        let mut handler = handler.clone();
        handler["async"] = json!(false);
        let identity =
            json!({"matcher": matcher, "event_name": "session_start", "hooks": [handler]});
        format!(
            "sha256:{:x}",
            Sha256::digest(serde_json::to_vec(&identity).unwrap())
        )
    };
    let old = "startup|resume|clear";
    let elsewhere = json!({"matcher": old, "hooks": [amesh("/other dir/amesh")]});
    fs::write(
        &hooks_path,
        serde_json::to_vec_pretty(&json!({"hooks": {"SessionStart": [
            {"matcher": old, "hooks": [amesh(previous)]},
            elsewhere.clone()
        ]}}))
        .unwrap(),
    )
    .unwrap();
    let key = |group: usize| format!("{}:session_start:{group}:0", hooks_path.display());
    let elsewhere_hash = trust(&elsewhere["hooks"][0], old);
    fs::write(
        codex.join("config.toml"),
        trust_records(&[
            (key(0).as_str(), trust(&amesh(previous), old).as_str(), None),
            (key(1).as_str(), elsewhere_hash.as_str(), None),
        ]),
    )
    .unwrap();
    let result = isolate_session_env(&mut Command::new(&new), root)
        .env("HOME", root)
        .current_dir(root)
        .args(["setup", "codex", "--from", previous, "--home"])
        .arg(root)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        !stderr.contains("also holds a hook of another program"),
        "a group of another installation alone is not amesh's to move: {stderr}"
    );
    let after: Value = serde_json::from_slice(&fs::read(&hooks_path).unwrap()).unwrap();
    let group = &after["hooks"]["SessionStart"][0];
    assert_eq!(
        group["matcher"],
        json!("startup|resume|clear|compact"),
        "{after}"
    );
    let moved = checked_hook_line(
        group["hooks"][0]["command"].as_str().unwrap(),
        &new,
        "session --backend=codex",
    );
    assert_eq!(after["hooks"]["SessionStart"][1], elsewhere, "{after}");
    let config: toml_edit::DocumentMut = fs::read_to_string(codex.join("config.toml"))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        config["hooks"]["state"][&key(1)]["trusted_hash"].as_str(),
        Some(elsewhere_hash.as_str()),
        "{config}"
    );
    let moved_handler = json!({"type": "command", "command": moved, "timeout": 10});
    assert_eq!(
        config["hooks"]["state"][&key(0)]["trusted_hash"].as_str(),
        Some(trust(&moved_handler, "startup|resume|clear|compact").as_str()),
        "{config}"
    );
}

/* another installation's amesh hook in the same group makes the trigger shared: the trigger and
that hook's approval are kept, and only the moved hook's trust follows its command */
#[test]
fn setup_from_shares_a_codex_trigger_with_another_installations_hook() {
    use sha2::{Digest, Sha256};
    let sandbox = Sandbox::new();
    let root = &sandbox.root;
    let previous = previous_amesh(root);
    let previous = previous.as_str();
    let new = root.join("new").join("amesh");
    fs::create_dir_all(new.parent().unwrap()).unwrap();
    stage_executable(Path::new(env!("CARGO_BIN_EXE_amesh")), &new).unwrap();
    let codex = resolved_path(root).join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let hooks_path = codex.join("hooks.json");
    let amesh = |program: &str| json!({"type": "command", "command": format!("'{program}' hook session --backend=codex"), "timeout": 10});
    let trust = |handler: &Value, matcher: &str| {
        let mut handler = handler.clone();
        handler["async"] = json!(false);
        let identity =
            json!({"matcher": matcher, "event_name": "session_start", "hooks": [handler]});
        format!(
            "sha256:{:x}",
            Sha256::digest(serde_json::to_vec(&identity).unwrap())
        )
    };
    let old = "startup|resume|clear";
    let theirs = amesh("/other dir/amesh");
    let group = json!({"matcher": old, "hooks": [amesh(previous), theirs.clone()]});
    fs::write(
        &hooks_path,
        serde_json::to_vec_pretty(&json!({"hooks": {"SessionStart": [group.clone()]}})).unwrap(),
    )
    .unwrap();
    let key = |index: usize| format!("{}:session_start:0:{index}", hooks_path.display());
    let theirs_hash = trust(&theirs, old);
    fs::write(
        codex.join("config.toml"),
        trust_records(&[
            (
                key(0).as_str(),
                trust(&group["hooks"][0], old).as_str(),
                None,
            ),
            (key(1).as_str(), theirs_hash.as_str(), None),
        ]),
    )
    .unwrap();
    let result = isolate_session_env(&mut Command::new(&new), root)
        .env("HOME", root)
        .current_dir(root)
        .args(["setup", "codex", "--from", previous, "--home"])
        .arg(root)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("also holds a hook of another program"),
        "the shared group is named, so its trigger stays as it is: {stderr}"
    );
    let after: Value = serde_json::from_slice(&fs::read(&hooks_path).unwrap()).unwrap();
    let group_after = &after["hooks"]["SessionStart"][0];
    assert_eq!(group_after["matcher"], json!(old), "{after}");
    assert_eq!(group_after["hooks"][1], theirs, "{after}");
    let config: toml_edit::DocumentMut = fs::read_to_string(codex.join("config.toml"))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        config["hooks"]["state"][&key(1)]["trusted_hash"].as_str(),
        Some(theirs_hash.as_str()),
        "{config}"
    );
    let moved = checked_hook_line(
        group_after["hooks"][0]["command"].as_str().unwrap(),
        &new,
        "session --backend=codex",
    );
    let moved_handler = json!({"type": "command", "command": moved, "timeout": 10});
    assert_eq!(
        config["hooks"]["state"][&key(0)]["trusted_hash"].as_str(),
        Some(trust(&moved_handler, old).as_str()),
        "{config}"
    );
}

#[test]
fn a_reminder_has_one_shared_reader_instructions_and_restores_on_context_reset() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let payload = json!({"session_id": "reminder-context", "cwd": sandbox.root});
    sandbox.json(
        &["hook", "session", "--backend", "claude-code"],
        Some(payload.clone()),
    );
    let peer_id = sandbox.json(&["peer", "list"], None)[0]["peer_id"]
        .as_str()
        .unwrap()
        .to_string();
    let root = sandbox.root.to_str().unwrap().to_string();
    sandbox.json(
        &[
            "peer",
            "register",
            "--name",
            "s",
            "--peer-id",
            "s",
            "--path",
            &root,
        ],
        None,
    );
    let send = |text: &str| {
        sandbox.json(
            &[
                "peer",
                "ask",
                &peer_id,
                text,
                "--from-peer",
                "s",
                "--watch",
                "false",
            ],
            None,
        )["correlation_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let first = send("alpha original");
    let second = send("beta original");
    let read = |event: &str, source: &str| {
        let mut input = payload.clone();
        input["source"] = json!(source);
        let out = sandbox.run(&["hook", event, "--backend", "claude-code"], Some(input));
        let value: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        value["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let initial = read("prompt", "");
    assert_eq!(initial.matches("alpha original").count(), 1);
    assert_eq!(initial.matches("beta original").count(), 1);
    assert!(
        !initial.contains(
            "Rows that name only a correlation_id and from_peer are still-open asks shown earlier"
        ),
        "{initial}"
    );
    let named = read("prompt", "");
    assert!(named.contains(&first) && named.contains(&second));
    assert!(!named.contains("alpha original") && !named.contains("beta original"));
    assert_eq!(
        named
            .matches("Rows that name only a correlation_id and from_peer are still-open asks shown earlier")
            .count(),
        1,
        "{named}"
    );
    let rows = named.split_once("Pending asks:\n").unwrap().1;
    let end = rows.find("\n]").unwrap() + 2;
    let list: Value = serde_json::from_str(&rows[..end]).unwrap();
    assert!(list
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row.as_object().unwrap().len() == 2));
    for source in ["compact", "clear"] {
        let restored = read("session", source);
        assert_eq!(
            restored.matches("alpha original").count(),
            1,
            "{source}: {restored}"
        );
        assert_eq!(
            restored.matches("beta original").count(),
            1,
            "{source}: {restored}"
        );
        assert!(
            restored.contains("context restored"),
            "{source}: {restored}"
        );
        assert!(restored.contains("in circle"), "{source}: {restored}");
        let next = read("prompt", "");
        assert!(
            !next.contains("alpha original") && !next.contains("beta original"),
            "{next}"
        );
    }
    send("waits for the fresh start");
    for source in ["startup", "resume"] {
        let resumed = read("session", source);
        assert!(
            resumed.contains(&first) && !resumed.contains("alpha original"),
            "{source}: {resumed}"
        );
        assert!(resumed.contains("in circle"), "{source}: {resumed}");
    }
    let unseen = send("gamma original");
    sandbox.json(&["peer", "asks", "--peer-id", &peer_id], None);
    let restored = read("session", "compact");
    let rows = restored.split_once("Pending asks:\n").unwrap().1;
    let end = rows.find("\n]").unwrap() + 2;
    let list: Value = serde_json::from_str(&rows[..end]).unwrap();
    let fresh = list
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["correlation_id"] == unseen)
        .unwrap();
    assert_eq!(fresh["text"], "gamma original");
    assert!(
        fresh.get("status").is_none(),
        "unseen asks are not restored: {fresh}"
    );

    send("delta original");
    sandbox.json(&["peer", "asks", "--peer-id", &peer_id], None);
    let mixed = read("session", "resume");
    assert!(
        mixed.contains(&first) && !mixed.contains("alpha original"),
        "{mixed}"
    );
    assert!(!mixed.contains("in circle"), "no primer: {mixed}");
    assert_eq!(mixed.matches("delta original").count(), 1, "{mixed}");
    assert_eq!(
        mixed
            .matches("Rows that name only a correlation_id and from_peer")
            .count(),
        1,
        "{mixed}"
    );
}

#[test]
fn a_codex_prompt_reports_the_ask_it_carries() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let payload = json!({"session_id": "codex-carried", "cwd": sandbox.root});
    let peer_id = codex_hook_peer(&sandbox, &payload);
    let root = sandbox.root.to_str().unwrap().to_string();
    sandbox.json(
        &[
            "peer",
            "register",
            "--name",
            "sender",
            "--peer-id",
            "sender",
            "--path",
            &root,
        ],
        None,
    );
    let cid = sandbox.json(
        &[
            "peer",
            "ask",
            &peer_id,
            "carried question",
            "--from-peer",
            "sender",
            "--watch",
            "false",
        ],
        None,
    )["correlation_id"]
        .as_str()
        .unwrap()
        .to_string();
    sandbox.json(&["peer", "asks", "--peer-id", &peer_id], None);
    let read = |prompt: &str| {
        let mut input = payload.clone();
        input["prompt"] = json!(prompt);
        let out = sandbox.run(&["hook", "prompt", "--backend", "codex"], Some(input));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let prompt = format!("<peer-message from=\"@sender\" to=\"@{peer_id}\" type=\"ask\" correlation-id=\"{cid}\">\ncarried question\n</peer-message>");
    assert!(!read(&prompt).contains("carried question"));
    let later = read("next");
    assert!(
        later.contains(&cid) && !later.contains("carried question"),
        "{later}"
    );
}

fn report_shown(sandbox: &Sandbox, peer_id: &str, session: &str, cid: &str) {
    let body = json!({"peer_id": peer_id, "session_id": session, "correlation_ids": [cid]});
    let (status, response) = hub_http(&sandbox.bind, "POST", "/asks/shown", Some(&body)).unwrap();
    assert_eq!(status, 200, "{response}");
    let result: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(result["accepted"], json!([cid]), "{response}");
}

#[test]
fn a_pi_tree_hook_restores_only_selected_shown_asks_without_leasing_records() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let mut payload = json!({"session_id": "pi-tree", "cwd": sandbox.root});
    let start = sandbox.json(
        &["hook", "session", "--backend", "pi"],
        Some(payload.clone()),
    );
    let peer = start["peer_id"].as_str().unwrap().to_string();
    sandbox.json(&["peer", "register", "--name", "s", "--peer-id", "s"], None);
    let send = |text| {
        sandbox.json(
            &[
                "peer",
                "ask",
                &peer,
                text,
                "--from-peer",
                "s",
                "--watch",
                "false",
            ],
            None,
        )["correlation_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let retained = send("retained whole");
    let lost = send("lost whole");
    let unshown = send("unshown whole");
    report_shown(&sandbox, &peer, "pi-tree", &retained);
    report_shown(&sandbox, &peer, "pi-tree", &lost);
    let before = inbox_count(&sandbox, &peer);
    payload["source"] = json!("tree");
    payload["peer_id"] = json!(peer);
    payload["restore_cids"] = json!([]);
    let view = sandbox.json(
        &["hook", "session", "--backend", "pi"],
        Some(payload.clone()),
    );
    assert_eq!(view["candidates"].as_array().unwrap().len(), 2);
    assert_eq!(view["whole"], json!([]));
    assert_eq!(view["context"], "");
    payload["restore_cids"] = json!([lost, unshown]);
    let restored = sandbox.json(
        &["hook", "session", "--backend", "pi"],
        Some(payload.clone()),
    );
    assert_eq!(restored["whole"], json!([lost]));
    assert_eq!(restored["pending"].as_array().unwrap().len(), 1);
    assert_eq!(restored["pending"][0]["correlation_id"], lost);
    let context = restored["context"].as_str().unwrap();
    assert!(
        context.contains("lost whole")
            && !context.contains("retained whole")
            && !context.contains("unshown whole")
            && context.contains("context restored after session-tree navigation")
    );
    assert_eq!(inbox_count(&sandbox, &peer), before);
    assert!(restored.get("inbox").is_none() && restored.get("lease").is_none());
    payload["carried"] = json!([lost]);
    let carried = sandbox.json(&["hook", "session", "--backend", "pi"], Some(payload));
    assert_eq!(carried["whole"], json!([]));
    assert_eq!(inbox_count(&sandbox, &peer), before);
}

#[test]
fn a_pi_hook_separates_reminders_from_delivery_and_reports_whole() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let payload = json!({"session_id": "pi-reminder", "cwd": sandbox.root});
    let start = sandbox.json(
        &["hook", "session", "--backend", "pi"],
        Some(payload.clone()),
    );
    let peer_id = start["peer_id"].as_str().unwrap().to_string();
    let root = sandbox.root.to_str().unwrap().to_string();
    sandbox.json(
        &[
            "peer",
            "register",
            "--name",
            "s",
            "--peer-id",
            "s",
            "--path",
            &root,
        ],
        None,
    );
    let send = |text: &str| {
        sandbox.json(
            &[
                "peer",
                "ask",
                &peer_id,
                text,
                "--from-peer",
                "s",
                "--watch",
                "false",
            ],
            None,
        )["correlation_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let first = send("pi whole original");
    let second = send("pi carried original");
    let inbox = sandbox.json(
        &["hook", "prompt", "--backend", "pi"],
        Some(payload.clone()),
    );
    assert_eq!(inbox["inbox"].as_array().unwrap().len(), 2);
    assert_eq!(inbox["whole"], json!([]));
    assert!(!inbox["context"].as_str().unwrap().contains("Inbox:"));
    assert_eq!(inbox["pending"], json!([]));
    let lease = inbox["lease"].as_str().unwrap();
    sandbox.json(&["peer", "settle", lease, "--peer-id", &peer_id], None);
    let mut input = payload.clone();
    input["carried"] = json!([second.clone()]);
    let reminder = sandbox.json(&["hook", "stop", "--backend", "pi"], Some(input.clone()));
    assert_eq!(reminder["whole"], json!([first.clone()]));
    assert_eq!(reminder["pending"].as_array().unwrap().len(), 1);
    let context = reminder["context"].as_str().unwrap();
    assert!(
        context.contains("pi whole original") && !context.contains("pi carried original"),
        "{context}"
    );
    report_shown(&sandbox, &peer_id, "pi-reminder", &first);
    let named = sandbox.json(&["hook", "stop", "--backend", "pi"], Some(input.clone()));
    assert_eq!(named["whole"], json!([]));
    assert_eq!(
        named["pending"],
        json!([{"correlation_id": first, "from_peer": "s"}])
    );
    let ctx = named["context"].as_str().unwrap();
    assert_eq!(
        ctx.matches("Rows that name only a correlation_id and from_peer")
            .count(),
        1,
        "{ctx}"
    );
    assert!(
        !ctx.contains("pi whole original") && !ctx.contains("pi carried original"),
        "{ctx}"
    );

    let third = send("pi shown backlog");
    report_shown(&sandbox, &peer_id, "pi-reminder", &third);
    let backlog = sandbox.json(&["hook", "stop", "--backend", "pi"], Some(input));
    assert_eq!(backlog["whole"], json!([]));
    assert!(backlog["pending"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row == &json!({"correlation_id": third, "from_peer": "s"})));
    /* inbox is the original transport batch, deduplicated by record id in the extension
    accept log; pending and whole are the reminder channel, filtered by shown. */
    assert_eq!(backlog["inbox"][0]["correlation_id"], third);
    assert_eq!(inbox_count(&sandbox, &peer_id), 1);
    assert!(!backlog["context"]
        .as_str()
        .unwrap()
        .contains("pi shown backlog"));
}

#[test]
fn a_codex_compact_restores_an_open_named_ask() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let payload = json!({"session_id": "codex-compact", "cwd": sandbox.root});
    let peer_id = codex_hook_peer(&sandbox, &payload);
    let root = sandbox.root.to_str().unwrap().to_string();
    sandbox.json(
        &[
            "peer",
            "register",
            "--name",
            "s",
            "--peer-id",
            "s",
            "--path",
            &root,
        ],
        None,
    );
    let cid = sandbox.json(
        &[
            "peer",
            "ask",
            &peer_id,
            "codex restore original",
            "--from-peer",
            "s",
            "--watch",
            "false",
        ],
        None,
    )["correlation_id"]
        .as_str()
        .unwrap()
        .to_string();
    let read = |event: &str, source: &str| {
        let mut input = payload.clone();
        input["source"] = json!(source);
        let out = sandbox.run(&["hook", event, "--backend", "codex"], Some(input));
        let value: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        value["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    assert_eq!(
        read("prompt", "").matches("codex restore original").count(),
        1
    );
    let restored = read("session", "compact");
    assert_eq!(
        restored.matches("codex restore original").count(),
        1,
        "{restored}"
    );
    assert!(restored.contains("context restored"), "{restored}");
    let next = read("prompt", "");
    assert!(
        next.contains(&cid) && !next.contains("codex restore original"),
        "{next}"
    );
}

#[test]
fn a_shown_ask_in_the_inbox_is_named_or_restored_not_delivered_twice() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let payload = json!({"session_id": "shown-backlog", "cwd": sandbox.root});
    sandbox.json(
        &["hook", "session", "--backend", "claude-code"],
        Some(payload.clone()),
    );
    let peer_id = sandbox.json(&["peer", "list"], None)[0]["peer_id"]
        .as_str()
        .unwrap()
        .to_string();
    let root = sandbox.root.to_str().unwrap().to_string();
    sandbox.json(
        &[
            "peer",
            "register",
            "--name",
            "s",
            "--peer-id",
            "s",
            "--path",
            &root,
        ],
        None,
    );
    let send = |text: &str| {
        sandbox.json(
            &[
                "peer",
                "ask",
                &peer_id,
                text,
                "--from-peer",
                "s",
                "--watch",
                "false",
            ],
            None,
        )["correlation_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let read = |event: &str, source: &str| {
        let mut input = payload.clone();
        input["source"] = json!(source);
        let out = sandbox.run(&["hook", event, "--backend", "claude-code"], Some(input));
        let value: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        value["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let first = send("shown but still owed");
    report_shown(&sandbox, &peer_id, "shown-backlog", &first);
    assert_eq!(inbox_count(&sandbox, &peer_id), 1);
    let ordinary = read("prompt", "");
    assert!(
        ordinary.contains(&first) && !ordinary.contains("shown but still owed"),
        "{ordinary}"
    );
    assert!(!ordinary.contains("Inbox:"), "{ordinary}");
    assert_eq!(inbox_count(&sandbox, &peer_id), 0);
    let second = send("shown compact backlog");
    report_shown(&sandbox, &peer_id, "shown-backlog", &second);
    assert_eq!(inbox_count(&sandbox, &peer_id), 1);
    let restored = read("session", "compact");
    assert_eq!(
        restored.matches("shown compact backlog").count(),
        1,
        "{restored}"
    );
    assert!(
        restored.contains("context restored") && !restored.contains("Inbox:"),
        "{restored}"
    );
    assert_eq!(inbox_count(&sandbox, &peer_id), 0);
    let pending = sandbox.json(&["peer", "asks", "--peer-id", &peer_id], None);
    assert_eq!(pending["inbox"], json!([]));
    assert!(pending["asks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["correlation_id"] == second && a["open"] == true));
}

/* An upgrade that moves one installation and rewrites no trust record leaves the config file
untouched: the other installation's approved hash is the same hash after the group keeps its
trigger, and writing it back would rewrite a file amesh has no business changing */
#[test]
fn setup_from_does_not_write_a_config_whose_records_do_not_change() {
    use sha2::{Digest, Sha256};
    let sandbox = Sandbox::new();
    let root = &sandbox.root;
    let previous = previous_amesh(root);
    let previous = previous.as_str();
    let new = root.join("new").join("amesh");
    fs::create_dir_all(new.parent().unwrap()).unwrap();
    stage_executable(Path::new(env!("CARGO_BIN_EXE_amesh")), &new).unwrap();
    let codex = resolved_path(root).join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let hooks_path = codex.join("hooks.json");
    let config_path = codex.join("config.toml");
    let amesh = |program: &str| json!({"type": "command", "command": format!("'{}' hook session --backend=codex", program), "timeout": 10});
    let trust = |handler: &Value, matcher: &str| {
        let mut handler = handler.clone();
        handler["async"] = json!(false);
        let identity =
            json!({"matcher": matcher, "event_name": "session_start", "hooks": [handler]});
        format!(
            "sha256:{:x}",
            Sha256::digest(serde_json::to_vec(&identity).unwrap())
        )
    };
    let old = "startup|resume|clear";
    let group = json!({"matcher": old, "hooks": [amesh(previous), amesh("/other dir/amesh")]});
    fs::write(
        &hooks_path,
        serde_json::to_vec_pretty(&json!({"hooks": {"SessionStart": [group.clone()]}})).unwrap(),
    )
    .unwrap();
    /* only the other installation's record exists, and it carries the quoting and the comment a
    person wrote; the moved handler has none. The key goes in through toml_edit, and the quoting
    and the comment are put back over its rendering, so a Windows path cannot break the file */
    let key = format!("{}:session_start:0:1", hooks_path.display());
    let hash = trust(&group["hooks"][1], old);
    let written = format!(
        "# edited by hand\n\n{}",
        trust_records(&[(key.as_str(), hash.as_str(), None)])
    )
    .replace(
        &format!("trusted_hash = \"{hash}\""),
        &format!("trusted_hash = '{hash}'  # approved"),
    );
    fs::write(&config_path, &written).unwrap();
    let before = fs::metadata(&config_path).unwrap();
    let before_identity = file_identity(&config_path);
    let result = isolate_session_env(&mut Command::new(&new), root)
        .env("HOME", root)
        .current_dir(root)
        .args(["setup", "codex", "--from", previous, "--home"])
        .arg(root)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(fs::read_to_string(&config_path).unwrap(), written);
    let after = fs::metadata(&config_path).unwrap();
    assert_eq!(
        after.modified().unwrap(),
        before.modified().unwrap(),
        "written back"
    );
    assert_eq!(
        file_identity(&config_path),
        before_identity,
        "written back through a new file"
    );
    let hooks: Value = serde_json::from_slice(&fs::read(&hooks_path).unwrap()).unwrap();
    let group_after = &hooks["hooks"]["SessionStart"][0];
    assert_eq!(group_after["matcher"], json!(old), "{hooks}");
    checked_hook_line(
        group_after["hooks"][0]["command"].as_str().unwrap(),
        &new,
        "session --backend=codex",
    );
    assert_eq!(group_after["hooks"][1], group["hooks"][1], "{hooks}");
}

/* a proxy to the hub that cuts the connection carrying POST /asks/pending/settle. Requests are
read whole, framed by Content-Length, so the settle is told by its exact path before any byte
of it is forwarded, whether the client opens a connection per request or keeps one open */
struct SettleCutter {
    bind: String,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SettleCutter {
    fn start(upstream: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let bind = listener.local_addr().unwrap().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let halt = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut relays = Vec::new();
            for client in listener.incoming() {
                if halt.load(Ordering::SeqCst) {
                    break;
                }
                let (Ok(client), Ok(server)) = (client, TcpStream::connect(&upstream)) else {
                    continue;
                };
                let ends = (client.try_clone().unwrap(), server.try_clone().unwrap());
                relays.push((
                    ends,
                    std::thread::spawn(move || cut_settle(&client, &server)),
                ));
            }
            for ((client, server), relay) in relays {
                let _ = client.shutdown(std::net::Shutdown::Both);
                let _ = server.shutdown(std::net::Shutdown::Both);
                let _ = relay.join();
            }
        });
        Self {
            bind,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for SettleCutter {
    /* woken like AcceptCounter; joining proves the listener and every relayed connection are
    closed */
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(&self.bind);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn cut_settle(client: &TcpStream, server: &TcpStream) {
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let _ = std::io::copy(&mut &*server, &mut &*client);
            let _ = client.shutdown(std::net::Shutdown::Both);
        });
        let mut requests = BufReader::new(client);
        let mut to_hub = server;
        loop {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                if matches!(requests.read_until(b'\n', &mut head), Ok(0) | Err(_)) {
                    let _ = server.shutdown(std::net::Shutdown::Write);
                    return;
                }
            }
            let text = String::from_utf8_lossy(&head);
            if text.split(' ').nth(1) == Some("/asks/pending/settle") {
                break;
            }
            let length = text
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse().ok())
                .unwrap_or(0);
            let mut body = vec![0; length];
            if requests.read_exact(&mut body).is_err()
                || to_hub.write_all(&head).is_err()
                || to_hub.write_all(&body).is_err()
            {
                break;
            }
        }
        let _ = client.shutdown(std::net::Shutdown::Both);
        let _ = server.shutdown(std::net::Shutdown::Both);
    });
}

#[test]
fn a_hook_whose_settle_cannot_reach_the_hub_leaves_the_inbox_to_come_back() {
    let mut sandbox = Sandbox::new();
    sandbox.start_with(&[("AMESH_LEASE_SECS", "1")]);
    let payload = json!({"session_id": "lease-lost", "cwd": sandbox.root});
    let peer_id = codex_hook_peer(&sandbox, &payload);
    sandbox.json(&["peer", "notify", &peer_id, "comes-back"], None);
    let proxy = SettleCutter::start(sandbox.bind.clone());
    let lost = sandbox.run_text(
        &["hook", "prompt", "--backend", "codex"],
        &payload.to_string(),
        &[("AMESH_BIND", &proxy.bind)],
    );
    let bind = proxy.bind.clone();
    drop(proxy);
    assert!(listen_pids(&bind).is_empty(), "the proxy stops listening");
    let stderr = String::from_utf8_lossy(&lost.stderr);
    assert!(lost.status.success(), "{stderr}");
    hook_shows(&lost, "comes-back");
    assert!(
        stderr.contains("settle lease-"),
        "a lost settle is logged: {stderr}"
    );
    assert_eq!(
        inbox_count(&sandbox, &peer_id),
        1,
        "the hub keeps what it never heard settled"
    );
    std::thread::sleep(Duration::from_millis(1500));
    let again = sandbox.run(&["hook", "prompt", "--backend", "codex"], Some(payload));
    hook_shows(&again, "comes-back");
}

fn assert_harness_env_guard(script: &str, state: bool, bind: bool) {
    let sandbox = Sandbox::new();
    let home = sandbox.root.join("home");
    let tmp = home.join("tmp");
    fs::create_dir_all(&tmp).unwrap();
    assert!(listen_pids(&sandbox.bind).is_empty());
    let mut node = Command::new("node");
    node.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("TMPDIR", &tmp)
        .current_dir(&home)
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests")
                .join(script),
        );
    #[cfg(windows)]
    node.env(
        "SystemRoot",
        std::env::var_os("SystemRoot").expect("SystemRoot"),
    )
    .env("USERPROFILE", &home)
    .env("APPDATA", home.join("AppData/Roaming"))
    .env("LOCALAPPDATA", home.join("AppData/Local"))
    .env("TEMP", &tmp)
    .env("TMP", &tmp);
    if state {
        node.env("AMESH_STATE", home.join("state.db"));
    }
    if bind {
        node.env("AMESH_BIND", &sandbox.bind);
    }
    let output = node.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "{script}: state={state} bind={bind}: {stderr}"
    );
    assert!(
        !stderr.contains("TypeError"),
        "{script}: state={state} bind={bind}: the harness crashed: {stderr}"
    );
    assert!(
        !stderr.contains("    at "),
        "{script}: state={state} bind={bind}: unexpected Node stack: {stderr}"
    );
    assert!(
        stderr
            .starts_with("amesh harness: AMESH_STATE and AMESH_BIND must both point at a sandbox"),
        "{script}: state={state} bind={bind}: {stderr}"
    );
    assert!(
        fs::read_dir(&home)
            .unwrap()
            .all(|entry| entry.unwrap().path() == tmp)
            && fs::read_dir(&tmp).unwrap().next().is_none(),
        "{script}: state={state} bind={bind}: the harness wrote into HOME"
    );
    assert!(
        listen_pids(&sandbox.bind).is_empty(),
        "{script}: state={state} bind={bind}: the harness left a listener"
    );
}

#[test]
fn pi_harness_rejects_missing_state() {
    assert_harness_env_guard("pi_hook.mjs", false, true);
}

#[test]
fn pi_harness_rejects_missing_bind() {
    assert_harness_env_guard("pi_hook.mjs", true, false);
}

#[test]
fn pi_harness_rejects_missing_both() {
    assert_harness_env_guard("pi_hook.mjs", false, false);
}

#[test]
fn hook_hold_keeps_a_log_owned_until_its_pipe_closes() {
    let sandbox = Sandbox::new();
    let path = sandbox.root.join("inbox.owner");
    let mut one_guard = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "hold"])
            .arg(&path)
            .spawn()
            .unwrap(),
    ));
    let one = one_guard.0.as_mut().unwrap();
    let mut first = String::new();
    std::io::BufReader::new(one.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    assert_eq!(first, "owner\n", "the first holder must acquire the log");
    let mut two_guard = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "hold"])
            .arg(&path)
            .spawn()
            .unwrap(),
    ));
    let two = two_guard.0.as_mut().unwrap();
    let stdout = two.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if line.unwrap() == "owner" {
                let _ = tx.send("owner\n".to_string());
                break;
            }
        }
    });
    let quiet = Duration::from_millis(200);
    assert!(
        rx.recv_timeout(quiet).is_err(),
        "the second holder must wait"
    );
    drop(one.stdin.take());
    assert!(one.wait().unwrap().success());
    assert_eq!(rx.recv_timeout(STUCK).unwrap(), "owner\n");
    drop(two.stdin.take());
    assert!(two.wait().unwrap().success());
    reader.join().unwrap();
}

#[test]
fn a_waiting_hook_holder_exits_when_its_pipe_closes() {
    let sandbox = Sandbox::new();
    let path = sandbox.root.join("inbox.owner");
    let mut one_guard = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "hold"])
            .arg(&path)
            .spawn()
            .unwrap(),
    ));
    let one = one_guard.0.as_mut().unwrap();
    let mut line = String::new();
    BufReader::new(one.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "owner\n");
    let mut two_guard = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "hold"])
            .arg(&path)
            .spawn()
            .unwrap(),
    ));
    let two = two_guard.0.as_mut().unwrap();
    drop(two.stdin.take());
    let deadline = Instant::now() + STUCK;
    let exited = loop {
        if let Some(status) = two.try_wait().unwrap() {
            break status.success();
        }
        if Instant::now() >= deadline {
            two.kill().unwrap();
            two.wait().unwrap();
            break false;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    drop(one.stdin.take());
    one.wait().unwrap();
    assert!(
        exited,
        "a cancelled waiter must exit while the owner is still alive"
    );
}

/* Windows args run in installed_hooks_execute_against_the_daemon */
#[cfg(unix)]
#[test]
fn claude_hook_runs_when_the_host_uses_only_command() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let setup = sandbox.run(
        &[
            "setup",
            "claude-code",
            "--home",
            sandbox.root.to_str().unwrap(),
        ],
        None,
    );
    assert!(
        setup.status.success(),
        "{}",
        String::from_utf8_lossy(&setup.stderr)
    );
    let config: Value =
        serde_json::from_slice(&fs::read(sandbox.root.join(".claude/settings.json")).unwrap())
            .unwrap();
    let command = config["hooks"]["SessionStart"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    let mut child = isolate_session_env(&mut Command::new("sh"), &sandbox.root)
        .args(["-c", command])
        .env("AMESH_BIND", &sandbox.bind)
        .env("AMESH_TOKEN", "cli-test-token")
        .env("AMESH_STATE", sandbox.root.join("state.json"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            json!({"session_id": "older-claude", "cwd": sandbox.root})
                .to_string()
                .as_bytes(),
        )
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let response: Value =
        serde_json::from_slice(&result.stdout).expect("the host must receive hook JSON");
    assert_eq!(
        response["hookSpecificOutput"]["hookEventName"],
        "SessionStart"
    );
}

#[test]
fn installed_hooks_execute_against_the_daemon() {
    let mut sandbox = Sandbox::new();
    /* the pi harness compares primers taken seconds apart, rosters included: the hook peers
    below go quiet after registering and must not expire mid-run */
    sandbox.start_with(&[("AMESH_PEER_ONLINE_SECS", "3600")]);
    let setup = sandbox.run(&["setup", "--home", sandbox.root.to_str().unwrap()], None);
    assert!(
        setup.status.success(),
        "{}",
        String::from_utf8_lossy(&setup.stderr)
    );
    for path in [".claude/settings.json", ".codex/hooks.json"] {
        let config: Value =
            serde_json::from_slice(&fs::read(sandbox.root.join(path)).unwrap()).unwrap();
        let handler = &config["hooks"]["SessionStart"][0]["hooks"][0];
        let command = handler["command"].as_str().unwrap();
        /* a handler can use either a program with its words or a shell line */
        let mut host = match handler["args"].as_array() {
            Some(args) => {
                let mut program = Command::new(command);
                program.args(args.iter().map(|arg| arg.as_str().unwrap()));
                program
            }
            None => {
                let mut shell = if cfg!(windows) {
                    Command::new("powershell.exe")
                } else {
                    Command::new("sh")
                };
                if cfg!(windows) {
                    shell.args(["-NoProfile", "-Command", command]);
                } else {
                    shell.args(["-c", command]);
                }
                shell
            }
        };
        let mut child = isolate_session_env(&mut host, &sandbox.root)
            .env("AMESH_BIND", &sandbox.bind)
            .env("AMESH_TOKEN", "cli-test-token")
            .env("AMESH_STATE", sandbox.root.join("state.json"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                json!({"session_id": path, "cwd": sandbox.root})
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let response: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(
            response["hookSpecificOutput"]["hookEventName"],
            "SessionStart"
        );
    }
    let mut node = Command::new("node");
    isolate_session_env(&mut node, &sandbox.root)
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/pi_hook.mjs"))
        .arg(sandbox.root.join(".pi/agent/extensions/amesh.ts"))
        .arg(sandbox.amesh())
        .arg(&sandbox.root)
        .env("AMESH_BIND", &sandbox.bind)
        .env("AMESH_TOKEN", "cli-test-token")
        .env("AMESH_STATE", sandbox.root.join("state.json"));
    let result = harness_output(&mut node);
    /* node:test names the failing subtest on stdout; stderr only carries the faults the
    harness injects on purpose */
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("passed against the daemon"));
}

/* a copy of the hub inside the sandbox, so replacing it touches no other test */
fn sandbox_binary(sandbox: &Sandbox) -> PathBuf {
    let binary = sandbox
        .root
        .join(format!("bin/amesh{}", std::env::consts::EXE_SUFFIX));
    fs::create_dir(binary.parent().unwrap()).unwrap();
    stage_executable(&sandbox.amesh(), &binary).unwrap();
    binary
}

/* renamed over the path the way cargo install does it; the new file notes its arguments,
then runs the real hub */
/* exec-on-replace */
#[cfg(unix)]
fn replace_with_noting_hub(sandbox: &Sandbox, binary: &Path, marker: &Path) {
    let staged = binary.with_extension("new");
    fs::write(
        &staged,
        format!(
            "#!/bin/sh\necho \"$@\" > '{}'\nexec '{}' \"$@\"\n",
            marker.display(),
            sandbox.amesh().display()
        ),
    )
    .unwrap();
    fs::set_permissions(&staged, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    fs::rename(&staged, binary).unwrap();
}

/* exec-on-replace */
#[cfg(unix)]
fn wait_for_restart(sandbox: &Sandbox, marker: &Path, pid: &str) {
    let deadline = Instant::now() + STUCK;
    while !(marker.exists() && listen_pids(&sandbox.bind).iter().any(|held| held == pid)) {
        assert!(
            Instant::now() < deadline,
            "the hub did not restart on its replaced binary: marker {}, listeners {:?}",
            marker.exists(),
            listen_pids(&sandbox.bind)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(fs::read_to_string(marker).unwrap().trim(), "serve");
}

/* exec-on-replace */
#[cfg(unix)]
#[test]
fn hub_restarts_in_place_when_its_binary_is_replaced() {
    let mut sandbox = Sandbox::new();
    let binary = sandbox_binary(&sandbox);
    sandbox.start_from(&binary, &[]);
    let job = sandbox.json(&["jobs", "create", "kept across the restart"], None);
    let title = |sandbox: &Sandbox| {
        sandbox.json(&["jobs", "show", job["job_id"].as_str().unwrap()], None)["title"].clone()
    };
    let alive = |sandbox: &mut Sandbox| {
        sandbox
            .daemon
            .as_mut()
            .unwrap()
            .try_wait()
            .unwrap()
            .is_none()
    };
    let pid = sandbox.daemon.as_ref().unwrap().id().to_string();
    let (lines, log) = std::sync::mpsc::channel();
    let stderr = sandbox.daemon.as_mut().unwrap().stderr.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let _ = lines.send(line);
        }
    });
    /* files that cannot run, renamed over the path: one the hub may not execute and one it
    may but cannot load; each is tried once and the hub serves on */
    for mode in [0o644, 0o755] {
        let staged = binary.with_extension("new");
        fs::write(&staged, "not a program\n").unwrap();
        fs::set_permissions(&staged, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        fs::rename(&staged, &binary).unwrap();
        let deadline = Instant::now() + STUCK;
        loop {
            let line = log
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| {
                    panic!("mode {mode:o}: no failed restart reported: {error}")
                });
            if line.contains("cannot restart") {
                break;
            }
        }
        let quiet = Instant::now() + QUIET;
        while let Ok(line) = log.recv_timeout(quiet.saturating_duration_since(Instant::now())) {
            assert!(
                !line.contains("was replaced"),
                "mode {mode:o}: a broken file is tried once: {line}"
            );
        }
        assert!(
            alive(&mut sandbox),
            "mode {mode:o}: a failed restart keeps the hub serving"
        );
        assert_eq!(title(&sandbox), "kept across the restart");
    }
    let marker = sandbox.root.join("restarted-with");
    replace_with_noting_hub(&sandbox, &binary, &marker);
    wait_for_restart(&sandbox, &marker, &pid);
    assert!(alive(&mut sandbox), "the restart keeps the process");
    assert_eq!(title(&sandbox), "kept across the restart");
}

/* exec-on-replace */
#[cfg(unix)]
#[test]
fn hub_notices_a_replacement_while_it_starts() {
    let mut sandbox = Sandbox::new();
    let binary = sandbox_binary(&sandbox);
    /* an exclusive hold on the state database stalls startup once the port is bound, for
    up to the hub's busy timeout of 5 s */
    let db = rusqlite::Connection::open(sandbox.root.join("state.db")).unwrap();
    db.execute_batch("BEGIN EXCLUSIVE").unwrap();
    sandbox.start_until(&binary, &[], |_| true);
    let pid = sandbox.daemon.as_ref().unwrap().id().to_string();
    let marker = sandbox.root.join("restarted-with");
    replace_with_noting_hub(&sandbox, &binary, &marker);
    drop(db);
    wait_for_restart(&sandbox, &marker, &pid);
}

#[test]
fn cli_routes_peer_mcp_list_add_and_delete() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.json(
        &[
            "peer",
            "register",
            "--name",
            "worker",
            "--backend",
            "pi",
            "--peer-id",
            "worker-id",
        ],
        None,
    );
    assert_eq!(
        sandbox.json(&["peer", "mcp", "list", "worker"], None)["servers"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    let added = sandbox.json(
        &["peer", "mcp", "add", "worker", "demo", "--command", "echo"],
        None,
    );
    assert_eq!(added["ok"], true);
    let listed = sandbox.json(&["peer", "mcp", "list", "worker"], None);
    assert_eq!(listed["servers"].as_array().unwrap().len(), 1);
    assert_eq!(listed["servers"][0]["name"], "demo");
    assert_eq!(listed["servers"][0]["command"], "echo");
    assert_eq!(
        sandbox.json(&["peer", "mcp", "delete", "worker", "demo"], None)["ok"],
        true
    );
    assert_eq!(
        sandbox.json(&["peer", "mcp", "list", "worker"], None)["servers"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn hook_ws_registers_peer_before_connect() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    let mut child = sandbox
        .command()
        .args(["hook", "ws", "--peer-id", worker, "--backend", "codex"])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + STUCK;
    let mut found = false;
    while Instant::now() < deadline {
        let peers = sandbox.json(&["peer", "list"], None);
        if peers.as_array().unwrap().iter().any(|peer| {
            peer["peer_id"] == worker && peer["backend"] == "codex" && peer["status"] == "online"
        }) {
            found = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        found,
        "hook ws must POST /peers before connect so prune/restart can recover"
    );
}

#[test]
fn hook_ws_starts_daemon_when_hub_is_down() {
    let sandbox = Sandbox::new();
    let peer = format!(
        "{}-boot",
        sandbox.root.file_name().unwrap().to_string_lossy()
    );
    let mut child = sandbox
        .command()
        .args(["hook", "ws", "--peer-id", &peer, "--backend", "codex"])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + STUCK;
    let mut found = false;
    while Instant::now() < deadline {
        if health_name(&sandbox.bind).as_deref() == Some("amesh") {
            let peers = sandbox.json(&["peer", "list"], None);
            if peers
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["peer_id"] == peer)
            {
                found = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    assert!(found, "hook ws must start the daemon and register {peer}");
}

#[test]
fn hook_ws_stays_up_after_hub_kill_past_retry_window() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    sandbox.json(
        &[
            "peer",
            "register",
            "--name",
            worker,
            "--backend",
            "pi",
            "--peer-id",
            worker,
        ],
        None,
    );
    /* the subject is surviving a hub kill, so the drainer needs a messaging socket to be a
    valid claude-code drainer at all */
    let sock = claude_socket_path(&sandbox);
    let _listener = ClaudeListener::bind(&sock).unwrap();
    let mut child = sandbox
        .command()
        .args(["hook", "ws", "--peer-id", worker])
        .env("CLAUDE_CODE_MESSAGING_SOCKET", &sock)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + STUCK;
    while Instant::now() < deadline {
        let peers = sandbox.json(&["peer", "list"], None);
        if peers
            .as_array()
            .unwrap()
            .iter()
            .any(|peer| peer["peer_id"] == worker && peer["status"] == "online")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_secs(3));
    if let Some(daemon) = sandbox.daemon.as_mut() {
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
    /* a hub that is away never ends the drainer; one that kept a deadline from its start, long
    past by now, would exit on its first failed reconnect about a second after the kill */
    std::thread::sleep(QUIET);
    let still = child.try_wait().unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        still.is_none(),
        "hook ws exited after hub SIGKILL past retry window: {still:?}"
    );
}

/* a Claude Code killed outright leaves its inbox socket file behind; its drainer leaves too,
once nobody has answered there for the whole span, with the hub up (asked after a write the
inbox refuses) or down (asked on a failed reconnect), instead of waiting on the file */
#[test]
fn hook_ws_leaves_an_inbox_its_host_left_behind() {
    for hub_up in [true, false] {
        let mut sandbox = Sandbox::new();
        let worker = sandbox.id("worker");
        sandbox.start();
        register_drain_peer(&sandbox, "claude-code");
        register_boss(&sandbox);
        let sock = inbox_name(sandbox.root.join("dead.s"));
        drop(ClaudeListener::bind(&sock).unwrap());
        /* A disconnected Unix socket leaves a filesystem entry */
        #[cfg(unix)]
        assert!(sock.exists());
        let mut child = sandbox
            .command()
            .args(["hook", "ws", "--peer-id", worker])
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &sock)
            .env("AMESH_WS_BEAT_SECS", "1")
            .env("AMESH_WS_RETRY_SECS", "2")
            .env("AMESH_UNANSWERED_INBOX_SECS", "2")
            .env("AMESH_UNREACHABLE_HUB_SECS", "1")
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_secs(1));
        if hub_up {
            sandbox.json(
                &[
                    "peer",
                    "notify",
                    worker,
                    "anyone there",
                    "--from-peer",
                    "boss",
                ],
                None,
            );
        } else if let Some(daemon) = sandbox.daemon.as_mut() {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
        let deadline = Instant::now() + STUCK;
        let mut exited = None;
        while exited.is_none() && Instant::now() < deadline {
            exited = child.try_wait().unwrap();
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            exited.is_some(),
            "the drainer waited on a dead inbox, hub up: {hub_up}"
        );
    }
}

/* the orphan: the host died with its socket file in place, nothing is queued, and the hub is
up. The drainer used to ping on every beat and never ask whether the inbox still answered,
so the hub kept the peer online until the drainer was killed by hand */
#[test]
fn hook_ws_leaves_a_dead_inbox_once_it_has_been_idle_for_the_span() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    register_drain_peer(&sandbox, "claude-code");
    let sock = inbox_name(sandbox.root.join("dead-idle.s"));
    drop(ClaudeListener::bind(&sock).unwrap());
    #[cfg(unix)]
    assert!(sock.exists());
    let mut child = sandbox
        .command()
        .args(["hook", "ws", "--peer-id", worker])
        .env("CLAUDE_CODE_MESSAGING_SOCKET", &sock)
        .env("AMESH_WS_BEAT_SECS", "1")
        .env("AMESH_WS_RETRY_SECS", "2")
        .env("AMESH_UNANSWERED_INBOX_SECS", "2")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + STUCK;
    let mut exited = None;
    while exited.is_none() && Instant::now() < deadline {
        exited = child.try_wait().unwrap();
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        exited.is_some(),
        "an idle drainer must leave an inbox nobody answers at: {stderr}"
    );
    /* On Windows the pipe vanishes with its server, so the endpoint check exits first. */
    #[cfg(unix)]
    assert!(
        stderr.contains("nobody has answered at the inbox socket for 2s, yield"),
        "expected the idle probe to yield: {stderr}"
    );
    let deadline = Instant::now() + STUCK;
    while peer_is_online(&sandbox, worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !peer_is_online(&sandbox, worker),
        "the idle drainer left its peer online"
    );
}

/* Windows probes with WaitNamedPipeW, which never opens an inbox connection. */
#[cfg(unix)]
#[test]
fn hook_ws_skips_idle_probes_during_claude_inbox_traffic() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    register_drain_peer(&sandbox, "claude-code");
    register_boss(&sandbox);
    let sock = inbox_name(sandbox.root.join("busy.s"));
    let listener = live_inbox(&sock);
    let _child = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", worker])
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &sock)
            .env("AMESH_WS_BEAT_SECS", "1")
            .env("AMESH_UNANSWERED_INBOX_SECS", "3")
            .spawn()
            .unwrap(),
    ));
    let deadline = Instant::now() + STUCK;
    let mut last: Option<Instant> = None;
    for i in 0..11 {
        let sent = Instant::now();
        sandbox.json(
            &["peer", "notify", worker, "busy", "--from-peer", "boss"],
            None,
        );
        loop {
            assert!(Instant::now() < deadline, "delivery {i} timed out");
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    if stream.read_to_end(&mut Vec::new()).unwrap() > 0 {
                        break;
                    }
                    /* a slow machine can leave the inbox idle for the whole span, and then a
                    probe is right */
                    assert!(
                        last.is_none_or(|last| last.elapsed() >= Duration::from_secs(3)),
                        "empty probe during traffic, before delivery {i}"
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("{error}"),
            }
        }
        last = Some(sent);
        std::thread::sleep(Duration::from_millis(550));
    }
}

#[test]
fn hook_ws_injects_direct_and_broadcast_into_claude_socket() {
    use std::io::BufRead;
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    register_drain_peer(&sandbox, "claude-code");
    register_boss(&sandbox);
    let sock = inbox_name(sandbox.root.join("ai.s"));
    let listener = ClaudeListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut child = sandbox
        .command()
        .args(["hook", "ws", "--peer-id", worker])
        .env("CLAUDE_CODE_MESSAGING_SOCKET", &sock)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + STUCK;
    let mut online = false;
    while Instant::now() < deadline {
        let peers = sandbox.json(&["peer", "list"], None);
        if peers
            .as_array()
            .unwrap()
            .iter()
            .any(|peer| peer["peer_id"] == worker && peer["status"] == "online")
        {
            online = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !online {
        let _ = child.kill();
        let out = child.wait_with_output().unwrap();
        panic!(
            "hook ws never connected: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(
        sandbox.json(
            &[
                "peer",
                "notify",
                worker,
                "inbox-ping",
                "--from-peer",
                "boss"
            ],
            None,
        )["ok"],
        true
    );
    sandbox.json(
        &[
            "peer",
            "broadcast",
            "inbox-broadcast",
            "--from-peer",
            "boss",
        ],
        None,
    );
    let mut frames = Vec::new();
    for _ in 0..2 {
        let mut line = String::new();
        let accept_deadline = Instant::now() + STUCK;
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    std::io::BufReader::new(stream)
                        .read_line(&mut line)
                        .unwrap();
                    frames.push(line);
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= accept_deadline {
                        let _ = child.kill();
                        let out = child.wait_with_output().unwrap();
                        panic!(
                            "inbox socket got only {} frames: stdout={} stderr={}",
                            frames.len(),
                            String::from_utf8_lossy(&out.stdout),
                            String::from_utf8_lossy(&out.stderr)
                        );
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => panic!("{error}"),
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    for (line, (kind, text)) in frames
        .iter()
        .zip([("notify", "inbox-ping"), ("broadcast", "inbox-broadcast")])
    {
        let frame: Value = serde_json::from_str(line).unwrap();
        assert_eq!(frame["type"], "user");
        assert_eq!(frame["message"]["role"], "user");
        let content = frame["message"]["content"].as_str().unwrap();
        assert!(content.contains("<peer-message"), "{content}");
        assert!(content.contains(text), "{content}");
        assert!(content.contains(&format!("type=\"{kind}\"")), "{content}");
    }
}

impl Sandbox {
    fn failed_inbox_command(&self) -> Command {
        let mut command = self.command();
        command.stderr(fs::File::create(self.root.join("failed-inbox.log")).unwrap());
        command
    }

    fn wait_for_inbox_failure(&self) {
        let log = self.root.join("failed-inbox.log");
        let deadline = Instant::now() + STUCK;
        loop {
            let text = fs::read_to_string(&log).unwrap();
            if text.contains("inbox inject failed (1)") {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "expected a failed inbox injection: {text}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn hook_ws_retries_failed_claude_inbox_inject_in_order() {
    use std::io::BufRead;
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    register_drain_peer(&sandbox, "claude-code");
    register_boss(&sandbox);
    let sock = inbox_name(sandbox.root.join("ai.s"));
    let dead = dead_inbox(&sock);
    let mut child = sandbox
        .failed_inbox_command()
        .args(["hook", "ws", "--peer-id", worker])
        .env("CLAUDE_CODE_MESSAGING_SOCKET", &sock)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + STUCK;
    let mut online = false;
    while Instant::now() < deadline {
        let peers = sandbox.json(&["peer", "list"], None);
        if peers
            .as_array()
            .unwrap()
            .iter()
            .any(|peer| peer["peer_id"] == worker && peer["status"] == "online")
        {
            online = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !online {
        let _ = child.kill();
        let out = child.wait_with_output().unwrap();
        panic!(
            "hook ws never connected: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(
        sandbox.json(
            &["peer", "notify", worker, "c-fail-n", "--from-peer", "boss"],
            None
        )["ok"],
        true
    );
    let opened = sandbox.json(
        &["peer", "ask", worker, "c-fail-a", "--from-peer", "boss"],
        None,
    );
    let cid = opened["correlation_id"].as_str().unwrap().to_string();
    sandbox.wait_for_inbox_failure();
    let listener = swap_inbox(dead, &sock);
    assert_eq!(
        sandbox.json(
            &["peer", "notify", worker, "c-fail-c", "--from-peer", "boss"],
            None
        )["ok"],
        true
    );
    let mut contents = Vec::new();
    let accept_deadline = Instant::now() + STUCK;
    while contents.len() < 3 && Instant::now() < accept_deadline {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                let mut line = String::new();
                std::io::BufReader::new(stream)
                    .read_line(&mut line)
                    .unwrap();
                /* after a failed write the drainer asks who answers, on an empty connection */
                if line.is_empty() {
                    continue;
                }
                let frame: Value = serde_json::from_str(&line).unwrap();
                contents.push(
                    frame["message"]["content"]
                        .as_str()
                        .unwrap_or("")
                        .to_string(),
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("{error}"),
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(contents.len(), 3, "{contents:?}");
    assert!(contents[0].contains("c-fail-n"), "{contents:?}");
    assert!(contents[1].contains("c-fail-a"), "{contents:?}");
    assert!(contents[2].contains("c-fail-c"), "{contents:?}");
    let wait = sandbox.json(&["peer", "wait", &cid, "--timeout-seconds", "0"], None);
    assert_eq!(wait["open"], true);
}

#[test]
fn hook_session_same_session_id_does_not_split_on_cwd_change() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let a = sandbox.root.join("proj-a");
    let b = sandbox.root.join("proj-b");
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    let payload_a = json!({"session_id": "same-sess", "cwd": a, "hook_event_name": "SessionStart"});
    sandbox.json(
        &["hook", "session", "--backend", "claude-code"],
        Some(payload_a),
    );
    let payload_b = json!({"session_id": "same-sess", "cwd": b, "hook_event_name": "SessionStart"});
    sandbox.json(
        &["hook", "session", "--backend", "claude-code"],
        Some(payload_b),
    );
    let peers = sandbox.json(&["peer", "list"], None);
    let listed = peers.as_array().unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    let circle = listed[0]["circle"].as_str().unwrap();
    let again = sandbox.json(
        &["hook", "session", "--backend", "claude-code"],
        Some(json!({"session_id": "same-sess", "cwd": b})),
    );
    assert!(again["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .contains(listed[0]["peer_id"].as_str().unwrap()));
    let peers = sandbox.json(&["peer", "list"], None);
    assert_eq!(peers.as_array().unwrap().len(), 1);
    assert_eq!(peers[0]["circle"], circle);
}

#[test]
fn hook_ws_skips_closed_ask_when_draining_inbox() {
    use std::io::BufRead;
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    register_drain_peer(&sandbox, "claude-code");
    register_boss(&sandbox);
    let opened = sandbox.json(
        &["peer", "ask", worker, "already-done", "--from-peer", "boss"],
        None,
    );
    let cid = opened["correlation_id"].as_str().unwrap().to_string();
    assert_eq!(
        sandbox.json(&["peer", "ack", &cid, "--message", "done"], None)["ok"],
        true
    );
    let sock = inbox_name(sandbox.root.join("ai.s"));
    let listener = ClaudeListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut child = sandbox
        .command()
        .args(["hook", "ws", "--peer-id", worker])
        .env("CLAUDE_CODE_MESSAGING_SOCKET", &sock)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + STUCK;
    while Instant::now() < deadline {
        let peers = sandbox.json(&["peer", "list"], None);
        if peers
            .as_array()
            .unwrap()
            .iter()
            .any(|peer| peer["peer_id"] == worker && peer["status"] == "online")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        sandbox.json(&["peer", "notify", worker, "after-connect"], None)["ok"],
        true
    );
    let mut saw_closed = false;
    let mut saw_notify = false;
    let accept_deadline = Instant::now() + STUCK;
    while Instant::now() < accept_deadline && !saw_notify {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                let mut line = String::new();
                std::io::BufReader::new(stream)
                    .read_line(&mut line)
                    .unwrap();
                if line.contains("already-done") {
                    saw_closed = true;
                }
                if line.contains("after-connect") {
                    saw_notify = true;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("{error}"),
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    assert!(!saw_closed, "closed ask must not be injected");
    assert!(saw_notify, "later notify must still inject");
}

#[test]
fn hook_ws_replays_queued_inbound_once_after_hub_reconnect() {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{Arc, Mutex};
    use tokio_tungstenite::tungstenite::Message;
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    let cwd = sandbox.root.clone();
    let codex_home = sandbox.root.join("ac");
    let sock = codex_home
        .join("app-server-control")
        .join("app-server-control.sock");
    bind_session(&sandbox, "codex", worker, "th1");
    register_boss(&sandbox);
    let mut child = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", worker, "--backend", "codex"])
            .env("CODEX_HOME", &codex_home)
            .env("CODEX_THREAD_ID", "th1")
            .spawn()
            .unwrap(),
    ));
    let deadline = Instant::now() + STUCK;
    let mut online = false;
    while Instant::now() < deadline {
        let peers = sandbox.json(&["peer", "list"], None);
        if peers
            .as_array()
            .unwrap()
            .iter()
            .any(|peer| peer["peer_id"] == worker && peer["status"] == "online")
        {
            online = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !online {
        if let Some(row) = child.0.as_mut() {
            let _ = row.kill();
        }
        let out = child.0.take().unwrap().wait_with_output().unwrap();
        panic!(
            "hook ws never connected: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    for text in ["q0", "q1", "q2"] {
        assert_eq!(
            sandbox.json(
                &["peer", "notify", worker, text, "--from-peer", "boss"],
                None
            )["ok"],
            true
        );
    }
    let received = Arc::new(Mutex::new(Vec::<String>::new()));
    let server_received = received.clone();
    let stored = Arc::new(Mutex::new(Vec::new()));
    let server_cwd = cwd.clone();
    let server_sock = sock.clone();
    /* the guard joins the listener at the end of the test: dropping the sender breaks the
    accept loop and the join waits for it, so teardown is over before the sandbox goes */
    let (stop, mut shut) = tokio::sync::oneshot::channel::<()>();
    let thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            fs::create_dir_all(server_sock.parent().unwrap()).unwrap();
            let _ = fs::remove_file(&server_sock);
            let listener = AsyncCodexListener::bind(&server_sock).unwrap();
            loop {
                let accepted = tokio::select! {
                    _ = &mut shut => break,
                    accepted = listener.accept() => accepted,
                };
                let Ok((stream, _)) = accepted else {
                    continue;
                };
                let stored = stored.clone();
                let received = server_received.clone();
                let cwd = server_cwd.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let Ok(msg) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                        let id = msg.get("id").cloned();
                        let reply = match method {
                            "initialize" => json!({"id": id, "result": {}}),
                            "thread/loaded/list" => json!({"id": id, "result": {"data": ["th1"]}}),
                            "thread/read" => json!({
                                "id": id,
                                "result": {
                                    "thread": {
                                        "cwd": cwd,
                                        "ephemeral": false,
                                        "threadSource": "user",
                                        "recencyAt": 1,
                                        "status": {"type": "idle"},
                                        "historyMode": "paginated"
                                    }
                                }
                            }),
                            "thread/turns/list" => json!({"id":id, "result":{"data":[{"id":"t1","status":"completed"}],"nextCursor":null}}),
                            "thread/items/list" => {
                                let stored = stored.lock().unwrap();
                                let data = if msg["params"]["limit"] == 1 {
                                    stored.last().cloned().into_iter().collect()
                                } else {
                                    stored.clone()
                                };
                                json!({"id":id, "result":{"data": data, "nextCursor":null}})
                            },
                            "turn/start" | "turn/steer" => {
                                if let Some(body) =
                                    msg.pointer("/params/input/0/text").and_then(Value::as_str)
                                {
                                    received.lock().unwrap().push(body.to_string());
                                }
                                let client = &msg["params"]["clientUserMessageId"];
                                stored.lock().unwrap().push(json!({"turnId":"t1","item":{
                                    "id":client,"type":"userMessage","clientId":client
                                }}));
                                json!({"id": id, "result": {"turn": {"id": "t1"}}})
                            }
                            _ => continue,
                        };
                        let _ = ws.send(Message::Text(reply.to_string().into())).await;
                    }
                });
            }
        });
    });
    let _server = CaptureDriver {
        stop: Some(stop),
        thread: Some(thread),
    };
    let sock_deadline = Instant::now() + STUCK;
    while !sock.exists() {
        assert!(
            Instant::now() < sock_deadline,
            "fake App Server never bound {sock:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    if let Some(daemon) = sandbox.daemon.as_mut() {
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
    sandbox.daemon = None;
    sandbox.start();
    let deadline = Instant::now() + STUCK;
    let mut online = false;
    while Instant::now() < deadline {
        let peers = sandbox.json(&["peer", "list"], None);
        if peers
            .as_array()
            .unwrap()
            .iter()
            .any(|peer| peer["peer_id"] == worker && peer["status"] == "online")
        {
            online = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !online {
        child.stop();
        panic!("hook ws did not reconnect");
    }
    let deadline = Instant::now() + STUCK;
    loop {
        let got = received.lock().unwrap().clone();
        if got.len() >= 3 {
            child.stop();
            assert_eq!(
                got.len(),
                3,
                "reconnect must not duplicate queued inbound: {got:?}"
            );
            assert!(got[0].contains("q0"), "{got:?}");
            assert!(got[1].contains("q1"), "{got:?}");
            assert!(got[2].contains("q2"), "{got:?}");
            return;
        }
        if Instant::now() >= deadline {
            child.stop();
            panic!("inject side got {got:?}; queue must survive hub reconnect and flush once");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn hook_ws_retries_a_failed_claude_injection_after_a_drainer_restart() {
    use std::io::{BufRead, BufReader};
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    register_drain_peer(&sandbox, "claude-code");
    register_boss(&sandbox);
    /* a socket file with no listener: every injection attempt fails */
    let sock = inbox_name(sandbox.root.join("stale.s"));
    let dead = stale_inbox(&sock);
    let mut child = KillChild(Some(
        sandbox
            .failed_inbox_command()
            .args(["hook", "ws", "--peer-id", worker])
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &sock)
            .env("AMESH_WS_BEAT_SECS", "1")
            .spawn()
            .unwrap(),
    ));
    let deadline = Instant::now() + STUCK;
    while !peer_is_online(&sandbox, worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(peer_is_online(&sandbox, worker), "drainer connects");
    sandbox.json(
        &[
            "peer",
            "notify",
            worker,
            "claude-once",
            "--from-peer",
            "boss",
        ],
        None,
    );
    sandbox.wait_for_inbox_failure();
    child.stop();
    /* the record was never injected, so a restart with a live socket must deliver it once */
    let listener = swap_inbox(dead, &sock);
    let mut child = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", worker])
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &sock)
            .env("AMESH_WS_BEAT_SECS", "1")
            .spawn()
            .unwrap(),
    ));
    let deadline = Instant::now() + STUCK;
    let mut line = String::new();
    while Instant::now() < deadline {
        if let Ok((conn, _)) = listener.accept() {
            conn.set_nonblocking(false).unwrap();
            let mut reader = BufReader::new(conn);
            let _ = reader.read_line(&mut line);
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    child.stop();
    assert!(line.contains("claude-once"), "no injection arrived: {line}");
    std::thread::sleep(Duration::from_millis(1000));
    let mut second = 0;
    while let Ok((conn, _)) = listener.accept() {
        drop(conn);
        second += 1;
    }
    assert_eq!(second, 0, "the record must be delivered exactly once");
}

#[test]
fn hook_ws_retries_a_failed_codex_injection_after_a_drainer_restart() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    bind_session(&sandbox, "codex", worker, "th1");
    register_boss(&sandbox);
    /* an empty CODEX_HOME: the app server never comes up, so every injection fails */
    let codex_home = sandbox.root.join("no-app");
    fs::create_dir_all(&codex_home).unwrap();
    let mut child = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", worker, "--backend", "codex"])
            .env("CODEX_HOME", &codex_home)
            .env("CODEX_THREAD_ID", "th1")
            .spawn()
            .unwrap(),
    ));
    let deadline = Instant::now() + STUCK;
    while !peer_is_online(&sandbox, worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(peer_is_online(&sandbox, worker), "drainer connects");
    sandbox.json(
        &[
            "peer",
            "notify",
            worker,
            "codex-once",
            "--from-peer",
            "boss",
        ],
        None,
    );
    std::thread::sleep(Duration::from_millis(1500));
    child.stop();
    /* the record was never injected, so a restart with a live app server must deliver it once */
    let received = app_server_capture_threads(&codex_home, &["th1"], &[]);
    let mut child = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", worker, "--backend", "codex"])
            .env("CODEX_HOME", &codex_home)
            .env("CODEX_THREAD_ID", "th1")
            .spawn()
            .unwrap(),
    ));
    let got = received
        .recv_timeout(STUCK)
        .expect("no injection arrived; the record was lost with the dead drainer");
    std::thread::sleep(Duration::from_millis(1500));
    child.stop();
    assert!(
        received.try_recv().is_err(),
        "the record must be delivered exactly once"
    );
    assert!(turn_text(&got).contains("codex-once"), "{got}");
}

fn inbox_count(sandbox: &Sandbox, peer: &str) -> i64 {
    let db = rusqlite::Connection::open_with_flags(
        sandbox.root.join("state.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    db.busy_timeout(STUCK).unwrap();
    db.query_row(
        "SELECT count(*) FROM inbox WHERE peer_id = ?1",
        [peer],
        |row| row.get(0),
    )
    .unwrap()
}

fn start_codex_drainer(sandbox: &Sandbox, worker: &str, codex_home: &Path) -> KillChild {
    start_codex_drainer_beating(sandbox, worker, codex_home, "1")
}

fn start_codex_drainer_beating(
    sandbox: &Sandbox,
    worker: &str,
    codex_home: &Path,
    beat_secs: &str,
) -> KillChild {
    let deadline = Instant::now() + STUCK;
    while snapshot_row(sandbox, worker)["push"] == true {
        assert!(Instant::now() < deadline, "previous drainer disconnects");
        std::thread::sleep(Duration::from_millis(50));
    }
    let child = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", worker, "--backend", "codex"])
            .env("CODEX_HOME", codex_home)
            .env("CODEX_THREAD_ID", "th1")
            .env("AMESH_WS_BEAT_SECS", beat_secs)
            .spawn()
            .unwrap(),
    ));
    wait_for_push(sandbox, worker);
    child
}

#[test]
fn codex_drainer_delivers_direct_and_broadcast_inside_an_existing_turn() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    bind_session(&sandbox, "codex", worker, "th1");
    register_boss(&sandbox);
    sandbox.json(
        &[
            "peer",
            "notify",
            worker,
            "queued-direct",
            "--from-peer",
            "boss",
        ],
        None,
    );
    sandbox.json(
        &[
            "peer",
            "broadcast",
            "queued-broadcast",
            "--from-peer",
            "boss",
        ],
        None,
    );
    assert_eq!(inbox_count(&sandbox, worker), 2);
    let codex_home = sandbox.root.join("codex");
    let injected = app_server_capture_threads(&codex_home, &["th1"], &["+th1"]);
    let _drainer = start_codex_drainer(&sandbox, worker, &codex_home);
    for text in ["queued-direct", "queued-broadcast"] {
        let raw = injected
            .recv_timeout(STUCK)
            .unwrap_or_else(|_| panic!("{text} must enter the active turn"));
        let rpc: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(rpc["method"], "turn/steer");
        assert_eq!(rpc["params"]["expectedTurnId"], "user-turn");
        assert!(turn_text(&raw).contains(text), "{raw}");
    }
    let deadline = Instant::now() + STUCK;
    while inbox_count(&sandbox, worker) != 0 {
        assert!(
            Instant::now() < deadline,
            "both deliveries must be confirmed"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn codex_drainer_refreshes_a_rejected_turn_id_before_retrying() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    bind_session(&sandbox, "codex", worker, "th1");
    register_boss(&sandbox);
    let codex_home = sandbox.root.join("codex");
    let busy = Arc::new(std::sync::Mutex::new(Vec::new()));
    let injected = app_server_capture_with(&codex_home, &["th1"], busy.clone(), None, None);
    let _drainer = start_codex_drainer_beating(&sandbox, worker, &codex_home, "3600");
    let notify = |body| {
        sandbox.json(
            &["peer", "notify", worker, body, "--from-peer", "boss"],
            None,
        );
    };
    let next =
        || -> Value { serde_json::from_str(&injected.recv_timeout(STUCK).unwrap()).unwrap() };
    notify("start-on-idle");
    assert_eq!(next()["method"], "turn/start");
    *busy.lock().unwrap() = vec!["+th1".to_string()];
    notify("same-input-after-turn-change");
    let stale = next();
    assert_eq!(stale["method"], "turn/steer");
    assert_eq!(stale["params"]["expectedTurnId"], "turn-1");
    let retried = next();
    assert_eq!(retried["method"], "turn/steer");
    assert_eq!(retried["params"]["expectedTurnId"], "user-turn");
    assert_eq!(retried["params"]["input"], stale["params"]["input"]);
}

/* the beat is an hour away, so only the retry's own waits bring the tries. The gaps are taken
where the App Server receives each turn. The hub restarts after the fourth try, and the first
two tries the server sees after the stop come nine seconds or more apart: a reconnect that
started the waits over would bring them a second apart, however long the restart takes or the
test thread lags */
#[test]
fn hook_ws_retries_a_failing_injection_on_growing_waits_kept_across_a_hub_restart() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    bind_session(&sandbox, "codex", worker, "th1");
    register_boss(&sandbox);
    let codex_home = sandbox.root.join("codex");
    let starts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let attempts = app_server_capture_with(
        &codex_home,
        &["th1"],
        Arc::new(std::sync::Mutex::new(vec!["?th1".to_string()])),
        None,
        Some(starts.clone()),
    );
    let mut child = start_codex_drainer_beating(&sandbox, worker, &codex_home, "3600");
    sandbox.json(
        &[
            "peer",
            "notify",
            worker,
            "keeps-failing",
            "--from-peer",
            "boss",
        ],
        None,
    );
    for _ in 0..4 {
        attempts
            .recv_timeout(STUCK)
            .expect("the drainer tries the injection");
    }
    if let Some(daemon) = sandbox.daemon.as_mut() {
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
    sandbox.daemon = None;
    /* a slow test thread can find tries from before the stop still queued */
    let stopped = Instant::now();
    sandbox.start();
    let after = loop {
        attempts
            .recv_timeout(STUCK)
            .expect("the drainer tries again after the restart");
        let after: Vec<Instant> = starts
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|at| *at > stopped)
            .collect();
        if after.len() >= 2 {
            break after;
        }
    };
    child.stop();
    let at = starts.lock().unwrap().clone();
    let gaps: Vec<Duration> = at[..4].windows(2).map(|pair| pair[1] - pair[0]).collect();
    for (gap, wait) in gaps.iter().zip([1, 3, 5]) {
        assert!(
            *gap >= Duration::from_secs(wait),
            "each try comes its wait after the last: {gaps:?}"
        );
    }
    let reconnected = after[1] - after[0];
    assert!(
        reconnected >= Duration::from_secs(9),
        "the hub reconnect did not start the waits over: {reconnected:?} after {gaps:?}"
    );
    assert_eq!(
        inbox_count(&sandbox, worker),
        1,
        "the hub still holds the record"
    );
}

/* a drainer that meets a thread taking no direct input lets go of the hub socket, leaves
the record with the hub, stays up while the name is that thread's, and steps aside once the
name moves to another session so a drainer can start for the new owner */
fn assert_parks(mark: &str, turns: usize) {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    bind_session(&sandbox, "codex", worker, "th1");
    register_boss(&sandbox);
    let codex_home = sandbox.root.join("codex");
    let attempts = app_server_capture_threads(&codex_home, &["th1"], &[&format!("{mark}th1")]);
    let mut child = start_codex_drainer(&sandbox, worker, &codex_home);
    sandbox.json(
        &[
            "peer",
            "notify",
            worker,
            "for-a-sub-agent",
            "--from-peer",
            "boss",
        ],
        None,
    );
    let deadline = Instant::now() + STUCK;
    while peer_is_online(&sandbox, worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let detached = !peer_is_online(&sandbox, worker);
    std::thread::sleep(Duration::from_millis(1500));
    let parked = child.0.as_mut().unwrap().try_wait().unwrap().is_none();
    let started = attempts.try_iter().count();
    let held = inbox_count(&sandbox, worker);
    bind_session(&sandbox, "codex", worker, "th2");
    let deadline = Instant::now() + STUCK;
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let released = child.0.as_mut().unwrap().try_wait().unwrap().is_some();
    child.stop();
    assert!(detached, "the drainer lets go of the socket");
    assert_eq!(
        started, turns,
        "turns started on a thread that takes no direct input"
    );
    assert!(
        parked,
        "the drainer stays up so its MCP proxy does not respawn it"
    );
    assert_eq!(held, 1, "the hub keeps the record for the hook");
    assert!(
        released,
        "the drainer steps aside once the name moves to another session"
    );
}

#[test]
fn hook_ws_parks_on_a_thread_reported_as_taking_no_direct_input() {
    assert_parks("-", 0);
}

#[test]
fn hook_ws_parks_on_a_refused_turn_without_the_capability_field() {
    assert_parks("=", 1);
}

/* the refusal arrives after the name has already moved to th2: the drainer parks for the
session it was serving, so it steps aside at once and does not hold the name against th2 */
#[test]
fn a_refusal_that_lands_after_the_name_moved_does_not_hold_the_new_owner() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    bind_session(&sandbox, "codex", worker, "th1");
    register_boss(&sandbox);
    let codex_home = sandbox.root.join("codex");
    let marks = Arc::new(std::sync::Mutex::new(vec![
        "=th1".to_string(),
        "^th1".to_string(),
    ]));
    let attempts = app_server_capture_with(&codex_home, &["th1", "th2"], marks.clone(), None, None);
    let mut child = start_codex_drainer(&sandbox, worker, &codex_home);
    sandbox.json(
        &[
            "peer",
            "notify",
            worker,
            "held-refusal",
            "--from-peer",
            "boss",
        ],
        None,
    );
    attempts
        .recv_timeout(STUCK)
        .expect("the turn reaches the app server and is held there");
    bind_session(&sandbox, "codex", worker, "th2");
    marks.lock().unwrap().retain(|mark| mark != "^th1");
    let deadline = Instant::now() + STUCK;
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let released = child.0.as_mut().unwrap().try_wait().unwrap().is_some();
    child.stop();
    assert!(
        released,
        "a drainer refused for th1 steps aside once th2 holds the name"
    );
}

/* the shell stands in for the MCP proxy: it starts the drainer, names it and lives until its
stdin closes. A parked drainer ends once that process is gone, whether it died after the
drainer parked or before */
fn assert_park_ends_with_parent(parent_dies_first: bool) {
    use std::io::BufRead;
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    bind_session(&sandbox, "codex", worker, "th1");
    register_boss(&sandbox);
    let codex_home = sandbox.root.join("codex");
    let _attempts = app_server_capture_threads(&codex_home, &["th1"], &["-th1"]);
    #[cfg(unix)]
    let mut parent = {
        let mut command = sandbox.command_for(Path::new("/bin/sh"));
        command.args([
            "-c",
            "\"$0\" hook ws --peer-id \"$1\" --backend codex >/dev/null 2>&1 & echo $!; read _",
            sandbox.amesh().to_str().unwrap(),
            worker,
        ]);
        command
    };
    #[cfg(windows)]
    let mut parent = {
        let helper = sandbox.root.join("parent.exe");
        build_fixture(&helper, "park_parent");
        let mut command = sandbox.command_for(&helper);
        command.arg(sandbox.amesh()).arg(worker);
        command
    };
    let mut shell = parent
        .env("CODEX_HOME", &codex_home)
        .env("CODEX_THREAD_ID", "th1")
        .env("AMESH_WS_BEAT_SECS", "1")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufReader::new(shell.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let drainer = line.trim().to_string();
    /* by its command line, so a pid the system reused for something else never counts */
    #[cfg(unix)]
    let drains = format!("hook ws --peer-id {worker}");
    #[cfg(unix)]
    let alive = |pid: &str| {
        Command::new("ps")
            .args(["-o", "command=", "-p", pid])
            .output()
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains(&drains))
    };
    #[cfg(windows)]
    let alive = |pid: &str| hook_ws_pid(worker).as_deref() == Some(pid);
    let deadline = Instant::now() + STUCK;
    while !peer_is_online(&sandbox, worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let park = || {
        sandbox.json(
            &["peer", "notify", worker, "orphaned", "--from-peer", "boss"],
            None,
        );
        let deadline = Instant::now() + STUCK;
        while peer_is_online(&sandbox, worker) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        (!peer_is_online(&sandbox, worker), alive(&drainer))
    };
    let before = (!parent_dies_first).then(park);
    /* closes its stdin first */
    let _ = shell.wait();
    let (detached, parked) = before.unwrap_or_else(park);
    let deadline = Instant::now() + STUCK;
    while alive(&drainer) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    let ended = !alive(&drainer);
    /* Windows Sandbox Drop owns and reaps the child image */
    #[cfg(unix)]
    if alive(&drainer) {
        let _ = Command::new("kill").args(["-KILL", &drainer]).status();
    }
    assert!(detached, "the drainer lets go of the socket");
    if !parent_dies_first {
        assert!(parked, "the drainer parks while its parent lives");
    }
    assert!(
        ended,
        "a parked drainer ends once the process that started it is gone"
    );
}

#[test]
fn a_parked_drainer_ends_with_the_process_that_started_it() {
    assert_park_ends_with_parent(false);
}

#[test]
fn a_drainer_whose_parent_died_ends_once_it_parks() {
    assert_park_ends_with_parent(true);
}

/* the spawner names itself and is gone before the drainer even runs: pid 1 stands for a
spawner that is not the drainer's parent when it parks */
#[test]
fn a_drainer_whose_spawner_died_before_it_ran_ends_once_it_parks() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    bind_session(&sandbox, "codex", worker, "th1");
    register_boss(&sandbox);
    let codex_home = sandbox.root.join("codex");
    let _attempts = app_server_capture_threads(&codex_home, &["th1"], &["-th1"]);
    let mut child = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", worker, "--backend", "codex"])
            .env("CODEX_HOME", &codex_home)
            .env("CODEX_THREAD_ID", "th1")
            .env("AMESH_WS_BEAT_SECS", "1")
            .env("AMESH_DRAINER_PARENT", "1")
            .spawn()
            .unwrap(),
    ));
    let deadline = Instant::now() + STUCK;
    while !peer_is_online(&sandbox, worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    sandbox.json(
        &[
            "peer",
            "notify",
            worker,
            "spawner-gone",
            "--from-peer",
            "boss",
        ],
        None,
    );
    let deadline = Instant::now() + STUCK;
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let ended = child.0.as_mut().unwrap().try_wait().unwrap().is_some();
    child.stop();
    assert!(ended, "a drainer whose spawner is gone ends once it parks");
}

#[test]
fn a_parked_drainer_outlives_the_pruning_of_its_row() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    bind_session(&sandbox, "codex", worker, "th1");
    register_boss(&sandbox);
    let codex_home = sandbox.root.join("codex");
    let _attempts = app_server_capture_threads(&codex_home, &["th1"], &["-th1"]);
    let mut child = start_codex_drainer(&sandbox, worker, &codex_home);
    sandbox.json(
        &[
            "peer",
            "notify",
            worker,
            "pruned-later",
            "--from-peer",
            "boss",
        ],
        None,
    );
    let deadline = Instant::now() + STUCK;
    while peer_is_online(&sandbox, worker) {
        assert!(Instant::now() < deadline, "the drainer parks");
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut hub = sandbox.daemon.take().unwrap();
    hub.kill().unwrap();
    hub.wait().unwrap();
    sandbox.start_with(&[("AMESH_PEER_ONLINE_SECS", "1")]);
    let listed = |sandbox: &Sandbox| {
        sandbox
            .json(&["peer", "list"], None)
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["peer_id"] == worker))
    };
    let deadline = Instant::now() + STUCK;
    while listed(&sandbox) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    let pruned = !listed(&sandbox);
    std::thread::sleep(Duration::from_secs(3));
    let parked = child.0.as_mut().unwrap().try_wait().unwrap().is_none();
    child.stop();
    assert!(pruned, "the hub prunes the row of a peer gone offline");
    assert!(
        parked,
        "a pruned row leaves the drainer parked, so no unbound drainer takes the name"
    );
}

#[test]
fn a_drainer_names_the_build_the_hub_runs() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    bind_session(&sandbox, "codex", worker, "th1");
    let codex_home = sandbox.root.join("codex");
    let _attempts = app_server_capture_threads(&codex_home, &["th1"], &[]);
    let mut child = start_codex_drainer(&sandbox, worker, &codex_home);
    /* the binding puts the row online before the drainer's socket lands */
    let deadline = Instant::now() + STUCK;
    let mut row = snapshot_row(&sandbox, worker);
    while row["push"] != true && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        row = snapshot_row(&sandbox, worker);
    }
    child.stop();
    assert!(
        row["build"].is_string(),
        "the drainer names its build: {row}"
    );
    assert_eq!(row["stale"], false, "it runs the file the hub runs: {row}");
}

#[test]
fn hook_ws_keeps_a_failed_injection_owed_and_replays_it_once() {
    use std::io::{BufRead, BufReader};
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    register_drain_peer(&sandbox, "claude-code");
    register_boss(&sandbox);
    let sock = inbox_name(sandbox.root.join("stale2.s"));
    let dead = stale_inbox(&sock);
    let mut child = KillChild(Some(
        sandbox
            .failed_inbox_command()
            .args(["hook", "ws", "--peer-id", worker])
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &sock)
            .env("AMESH_WS_BEAT_SECS", "1")
            .spawn()
            .unwrap(),
    ));
    let deadline = Instant::now() + STUCK;
    while !peer_is_online(&sandbox, worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    sandbox.json(
        &["peer", "notify", worker, "owed-once", "--from-peer", "boss"],
        None,
    );
    sandbox.wait_for_inbox_failure();
    /* an injection that has not succeeded must leave the record owed: the hub still holds it */
    let db = rusqlite::Connection::open_with_flags(
        sandbox.root.join("state.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    db.busy_timeout(STUCK).unwrap();
    let owed: i64 = db
        .query_row(
            "SELECT count(*) FROM inbox WHERE peer_id = ?1",
            [worker],
            |row| row.get(0),
        )
        .unwrap();
    drop(db);
    assert_eq!(
        owed, 1,
        "the failed record must stay owed in the hub: {owed:?}"
    );
    /* the hub restart replays the still-queued id; it must not enqueue a second copy */
    if let Some(daemon) = sandbox.daemon.as_mut() {
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
    sandbox.start();
    let deadline = Instant::now() + STUCK;
    while !peer_is_online(&sandbox, worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let listener = swap_inbox(dead, &sock);
    let deadline = Instant::now() + STUCK;
    let mut lines = Vec::new();
    while Instant::now() < deadline {
        if let Ok((conn, _)) = listener.accept() {
            conn.set_nonblocking(false).unwrap();
            let reader = BufReader::new(conn);
            for line in reader.lines() {
                lines.push(line.unwrap());
            }
            /* after a failed write the drainer asks who answers, on an empty connection */
            if !lines.is_empty() {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    child.stop();
    assert_eq!(lines.len(), 1, "exactly one injection: {lines:?}");
    assert!(lines[0].contains("owed-once"), "{lines:?}");
}

#[test]
fn hook_ws_backs_off_when_the_socket_closes_before_the_greeting() {
    let sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    /* a hub that completes the upgrade and hangs up before naming the session */
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (sender, attempts) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for _ in 0..4 {
            let _socket = loop {
                let (stream, _) = listener.accept().unwrap();
                if let Ok(socket) = tokio_tungstenite::tungstenite::accept(stream) {
                    break socket;
                }
            };
            let _ = sender.send(Instant::now());
        }
    });
    let _child = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", worker, "--backend", "codex"])
            .env("AMESH_BIND", format!("127.0.0.1:{port}"))
            .env("AMESH_WS_RETRY_SECS", "8")
            .env("CODEX_HOME", sandbox.root.join("no-app-server"))
            .spawn()
            .unwrap(),
    ));
    let attempts: Vec<Instant> = (0..4)
        .map(|_| {
            attempts
                .recv_timeout(STUCK)
                .expect("an ungreeted close is transient, so the drainer keeps retrying")
        })
        .collect();
    let waits: Vec<_> = attempts.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert!(
        waits
            .iter()
            .zip([1, 2, 4])
            .all(|(wait, secs)| *wait >= Duration::from_secs(secs)),
        "the waits grow instead of repeating every second: {waits:?}"
    );
}

#[test]
fn hook_ws_survives_a_hub_outage_past_the_old_give_up_window() {
    use std::io::{BufRead, BufReader};
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    register_drain_peer(&sandbox, "claude-code");
    register_boss(&sandbox);
    let sock = claude_socket_path(&sandbox);
    let listener = live_inbox(&sock);
    let mut child = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", worker])
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &sock)
            /* with the beat and the patience a user's drainer has */
            .env_remove("AMESH_WS_BEAT_SECS")
            .env_remove("AMESH_UNREACHABLE_HUB_SECS")
            .spawn()
            .unwrap(),
    ));
    let deadline = Instant::now() + STUCK;
    while !peer_is_online(&sandbox, worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(peer_is_online(&sandbox, worker), "drainer connects");
    let down = Instant::now();
    if let Some(daemon) = sandbox.daemon.as_mut() {
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
    /* three seconds is past the sandbox's two second retry window: the old drainer exited */
    std::thread::sleep(Duration::from_secs(3));
    let alive = child.0.as_mut().unwrap().try_wait().unwrap().is_none();
    assert!(
        alive,
        "the drainer must keep retrying a transient hub outage"
    );
    sandbox.start();
    sandbox.json(
        &[
            "peer",
            "notify",
            worker,
            "after-outage",
            "--from-peer",
            "boss",
        ],
        None,
    );
    let deadline = Instant::now() + STUCK;
    let mut line = String::new();
    let patience = Duration::from_secs(30);
    while line.is_empty() && Instant::now() < deadline {
        if let Ok((conn, _)) = listener.accept() {
            conn.set_nonblocking(false).unwrap();
            let mut reader = BufReader::new(conn);
            let _ = reader.read_line(&mut line);
            assert!(
                !line.is_empty() || down.elapsed() >= patience,
                "a hub gone for a moment makes no drainer ask whether the inbox is still read"
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    child.stop();
    assert!(
        line.contains("after-outage"),
        "the drainer delivers after the outage: {line}"
    );
}

#[test]
fn bridge_reconnects_and_delivers_an_unacknowledged_frame_once() {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{Arc, Mutex};
    use tokio_tungstenite::tungstenite::Message;
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    register_boss(&sandbox);
    let codex_home = sandbox.root.join("bc");
    let sock = codex_home
        .join("app-server-control")
        .join("app-server-control.sock");
    let received = Arc::new(Mutex::new(Vec::<String>::new()));
    let server_received = received.clone();
    let stored = Arc::new(Mutex::new(Vec::new()));
    let cwd = sandbox.root.clone();
    let server_sock = sock.clone();
    /* the guard joins the listener at the end of the test: dropping the sender breaks the
    accept loop and the join waits for it, so teardown is over before the sandbox goes */
    let (stop, mut shut) = tokio::sync::oneshot::channel::<()>();
    let thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            fs::create_dir_all(server_sock.parent().unwrap()).unwrap();
            let listener = AsyncCodexListener::bind(&server_sock).unwrap();
            loop {
                let accepted = tokio::select! {
                    _ = &mut shut => break,
                    accepted = listener.accept() => accepted,
                };
                let Ok((stream, _)) = accepted else {
                    continue;
                };
                let stored = stored.clone();
                let received = server_received.clone();
                let cwd = cwd.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let Ok(msg) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                        let id = msg.get("id").cloned();
                        let reply = match method {
                            "initialize" => json!({"id": id, "result": {}}),
                            "thread/loaded/list" => json!({"id": id, "result": {"data": ["th1"]}}),
                            "thread/read" => json!({"id": id, "result": {"thread": {
                                "cwd": cwd, "ephemeral": false, "threadSource": "user",
                                "recencyAt": 1, "status": {"type": "idle"}, "historyMode": "paginated"}}}),
                            "thread/turns/list" => json!({"id":id, "result":{"data":[{"id":"t1","status":"completed"}],"nextCursor":null}}),
                            "thread/items/list" => {
                                let stored = stored.lock().unwrap();
                                let data = if msg["params"]["limit"] == 1 {
                                    stored.last().cloned().into_iter().collect()
                                } else {
                                    stored.clone()
                                };
                                json!({"id":id, "result":{"data": data, "nextCursor":null}})
                            },
                            "turn/start" | "turn/steer" => {
                                if let Some(body) =
                                    msg.pointer("/params/input/0/text").and_then(Value::as_str)
                                {
                                    received.lock().unwrap().push(body.to_string());
                                }
                                /* the reply is late, so the hub dies before the bridge can ack */
                                tokio::time::sleep(Duration::from_millis(1200)).await;
                                let client = &msg["params"]["clientUserMessageId"];
                                stored.lock().unwrap().push(json!({"turnId":"t1","item":{
                                    "id":client,"type":"userMessage","clientId":client
                                }}));
                                json!({"id": id, "result": {"turn": {"id": "t1"}}})
                            }
                            _ => continue,
                        };
                        let _ = ws.send(Message::Text(reply.to_string().into())).await;
                    }
                });
            }
        });
    });
    let _server = CaptureDriver {
        stop: Some(stop),
        thread: Some(thread),
    };
    let mut child = KillChild(Some(
        sandbox
            .command()
            .args(["bridge", "--peer-id", worker, "--thread-id", "th1"])
            .env("CODEX_HOME", &codex_home)
            .spawn()
            .unwrap(),
    ));
    let deadline = Instant::now() + STUCK;
    while !peer_is_online(&sandbox, worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(peer_is_online(&sandbox, worker), "bridge connects");
    sandbox.json(
        &[
            "peer",
            "notify",
            worker,
            "bridge-once",
            "--from-peer",
            "boss",
        ],
        None,
    );
    /* the turn/start has reached the app server but its reply, and so the ack, is pending */
    let deadline = Instant::now() + STUCK;
    while received.lock().unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !received.lock().unwrap().is_empty(),
        "the frame reached the app server"
    );
    if let Some(daemon) = sandbox.daemon.as_mut() {
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
    sandbox.start();
    /* a live bridge proves itself by taking a new frame; the first one must not repeat */
    let deadline = Instant::now() + STUCK;
    while !peer_is_online(&sandbox, worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        peer_is_online(&sandbox, worker),
        "the bridge reconnects after the hub restart"
    );
    sandbox.json(
        &[
            "peer",
            "notify",
            worker,
            "bridge-second",
            "--from-peer",
            "boss",
        ],
        None,
    );
    let deadline = Instant::now() + STUCK;
    while received.lock().unwrap().len() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(1500));
    child.stop();
    let got = received.lock().unwrap().clone();
    assert_eq!(
        got.len(),
        2,
        "the unacknowledged frame once, then the new one: {got:?}"
    );
    assert!(got[0].contains("bridge-once"), "{got:?}");
    assert!(got[1].contains("bridge-second"), "{got:?}");
}

#[test]
fn gc_defaults_to_dry_run_and_apply_deletes_cli_leftovers() {
    let sandbox = Sandbox::new();
    let amesh = sandbox.root.join(".amesh");
    fs::create_dir_all(&amesh).unwrap();
    let leftover = amesh.join("hook-ws-amesh-cli-dead-claude-code.inbox");
    fs::write(&leftover, "sock\n1\n").unwrap();
    let pidfile = amesh.join("ws-ghost.pid");
    fs::write(&pidfile, "9999999\n").unwrap();
    let keep_peer = sandbox.id("keep");
    let keep = amesh.join(format!("hook-ws-{keep_peer}.inbox"));
    fs::write(&keep, "sock\n1\n").unwrap();
    let home = sandbox.root.to_str().unwrap();
    let listed = sandbox.json(&["gc", "--home", home], None);
    assert_eq!(listed["dry_run"], true);
    assert_eq!(listed["state"], "not run with --home");
    assert_eq!(listed["apply"], false);
    assert!(leftover.exists());
    assert!(keep.exists());
    let applied = sandbox.json(&["gc", "--home", home, "--apply", "true"], None);
    assert_eq!(applied["apply"], true);
    assert!(
        !leftover.exists(),
        "amesh-cli leftover must be removed on apply"
    );
    assert!(
        !pidfile.exists(),
        "confirmed-dead pid file must be removed on apply"
    );
    assert!(
        keep.exists(),
        "production peer stamp must stay when daemon is not this home"
    );
}

fn hook_receipt_probe(kind: &str, inbox: &str) -> (Vec<Value>, usize) {
    use axum::{
        extract::{ws::Message, State, WebSocketUpgrade},
        routing::{get, post},
        Router,
    };
    let sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    let socket_path = inbox_name(sandbox.root.join("ar.sock"));
    let _dead = (inbox == "refused").then(|| dead_inbox(&socket_path));
    /* "live" binds the claude inbox before the drainer starts: the claude path only writes
    (an optional auth line and the user frame, never a read), so a queued connection is a
    delivery attempt. The queue is drained after the drainer exits, so a slow accept cannot
    hide a write that already happened */
    let live_listener = if inbox == "live" {
        let listener = ClaudeListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        Some(listener)
    } else {
        None
    };
    let frame = if kind == "invalid" {
        "{invalid".to_string()
    } else {
        json!({"type":kind,"id":"delivery-1","text":"payload","correlation_id":"closed"})
            .to_string()
    };
    let app_home = sandbox.root.join("ap");
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let (heard, initialized) = tokio::sync::oneshot::channel();
        let app_task = if inbox.starts_with("app-") {
            use futures_util::{SinkExt, StreamExt};
            use tokio_tungstenite::tungstenite::Message as AppMessage;
            let path = app_home.join("app-server-control/app-server-control.sock");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let listener = AsyncCodexListener::bind(path).unwrap();
            let mode = inbox.to_string();
            let started = Instant::now();
            Some(tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let Some(Ok(AppMessage::Text(raw))) = ws.next().await else {
                    panic!("missing initialize");
                };
                let request: Value = serde_json::from_str(&raw).unwrap();
                assert_eq!(request["method"], "initialize");
                let _ = heard.send(());
                if mode == "app-close" {
                    ws.close(None).await.unwrap();
                } else if mode == "app-stall" {
                    while let Some(Ok(_)) = ws.next().await {}
                    /* a slow test sees the drainer give up, which must not come at once */
                    assert!(started.elapsed() >= QUIET, "hung up on a stalled App Server");
                    std::future::pending::<()>().await;
                } else if mode == "app-ping" {
                    ws.send(AppMessage::Ping(vec![1].into())).await.unwrap();
                    ws.send(AppMessage::Text(
                        json!({"id":request["id"],"result":{}}).to_string().into(),
                    ))
                    .await
                    .unwrap();
                    let mut listed = false;
                    while let Some(Ok(frame)) = ws.next().await {
                        if let AppMessage::Text(raw) = frame {
                            let request: Value = serde_json::from_str(&raw).unwrap();
                            if request["method"] == "thread/loaded/list" {
                                listed = true;
                                ws.send(AppMessage::Text(
                                    json!({"id":request["id"],"result":{"data":[]}})
                                        .to_string()
                                        .into(),
                                ))
                                .await
                                .unwrap();
                                break;
                            }
                        }
                    }
                    assert!(
                        listed,
                        "control frames must not interrupt RPC initialization"
                    );
                }
            }))
        } else {
            None
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<Value>>();
        let receipts = usize::from(inbox == "live");
        /* an occupied Windows pipe refuses an injection only after WaitNamedPipe times out */
        let quiet = if inbox == "refused" { QUIET * 2 } else { QUIET };
        let app = Router::new()
            .route(
                "/peers",
                post(move |_: WholeRequest| async move { axum::Json(json!({"peer_id":worker})) }).get(
                    move || async move {
                        axum::Json(json!([{"peer_id":worker,"session_id":"fixture-thread"}]))
                    },
                ),
            )
            .route(
                "/asks/closed/wait",
                /* a look that would wait for the ask to close finds it open */
                post(|axum::Json(look): axum::Json<Value>| async move {
                    axum::Json(json!({"open": look["timeout_seconds"] != 0}))
                }),
            )
            .route(
                "/ws",
                get(
                    move |ws: WebSocketUpgrade,
                     State((tx, frame)): State<(
                        tokio::sync::mpsc::UnboundedSender<Vec<Value>>,
                        String,
                    )>| async move {
                        ws.on_upgrade(move |mut socket| async move {
                            let mut seen = Vec::new();
                            if let Some(Ok(Message::Text(raw))) = socket.recv().await {
                                seen.push(serde_json::from_str(&raw).unwrap());
                            }
                            let greeting = json!({"type":"connected","peer_id":worker,"session_id":"fixture-thread"});
                            let _ = socket.send(Message::Text(greeting.to_string().into())).await;
                            let _ = socket.send(Message::Text(frame.into())).await;
                            loop {
                                let limit = if seen.len() <= receipts { STUCK } else { quiet };
                                let Ok(Some(Ok(Message::Text(raw)))) =
                                    tokio::time::timeout(limit, socket.recv()).await
                                else {
                                    break;
                                };
                                let value: Value = serde_json::from_str(&raw).unwrap();
                                if value["type"] == "recv" {
                                    seen.push(value);
                                }
                            }
                            let _ = tx.send(seen);
                        })
                    },
                ),
            )
            .with_state((tx, frame));
        let listener = tokio::net::TcpListener::bind(&sandbox.bind).await.unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut cmd = if inbox == "refused" { sandbox.failed_inbox_command() } else { sandbox.command() };
        /* the socket cases exercise the claude-code drainer and the rest exercise the codex
        one; the backend, not the inherited environment, now picks the transport */
        let backend = if matches!(inbox, "refused" | "gone" | "live") {
            "claude-code"
        } else {
            "codex"
        };
        cmd.args(["hook", "ws", "--peer-id", worker, "--backend", backend])
            .env("CODEX_HOME", sandbox.root.join("missing-codex"));
        if matches!(inbox, "refused" | "gone" | "live") {
            cmd.env("CLAUDE_CODE_MESSAGING_SOCKET", &socket_path);
        }
        if app_task.is_some() {
            cmd.env("CODEX_HOME", &app_home);
        }
        let mut child = cmd.spawn().unwrap();
        if inbox == "refused" {
            sandbox.wait_for_inbox_failure();
        }
        /* longer than the hub above waits, so what is missing shows */
        let received = tokio::time::timeout(STUCK * 2, rx.recv()).await;
        if kind == "invalid" {
            /* a bad frame is skipped, not fatal: the drainer must still be running */
            std::thread::sleep(Duration::from_millis(500));
            assert!(
                child.try_wait().unwrap().is_none(),
                "a bad frame must not end the drainer"
            );
        }
        let mut app_timeout = false;
        let mut asked = false;
        let app_result = if let Some(task) = app_task {
            let abort = task.abort_handle();
            /* a drainer that never comes is not one that waits for an answer */
            asked = matches!(tokio::time::timeout(STUCK, initialized).await, Ok(Ok(())));
            let limit = if inbox == "app-stall" { QUIET } else { STUCK };
            match tokio::time::timeout(limit, task).await {
                Ok(result) => result,
                Err(_) => {
                    abort.abort();
                    app_timeout = true;
                    Ok(())
                }
            }
        } else {
            Ok(())
        };
        let _ = child.kill();
        let waited = child.wait();
        server.abort();
        waited.expect("hook child.wait failed");
        let frames = received.expect("hook did not connect").unwrap();
        if app_timeout {
            assert!(asked, "the drainer never asked the App Server");
            panic!("app_task timed out during App Server stall; child reaped");
        }
        if let Err(error) = app_result {
            if !error.is_cancelled() {
                panic!("app_task: {error}");
            }
        }
        let delivered = match live_listener {
            Some(listener) => drain_inbox_connections(&listener),
            None => 0,
        };
        (frames, delivered)
    })
}

#[test]
fn hook_ws_negotiates_receipts() {
    assert_eq!(hook_receipt_probe("notify", "").0[0]["recv"], true);
}

#[test]
fn hook_ws_receipts_accepted_fifo() {
    let (frames, delivered) = hook_receipt_probe("notify", "live");
    assert_eq!(&frames[1..], &[json!({"type":"recv","id":"delivery-1"})]);
    assert_eq!(
        delivered, 1,
        "the record reached the inbox before the receipt"
    );
}

#[test]
fn hook_ws_receipts_closed_ask() {
    /* a closed ask is acknowledged to the hub but never written to the claude inbox */
    let (frames, delivered) = hook_receipt_probe("ask", "live");
    assert_eq!(&frames[1..], &[json!({"type":"recv","id":"delivery-1"})]);
    assert_eq!(delivered, 0, "a closed ask must not reach the inbox");
}

#[test]
fn hook_ws_receipts_claude_retry_fifo() {
    let frames = hook_receipt_probe("notify", "refused").0;
    assert_eq!(
        frames.len(),
        1,
        "a refused inbox must leave the record owed, not acknowledged"
    );
}

#[test]
fn hook_ws_receipts_skip_gone_socket() {
    assert_eq!(hook_receipt_probe("notify", "gone").0.len(), 1);
}

#[test]
fn hook_ws_receipts_skip_invalid_frame() {
    assert_eq!(hook_receipt_probe("invalid", "").0.len(), 1);
}

#[test]
fn gc_conservative_requires_cli_prefix() {
    let sandbox = Sandbox::new();
    let dir = sandbox.root.join(".amesh");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("hook-ws-project-amesh-cli-important.inbox");
    fs::write(&file, "socket").unwrap();
    sandbox.json(
        &[
            "gc",
            "--home",
            sandbox.root.to_str().unwrap(),
            "--apply",
            "true",
        ],
        None,
    );
    assert!(
        file.exists(),
        "only the amesh-cli- prefix is eligible without this daemon"
    );
}

#[test]
fn gc_reports_peer_probe_side_effect() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let output = sandbox.json(&["gc"], None);
    assert_eq!(output["peers_probed"], true);
    assert!(output["state"]["jobs"].is_array(), "{output}");
    assert!(output["note"]
        .as_str()
        .unwrap_or_default()
        .contains("prune"));
}

type ConnState = (
    Arc<std::sync::Mutex<std::collections::VecDeque<(Vec<Value>, Duration)>>>,
    tokio::sync::mpsc::UnboundedSender<(Vec<String>, tokio::sync::oneshot::Sender<()>)>,
);

/* `expected` messages must reach the inbox; what comes on top of them is returned as well */
fn hook_dedupe_probe(
    rounds: Vec<Vec<Value>>,
    queued_first: bool,
    expected: usize,
) -> (Vec<String>, Vec<String>) {
    use axum::{
        extract::{ws::Message, State, WebSocketUpgrade},
        routing::{get, post},
        Router,
    };
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncBufReadExt;
    let sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    let path = inbox_name(sandbox.root.join("ad.sock"));
    let rt = tokio::runtime::Runtime::new().unwrap();
    let result = rt.block_on(async {
        let delivered = Arc::new(Mutex::new(Vec::<String>::new()));
        let received = delivered.clone();
        let (sink_tx, sink_rx) = tokio::sync::oneshot::channel::<AsyncClaudeListener>();
        let sink = tokio::spawn(async move {
            let listener = sink_rx.await.unwrap();
            while let Ok((stream, _)) = listener.accept().await {
                let mut lines = tokio::io::BufReader::new(stream).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let frame: Value = serde_json::from_str(&line).unwrap();
                    if frame["type"] == "user" {
                        received
                            .lock()
                            .unwrap()
                            .push(frame["message"]["content"].as_str().unwrap().to_string());
                    }
                }
            }
        });
        let mut sink_tx = Some(sink_tx);
        let mut dead = queued_first.then(|| dead_inbox(&path));
        if !queued_first {
            sink_tx
                .take()
                .unwrap()
                .send(AsyncClaudeListener::bind(&path).unwrap())
                .unwrap();
        }
        let count = rounds.len();
        /* every record is acknowledged, except that a dead inbox keeps the first round's owed */
        let limits = std::iter::once(if queued_first { QUIET } else { STUCK })
            .chain(std::iter::repeat(STUCK));
        let rounds = Arc::new(Mutex::new(rounds.into_iter().zip(limits).collect()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(
            Vec<String>,
            tokio::sync::oneshot::Sender<()>,
        )>();
        let app = Router::new()
            .route(
                "/peers",
                post(move |_: WholeRequest| async move { axum::Json(json!({"peer_id":worker})) }),
            )
            .route(
                "/ws",
                get(
                    |ws: WebSocketUpgrade, State((rounds, tx)): State<ConnState>| async move {
                        ws.on_upgrade(move |mut socket| async move {
                            let Some((frames, limit)) = rounds.lock().unwrap().pop_front() else {
                                return;
                            };
                            let Some(Ok(Message::Text(connect))) = socket.recv().await else {
                                return;
                            };
                            assert_eq!(
                                serde_json::from_str::<Value>(&connect).unwrap()["recv"],
                                true
                            );
                            let expected = frames.iter().filter(|v| v["id"].is_string()).count();
                            for frame in frames {
                                socket
                                    .send(Message::Text(frame.to_string().into()))
                                    .await
                                    .unwrap();
                            }
                            let mut ids = Vec::new();
                            while ids.len() < expected {
                                match tokio::time::timeout(limit, socket.recv()).await {
                                    Ok(Some(Ok(Message::Text(raw)))) => {
                                        let frame: Value = serde_json::from_str(&raw).unwrap();
                                        if frame["type"] == "recv" {
                                            ids.push(frame["id"].as_str().unwrap().to_string());
                                        }
                                    }
                                    Ok(Some(Ok(_))) => continue,
                                    _ => break,
                                }
                            }
                            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
                            tx.send((ids, ready_tx)).unwrap();
                            let _ = ready_rx.await;
                            let _ = socket.send(Message::Close(None)).await;
                        })
                    },
                ),
            )
            .with_state((rounds, tx));
        let listener = tokio::net::TcpListener::bind(&sandbox.bind).await.unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut child = sandbox
            .failed_inbox_command()
            .args([
                "hook",
                "ws",
                "--peer-id",
                worker,
                "--backend",
                "claude-code",
            ])
            .env("HOME", &sandbox.root)
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &path)
            .spawn()
            .unwrap();
        let mut receipts = Vec::new();
        for round in 0..count {
            let ids = tokio::time::timeout(STUCK, rx.recv()).await;
            if ids.is_err() || ids.as_ref().unwrap().is_none() {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "receipt round {round} failed: {}",
                    read_diagnostic_file(&sandbox.root.join("failed-inbox.log"), 8192)
                );
            }
            let (ids, ready) = ids.unwrap().unwrap();
            receipts.extend(ids);
            if let Some(tx) = sink_tx.take() {
                sandbox.wait_for_inbox_failure();
                let listener = revive_async_inbox(dead.take().unwrap(), &path);
                tx.send(listener).unwrap();
            }
            let _ = ready.send(());
        }
        let deadline = Instant::now() + STUCK;
        while delivered.lock().unwrap().len() < expected && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        let _ = child.kill();
        let _ = child.wait();
        server.abort();
        sink.abort();
        #[cfg(windows)]
        if let Err(error) = sink.await {
            assert!(error.is_cancelled(), "Claude inbox sink: {error}");
        }
        let messages = delivered.lock().unwrap().clone();
        (messages, receipts)
    });
    result
}

#[test]
fn hook_ws_dedupe_survives_reconnect() {
    let event = json!({"type":"notify","id":"dup","message":"payload"});
    let (messages, receipts) = hook_dedupe_probe(vec![vec![event.clone()], vec![event]], false, 1);
    assert_eq!(
        receipts,
        ["dup", "dup"],
        "replayed records still need receipts"
    );
    assert_eq!(
        messages.len(),
        1,
        "reconnect must not inject an accepted id twice"
    );
}

#[test]
fn hook_ws_dedupe_keeps_one_queued_copy() {
    let event = json!({"type":"notify","id":"dup","message":"queued"});
    let tail = json!({"type":"notify","id":"tail","message":"tail"});
    let (messages, receipts) =
        hook_dedupe_probe(vec![vec![event.clone()], vec![event, tail]], true, 2);
    assert_eq!(receipts, ["dup", "tail"]);
    assert_eq!(
        messages.len(),
        2,
        "replay must not add another pending copy"
    );
    assert!(messages[0].contains("queued"));
    assert!(messages[1].contains("tail"));
}

#[test]
fn hook_ws_dedupe_refreshes_and_bounds_ids() {
    let event = |id: usize| json!({"type":"notify","id":format!("id-{id}"),"message":"same text"});
    let mut frames: Vec<Value> = (0..256).map(event).collect();
    frames.extend([event(0), event(256), event(0), event(1)]);
    frames.extend([
        json!({"type":"notify","message":"legacy"}),
        json!({"type":"notify","message":"legacy"}),
        event(257),
    ]);
    let (messages, receipts) = hook_dedupe_probe(vec![frames], false, 261);
    assert_eq!(receipts.len(), 261);
    assert_eq!(
        messages.len(),
        261,
        "two LRU hits suppressed; evicted id and idless frames delivered"
    );
    assert_eq!(messages.iter().filter(|m| m.contains("legacy")).count(), 2);
}

#[test]
fn hook_ws_rpc_close_returns_to_hub_delivery() {
    let frames = hook_receipt_probe("notify", "app-close").0;
    assert_eq!(
        frames.len(),
        1,
        "RPC close must return the record to hub delivery, unacknowledged"
    );
}

#[test]
fn hook_ws_rpc_transport_error_returns_to_hub_delivery() {
    let frames = hook_receipt_probe("notify", "app-eof").0;
    assert_eq!(
        frames.len(),
        1,
        "an RPC transport error must leave the record owed to the hub"
    );
}

#[test]
fn hook_ws_rpc_accepts_control_frames_before_response() {
    let frames = hook_receipt_probe("notify", "app-ping").0;
    assert_eq!(
        frames.len(),
        1,
        "control frames must not wedge the RPC, and the un-injected record stays owed"
    );
}

#[test]
fn hook_ws_rpc_app_server_stall_fails_and_reaps() {
    let panicked = std::panic::catch_unwind(|| {
        let _ = hook_receipt_probe("notify", "app-stall");
    });
    let payload = panicked.expect_err("App Server stall must fail after bounded wait");
    let text = payload
        .downcast_ref::<String>()
        .map(|s| s.as_str())
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert_eq!(
        text, "app_task timed out during App Server stall; child reaped",
        "only the post-wait timeout panic counts; other panics do not"
    );
}

#[test]
fn mcp_codex_announce_binds_thread_session() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let result = sandbox.run_text(
        &["mcp"],
        "",
        &[
            ("AMESH_BACKEND", "codex"),
            ("CODEX_THREAD_ID", "current-thread"),
        ],
    );
    assert!(result.status.success());
    let peers = sandbox.json(&["peer", "list"], None);
    assert_eq!(peers[0]["session_id"], "current-thread");
}

#[test]
fn mcp_codex_announce_reuses_thread_session() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    sandbox.json(
        &["hook", "session", "--backend", "codex"],
        Some(json!({"session_id":"same-thread","cwd":sandbox.root})),
    );
    let original = sandbox.json(&["peer", "list"], None)[0]["peer_id"].clone();
    let result = sandbox.run_text(
        &["mcp"],
        "",
        &[
            ("AMESH_BACKEND", "codex"),
            ("CODEX_THREAD_ID", "same-thread"),
        ],
    );
    assert!(result.status.success());
    let peers = sandbox.json(&["peer", "list"], None);
    assert_eq!(
        peers.as_array().unwrap().len(),
        1,
        "same session must retain its peer name"
    );
    assert_eq!(peers[0]["peer_id"], original);
}

#[test]
fn codex_mcp_that_cannot_register_its_thread_never_answers_as_another_row() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    /* thread F holds the folder's name */
    sandbox.json(
        &["hook", "session", "--backend", "codex"],
        Some(json!({"session_id": "F", "cwd": sandbox.root})),
    );
    /* thread T knows its id, but the hub refuses its registration, here for the circle */
    let output = sandbox.run_text(
        &["mcp"],
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"amesh_whoami"}})
            .to_string(),
        &[
            ("AMESH_BACKEND", "codex"),
            ("CODEX_THREAD_ID", "T"),
            ("AMESH_CIRCLE", "bad circle"),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        reply["error"]["message"]
            .as_str()
            .is_some_and(|text| text.contains("POST /peers: HTTP 400") && text.contains("circle")),
        "the call says why its session has no name: {reply}"
    );
}

#[test]
fn codex_mcp_binds_its_thread_env_once_the_hub_takes_it() {
    let mut sandbox = Sandbox::new();
    /* something else holds the hub's port when the MCP starts, so its thread cannot register */
    let squatter = TcpListener::bind(&sandbox.bind).unwrap();
    squatter.set_nonblocking(true).unwrap();
    let evicted = Arc::new(AtomicBool::new(false));
    let holder = std::thread::spawn({
        let evicted = evicted.clone();
        move || {
            while !evicted.load(Ordering::Relaxed) {
                let _ = squatter.accept();
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    });
    let mut mcp = sandbox
        .command()
        .arg("mcp")
        .env("AMESH_BACKEND", "codex")
        .env("CODEX_THREAD_ID", "T")
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    evicted.store(true, Ordering::Relaxed);
    holder.join().unwrap();
    sandbox.start();
    sandbox.json(
        &["hook", "session", "--backend", "codex"],
        Some(json!({"session_id": "F", "cwd": sandbox.root})),
    );
    /* no _meta, as from a caller that is not Codex: the thread comes from the environment */
    writeln!(
        mcp.stdin.as_mut().unwrap(),
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"amesh_whoami"}})
    )
    .unwrap();
    drop(mcp.stdin.take());
    let output = mcp.wait_with_output().unwrap();
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    let own = sandbox
        .json(&["peer", "list"], None)
        .as_array()
        .unwrap()
        .iter()
        .find(|peer| peer["session_id"] == "T")
        .map(|peer| peer["peer_id"].clone());
    assert_eq!(
        Some(reply["result"]["content"][0]["text"].clone()),
        own,
        "{reply}"
    );
}

#[test]
fn codex_pinned_mcp_refuses_a_named_thread_it_cannot_register() {
    let mut sandbox = Sandbox::new();
    let pinned = sandbox.id("pinned");
    sandbox.start();
    /* another row already carries the pin as its name, so the hub refuses to register it */
    sandbox.json(
        &[
            "peer",
            "register",
            "--peer-id",
            "other",
            "--name",
            pinned,
            "--backend",
            "codex",
        ],
        None,
    );
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "amesh_whoami", "arguments": {}, "_meta": {"threadId": "B"}}});
    let output = sandbox.run_text(
        &["mcp", "--peer-id", pinned],
        &call.to_string(),
        &[("AMESH_BACKEND", "codex")],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        reply["error"]["message"]
            .as_str()
            .is_some_and(|text| text.contains("POST /peers: HTTP 409")),
        "the pin must not speak for a row it could not register, and says why: {reply}"
    );
}

/* a drainer respawned by the keeper of a thread that has since lost the pin */
fn stale_drainer(sandbox: &Sandbox, codex_home: &Path) -> KillChild {
    KillChild(Some(
        sandbox
            .command()
            .args([
                "hook",
                "ws",
                "--peer-id",
                sandbox.id("pinned"),
                "--backend",
                "codex",
            ])
            .env("CODEX_THREAD_ID", "A")
            .env("CODEX_HOME", codex_home)
            .spawn()
            .unwrap(),
    ))
}

#[test]
fn codex_drainer_never_moves_its_rows_session() {
    let mut sandbox = Sandbox::new();
    let pinned = sandbox.id("pinned");
    sandbox.start();
    pin_session(&sandbox, "B");
    sandbox.json(&["peer", "ask", pinned, "for B"], None);
    let _drainer = stale_drainer(&sandbox, &sandbox.root.join("absent-codex"));
    wait_for_drainer(pinned);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(row_session(&sandbox, pinned), "B");
    let asks = sandbox.json(&["peer", "asks", "--peer-id", pinned], None);
    assert_eq!(asks["asks"][0]["text"], "for B", "B keeps its ask: {asks}");
}

#[test]
fn codex_drainer_follows_the_rows_session_over_its_thread_env() {
    let mut sandbox = Sandbox::new();
    let pinned = sandbox.id("pinned");
    sandbox.start();
    pin_session(&sandbox, "B");
    let codex_home = sandbox.root.join("ab");
    let injected = app_server_capture_threads(&codex_home, &["A", "B"], &[]);
    let _drainer = stale_drainer(&sandbox, &codex_home);
    sandbox.json(&["peer", "notify", pinned, "for the owner"], None);
    let raw = injected
        .recv_timeout(STUCK)
        .expect("the notify must be injected");
    let request: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(request["params"]["threadId"], "B", "{request}");
}

#[test]
fn codex_drainer_drops_the_old_sessions_queue_when_the_name_is_replaced() {
    let mut sandbox = Sandbox::new();
    let pinned = sandbox.id("pinned");
    sandbox.start();
    pin_session(&sandbox, "A");
    let codex_home = sandbox.root.join("ar");
    /* A is mid-turn, so what reaches A waits in the drainer */
    let injected = app_server_capture_threads(&codex_home, &["A", "B"], &["A"]);
    let _drainer = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", pinned, "--backend", "codex"])
            .env("CODEX_HOME", &codex_home)
            .spawn()
            .unwrap(),
    ));
    wait_for_drainer(pinned);
    std::thread::sleep(Duration::from_millis(1500));
    sandbox.json(&["peer", "notify", pinned, "A-era"], None);
    std::thread::sleep(Duration::from_millis(500));
    pin_session(&sandbox, "B");
    sandbox.json(&["peer", "notify", pinned, "B-era"], None);
    let raw = injected
        .recv_timeout(STUCK)
        .expect("the B-era notify must reach B");
    let later = injected.recv_timeout(QUIET);
    let request: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(request["params"]["threadId"], "B", "{request}");
    assert!(raw.contains("B-era") && !raw.contains("A-era"), "{raw}");
    assert!(later.is_err(), "nothing of A's reaches B: {later:?}");
}

/* registers `session` under `peer` the way the backend's SessionStart hook does. A start the
hub does not answer still exits 0, with a context that says so */
fn bind_session(sandbox: &Sandbox, backend: &str, peer: &str, session: &str) {
    let started = sandbox.json(
        &["hook", "session", "--backend", backend, "--peer-id", peer],
        Some(json!({"session_id": session, "cwd": sandbox.root})),
    );
    assert_bound_session(&started, backend, peer, session);
}

fn assert_bound_session(started: &Value, backend: &str, peer: &str, session: &str) {
    let bound = match backend {
        "pi" | "opencode" => started["peer_id"].as_str() == Some(peer),
        "claude-code" | "codex" => started["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .and_then(|context| context.lines().next())
            .is_some_and(|line| line.starts_with(&format!("amesh: you are {peer} in circle "))),
        _ => panic!("unsupported binding backend: {backend}"),
    };
    assert!(
        bound,
        "the hub did not take {session} for {peer}: {started}"
    );
}

fn pin_session(sandbox: &Sandbox, session: &str) {
    bind_session(sandbox, "codex", sandbox.id("pinned"), session);
}

/* SIGSTOP/SIGCONT fault injection */
#[cfg(unix)]
#[test]
fn codex_drainer_keeps_the_old_sessions_queue_from_the_new_owner_across_a_reconnect() {
    let mut sandbox = Sandbox::new();
    let pinned = sandbox.id("pinned");
    sandbox.start();
    pin_session(&sandbox, "A");
    let codex_home = sandbox.root.join("aq");
    /* A is mid-turn, so what reaches A waits in the drainer */
    let injected = app_server_capture_threads(&codex_home, &["A", "B"], &["A"]);
    let drainer = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", pinned, "--backend", "codex"])
            .env("CODEX_HOME", &codex_home)
            .spawn()
            .unwrap(),
    ));
    wait_for_drainer(pinned);
    std::thread::sleep(Duration::from_millis(1500));
    sandbox.json(&["peer", "notify", pinned, "A-era"], None);
    std::thread::sleep(Duration::from_millis(500));
    /* the drainer is away while the hub restarts and B takes the pin, so no replaced
    notice can reach it */
    let pid = drainer.0.as_ref().unwrap().id().to_string();
    assert!(Command::new("kill")
        .args(["-STOP", &pid])
        .status()
        .unwrap()
        .success());
    if let Some(mut hub) = sandbox.daemon.take() {
        let _ = hub.kill();
        let _ = hub.wait();
    }
    sandbox.start();
    pin_session(&sandbox, "B");
    assert!(Command::new("kill")
        .args(["-CONT", &pid])
        .status()
        .unwrap()
        .success());
    std::thread::sleep(Duration::from_millis(2500));
    sandbox.json(&["peer", "notify", pinned, "B-era"], None);
    let raw = injected
        .recv_timeout(STUCK)
        .expect("the B-era notify must reach B");
    let later = injected.recv_timeout(QUIET);
    assert!(raw.contains("B-era") && !raw.contains("A-era"), "{raw}");
    assert!(later.is_err(), "nothing of A's reaches B: {later:?}");
}

#[test]
fn codex_drainer_follows_a_first_bind_over_its_thread_env() {
    let mut sandbox = Sandbox::new();
    let pinned = sandbox.id("pinned");
    sandbox.start();
    let root = sandbox.root.canonicalize().unwrap();
    sandbox.json(
        &[
            "peer",
            "register",
            "--peer-id",
            pinned,
            "--name",
            pinned,
            "--backend",
            "codex",
            "--path",
            root.to_str().unwrap(),
        ],
        None,
    );
    let codex_home = sandbox.root.join("af");
    /* the drainer's thread env names A, which is idle, so only the hold on an unbound name
    keeps what it gets from A */
    let injected = app_server_capture_threads(&codex_home, &["A", "C"], &[]);
    let _drainer = stale_drainer(&sandbox, &codex_home);
    /* without a drainer the bind itself would hand C what waits for the name */
    wait_for_push(&sandbox, pinned);
    sandbox.json(&["peer", "notify", pinned, "before the bind"], None);
    std::thread::sleep(Duration::from_millis(1500));
    pin_session(&sandbox, "C");
    sandbox.json(&["peer", "notify", pinned, "after the bind"], None);
    let first = injected
        .recv_timeout(STUCK)
        .expect("the first owner gets what the unbound name queued");
    let second = injected.recv_timeout(STUCK).expect("and what follows");
    let thread =
        |raw: &str| serde_json::from_str::<Value>(raw).unwrap()["params"]["threadId"].clone();
    assert!(first.contains("before the bind"), "{first}");
    assert_eq!(thread(&first), "C", "{first}");
    assert!(second.contains("after the bind"), "{second}");
    assert_eq!(thread(&second), "C", "{second}");
}

/* SIGSTOP/SIGCONT fixture */
#[cfg(unix)]
fn bind_pinprune(sandbox: &Sandbox, session: &str) {
    bind_session(sandbox, "codex", sandbox.id("pinprune"), session);
}

/* SIGSTOP/SIGCONT fixture */
#[cfg(unix)]
fn signal(pid: &str, sig: &str) {
    assert!(Command::new("kill")
        .args([sig, pid])
        .status()
        .unwrap()
        .success());
}

/* A's thread is busy, so "A-era" waits in the drainer; the drainer is then away long enough
for the hub to prune A's row, which owes nothing, and comes back to a name nobody owns. Its
thread env names B, an idle thread, so it has somewhere to flush that nobody confirmed */
/* SIGSTOP/SIGCONT fixture */
#[cfg(unix)]
fn pruned_while_away(busy: Arc<std::sync::Mutex<Vec<String>>>) -> (Sandbox, KillChild, Captured) {
    let mut sandbox = Sandbox::new();
    let pinprune = sandbox.id("pinprune");
    sandbox.start();
    bind_pinprune(&sandbox, "A");
    let codex_home = sandbox.root.join("ap");
    let injected = app_server_capture_with(&codex_home, &["A", "B"], busy.clone(), None, None);
    let drainer = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", pinprune, "--backend", "codex"])
            .env("CODEX_HOME", &codex_home)
            .env("CODEX_THREAD_ID", "B")
            .env("AMESH_WS_BEAT_SECS", "1")
            .spawn()
            .unwrap(),
    ));
    wait_for_drainer(pinprune);
    std::thread::sleep(Duration::from_millis(1500));
    sandbox.json(&["peer", "notify", pinprune, "A-era"], None);
    /* the first beat leaves A-era queued on the busy thread; freeing A lets the next
    beat inject it, so the record is acknowledged before the name changes hands */
    std::thread::sleep(Duration::from_millis(600));
    busy.lock().unwrap().clear();
    let deadline = Instant::now() + STUCK;
    while inbox_count(&sandbox, pinprune) != 0 {
        assert!(
            Instant::now() < deadline,
            "A's oldest delivery was confirmed before pruning"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let pid = drainer.0.as_ref().unwrap().id().to_string();
    signal(&pid, "-STOP");
    if let Some(mut hub) = sandbox.daemon.take() {
        let _ = hub.kill();
        let _ = hub.wait();
    }
    sandbox.start_with(&[("AMESH_PEER_ONLINE_SECS", "1")]);
    let deadline = Instant::now() + STUCK;
    while !row_session(&sandbox, pinprune).is_empty() {
        assert!(Instant::now() < deadline, "the row must be pruned");
        std::thread::sleep(Duration::from_millis(100));
    }
    signal(&pid, "-CONT");
    wait_for_push(&sandbox, pinprune);
    (sandbox, drainer, injected)
}

/* SIGSTOP/SIGCONT fault injection */
#[cfg(unix)]
#[test]
fn codex_drainer_gives_another_owner_only_what_the_unowned_name_queued() {
    let busy = Arc::new(std::sync::Mutex::new(vec!["A".to_string()]));
    let (sandbox, drainer, injected) = pruned_while_away(busy);
    let pinprune = sandbox.id("pinprune");
    /* a frame for the unowned name is waiting when B binds it; nothing flushes to the
    thread env's B before the stream says B owns the name */
    let pid = drainer.0.as_ref().unwrap().id().to_string();
    signal(&pid, "-STOP");
    sandbox.json(&["peer", "notify", pinprune, "unowned-era"], None);
    bind_pinprune(&sandbox, "B");
    signal(&pid, "-CONT");
    /* A-era is injected into A once A frees, so it is acknowledged and retired before
    the name changes hands */
    let into_a = injected
        .recv_timeout(STUCK)
        .expect("A-era lands in A once A frees");
    assert!(
        into_a.contains("A-era") && into_a.contains("\"threadId\":\"A\""),
        "{into_a}"
    );
    let first = injected
        .recv_timeout(STUCK)
        .expect("the first owner gets what the unowned name queued");
    sandbox.json(&["peer", "notify", pinprune, "B-era"], None);
    let second = injected.recv_timeout(STUCK).expect("and what follows");
    let later = injected.recv_timeout(QUIET);
    for raw in [&first, &second] {
        assert!(!raw.contains("A-era"), "nothing of A's reaches B: {raw}");
        assert!(raw.contains("\"threadId\":\"B\""), "{raw}");
    }
    assert!(first.contains("unowned-era"), "{first}");
    assert!(second.contains("B-era"), "{second}");
    assert!(later.is_err(), "{later:?}");
}

/* SIGSTOP/SIGCONT fault injection */
#[cfg(unix)]
#[test]
fn codex_drainer_keeps_a_pruned_owners_queue_for_its_return() {
    let busy = Arc::new(std::sync::Mutex::new(vec!["A".to_string()]));
    let (sandbox, _drainer, injected) = pruned_while_away(busy.clone());
    let pinprune = sandbox.id("pinprune");
    busy.lock().unwrap().clear();
    bind_pinprune(&sandbox, "A");
    sandbox.json(&["peer", "notify", pinprune, "A-again"], None);
    let first = injected
        .recv_timeout(STUCK)
        .expect("A gets what it had queued");
    let second = injected.recv_timeout(STUCK).expect("and what follows");
    assert!(
        first.contains("A-era") && first.contains("\"threadId\":\"A\""),
        "{first}"
    );
    assert!(
        second.contains("A-again") && second.contains("\"threadId\":\"A\""),
        "{second}"
    );
}

/* A's session and one frame for it */
fn a_era(peer: &str) -> Vec<Value> {
    vec![
        json!({"type": "connected", "peer_id": peer, "session_id": "A"}),
        json!({"type": "notify", "id": "a1", "from_peer": "boss", "text": "A-era"}),
    ]
}

/* sends each frame once the drainer has done all the one before it led to. It handles a frame
before it reads on, so the pong to a ping behind the frame says that is over; a greeting also
resets its heartbeat, which injects before it pings */
async fn fence(socket: &mut axum::extract::ws::WebSocket, frames: &[Value]) {
    use axum::extract::ws::Message;
    for frame in frames {
        let _ = socket.send(Message::Text(frame.to_string().into())).await;
        let _ = socket.send(Message::Ping(Default::default())).await;
        let kind = frame["type"].as_str();
        let mut beaten = !matches!(kind, Some("connected" | "replaced" | "bound"));
        let mut handled = false;
        while !(handled && beaten) {
            let reply = tokio::time::timeout(STUCK, socket.recv())
                .await
                .expect("the drainer answers");
            match reply {
                Some(Ok(Message::Pong(_))) => handled = true,
                Some(Ok(Message::Text(text))) => beaten |= text.contains(r#""type":"ping""#),
                Some(Ok(_)) => {}
                _ => return,
            }
        }
    }
}

/* the Windows connector opens a probe connection it drops before the request it carries,
so a connection that closes without sending a byte is not a request, and one that stays silent
fails rather than holding the fixture. Ok(Some) is a request, Ok(None) a connection that carries
none, Err a failure no fixture may read as "nothing yet". The stream comes back as accept left it:
blocking, no read timeout */
fn request_stream_from(stream: TcpStream, limit: Duration) -> std::io::Result<Option<TcpStream>> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(limit))?;
    let mut probe = [0u8; 1];
    let arrived = match stream.peek(&mut probe) {
        Ok(0) => false,
        Ok(_) => true,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "a connection sent no request",
            ))
        }
        Err(error) => return Err(error),
    };
    stream.set_read_timeout(None)?;
    Ok(arrived.then_some(stream))
}

fn request_stream(listener: &TcpListener) -> std::io::Result<Option<(TcpStream, SocketAddr)>> {
    let (stream, addr) = match listener.accept() {
        Ok(pair) => pair,
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(request_stream_from(stream, STUCK)?.map(|stream| (stream, addr)))
}

/* for a blocking listener, where waiting is the point; a polling fixture keeps request_stream
and decides itself what an empty poll means */
fn next_request(listener: &TcpListener) -> std::io::Result<(TcpStream, SocketAddr)> {
    loop {
        if let Some(request) = request_stream(listener)? {
            return Ok(request);
        }
    }
}

/* a request rather than the connector's probe, which carries nothing and is skipped; a client
that stays silent fails the fixture instead of being waited out */
async fn next_request_async(
    listener: &tokio::net::TcpListener,
) -> std::io::Result<(tokio::net::TcpStream, SocketAddr)> {
    loop {
        let (stream, addr) = listener.accept().await?;
        let mut probe = [0u8; 1];
        match tokio::time::timeout(STUCK, stream.peek(&mut probe)).await {
            Ok(Ok(0)) => continue,
            Ok(Ok(_)) => return Ok((stream, addr)),
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "a connection sent no request",
                ))
            }
        }
    }
}

#[test]
fn request_stream_skips_a_connection_that_closes_without_a_byte() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let probe = std::thread::spawn(move || {
        drop(TcpStream::connect(addr).unwrap());
        let mut request = TcpStream::connect(addr).unwrap();
        request.write_all(b"GET /health HTTP/1.1\r\n\r\n").unwrap();
    });
    assert!(
        request_stream(&listener).unwrap().is_none(),
        "the probe is not a request"
    );
    let (mut stream, _peer) = request_stream(&listener).unwrap().unwrap();
    let mut line = String::new();
    BufReader::new(&mut stream).read_line(&mut line).unwrap();
    assert_eq!(line, "GET /health HTTP/1.1\r\n");
    probe.join().unwrap();
}

/* a hub whose first connection sends `first`, signals the returned receiver once the drainer
has settled it and ends on the release; its second does the same with `before` and then with
`after`. GET /peers answers `rows` */
fn fake_hub(
    sandbox: &Sandbox,
    peer: &'static str,
    rows: Value,
    first: Vec<Value>,
    before: Vec<Value>,
    after: Vec<Value>,
) -> (
    tokio::runtime::Runtime,
    Arc<tokio::sync::Notify>,
    std::sync::mpsc::Receiver<()>,
) {
    use axum::{extract::ws::WebSocketUpgrade, routing::get, Router};
    let (recv_tx, recv_rx) = std::sync::mpsc::channel::<()>();
    let release = Arc::new(tokio::sync::Notify::new());
    let generation = Arc::new(AtomicUsize::new(0));
    let frames = Arc::new((first, before, after));
    let hub_release = release.clone();
    let hub = Router::new()
        .route(
            "/health",
            get(|| async { axum::Json(json!({"ok": true, "name": "amesh"})) }),
        )
        .route(
            "/peers",
            get(move || {
                let rows = rows.clone();
                async move { axum::Json(rows) }
            })
            .post(move |_: WholeRequest| async move {
                axum::Json(json!({"ok": true, "peer_id": peer}))
            }),
        )
        .route(
            "/ws",
            get(move |ws: WebSocketUpgrade| {
                let (generation, recv_tx) = (generation.clone(), recv_tx.clone());
                let (release, frames) = (hub_release.clone(), frames.clone());
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        if !matches!(socket.recv().await, Some(Ok(_))) {
                            return;
                        }
                        if generation.fetch_add(1, Ordering::SeqCst) == 0 {
                            fence(&mut socket, &frames.0).await;
                            let _ = recv_tx.send(());
                            release.notified().await;
                            return;
                        }
                        /* the heartbeat ticks before this greeting, and nothing may come of it */
                        tokio::time::sleep(QUIET).await;
                        fence(&mut socket, &frames.1).await;
                        let _ = recv_tx.send(());
                        release.notified().await;
                        fence(&mut socket, &frames.2).await;
                        let _ = recv_tx.send(());
                        while let Some(Ok(_)) = socket.recv().await {}
                    })
                }
            }),
        );
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind(&sandbox.bind))
        .unwrap();
    runtime.spawn(async move {
        axum::serve(listener, hub).await.unwrap();
    });
    (runtime, release, recv_rx)
}

/* the first connection's frame stays queued in a Claude drainer whose inbox is down; the
inbox listens again before the drainer reconnects. Returns what reached it by the time the
drainer settled before and after the release. The drainer's log says once for each connection
that nobody owns the name, not with every frame it holds back */
fn claude_across_a_reconnect(
    first: Vec<Value>,
    before: Vec<Value>,
    after: Vec<Value>,
) -> (Vec<String>, Vec<String>) {
    let sandbox = Sandbox::new();
    let claude_x = sandbox.id("claude-x");
    let inbox = inbox_name(sandbox.root.join("ai.sock"));
    /* the messaging socket is there but nobody listens, so what reaches A stays queued */
    let dead = dead_inbox(&inbox);
    let greetings = first.iter().chain(&before);
    let unowned = greetings.filter(|frame| frame["session_id"] == "").count();
    let (_hub, release, progress) = fake_hub(&sandbox, claude_x, json!([]), first, before, after);
    let _drainer = KillChild(Some(
        sandbox
            .failed_inbox_command()
            .args([
                "hook",
                "ws",
                "--peer-id",
                claude_x,
                "--backend",
                "claude-code",
            ])
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &inbox)
            .spawn()
            .unwrap(),
    ));
    progress
        .recv_timeout(STUCK)
        .expect("the first frame is queued");
    let live = swap_inbox(dead, &inbox);
    let collect = || {
        release.notify_one();
        progress.recv_timeout(STUCK).expect("the drainer settles");
        let mut delivered = Vec::new();
        while let Ok((stream, _)) = live.accept() {
            stream.set_nonblocking(false).unwrap();
            let mut line = String::new();
            let _ = BufReader::new(stream).read_line(&mut line);
            delivered.push(line);
        }
        delivered
    };
    let delivered = (collect(), collect());
    let log = fs::read_to_string(sandbox.root.join("failed-inbox.log")).unwrap();
    assert_eq!(log.matches("no session holds").count(), unowned, "{log}");
    delivered
}

fn texts(delivered: &[String]) -> Vec<&'static str> {
    delivered
        .iter()
        .map(|line| {
            [
                "A-era",
                "B-era",
                "unbound-era",
                "unbound-again",
                "after-bind",
            ]
            .into_iter()
            .find(|text| line.contains(text))
            .unwrap_or("?")
        })
        .collect()
}

/* process A left its drainer injecting into socket A under a pinned name when a hook
`event` for session B takes the pin from socket A itself (/clear), another process's
socket, or no socket at all; whether a drainer for the pin was still alive when B's
registration reached the hub, or None if B never registered */
#[derive(Clone, Copy, PartialEq)]
enum PriorDrainer {
    Responsive,
    MissingInbox,
    MissingControl,
    BlockedIo,
}

/* a hook gives the owner one second and then leaves the pin alone, which a slow machine can
outlast: one hook out of several has to do it, each beside a drainer of its own */
fn drainer_alive_when_the_pin_moves(
    event: &str,
    socket: &str,
    prior: PriorDrainer,
) -> Option<bool> {
    let deadline = Instant::now() + STUCK;
    loop {
        let alive = drainer_alive_after_one_hook(event, socket, prior);
        if alive.is_some() || Instant::now() > deadline {
            return alive;
        }
    }
}

fn drainer_alive_after_one_hook(event: &str, socket: &str, prior: PriorDrainer) -> Option<bool> {
    use axum::{
        extract::ws::{Message as HubMessage, WebSocketUpgrade},
        routing::get,
        Json, Router,
    };
    let sandbox = Sandbox::new();
    let pin = format!("pinhand{}", &uuid::Uuid::new_v4().simple().to_string()[..6]);
    let inbox = |tag: &str| {
        let path = inbox_name(sandbox.root.join(format!("a{tag}.s")));
        let listener = ClaudeListener::bind(&path).unwrap();
        (path, listener)
    };
    let ((socket_a, _a), (socket_b, _b)) = (inbox("a"), inbox("b"));
    let alive_at_post = Arc::new(std::sync::Mutex::new(Vec::<bool>::new()));
    let (connected_tx, connected_rx) = std::sync::mpsc::channel::<()>();
    let (blocked_tx, blocked_rx) = std::sync::mpsc::channel::<()>();
    let hub = {
        let (pin, alive_at_post) = (pin.clone(), alive_at_post.clone());
        Router::new()
            .route(
                "/health",
                get(|| async { Json(json!({"ok": true, "name": "amesh"})) }),
            )
            .route(
                "/peers",
                get(|| async { Json(json!([])) }).post(move |Json(body): Json<Value>| {
                    let (pin, alive_at_post) = (pin.clone(), alive_at_post.clone());
                    async move {
                        if body["session_id"] == "B" {
                            alive_at_post.lock().unwrap().push(hook_ws_alive(&pin));
                        }
                        Json(json!({"ok": true, "peer_id": pin, "circle": "c"}))
                    }
                }),
            )
            .route(
                "/asks/blocked/wait",
                axum::routing::post(move |_: WholeRequest| {
                    let blocked_tx = blocked_tx.clone();
                    async move {
                        let _ = blocked_tx.send(());
                        tokio::time::sleep(STUCK).await;
                        Json(json!({"open": true}))
                    }
                }),
            )
            .route(
                "/ws",
                get(move |ws: WebSocketUpgrade| {
                    let connected_tx = connected_tx.clone();
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            let _ = socket.recv().await;
                            let frame = json!({"type": "connected", "session_id": "A"});
                            let _ = socket
                                .send(HubMessage::Text(frame.to_string().into()))
                                .await;
                            let _ = connected_tx.send(());
                            if prior == PriorDrainer::BlockedIo {
                                let frame = json!({
                                    "type": "ask", "id": "pending", "correlation_id": "blocked",
                                    "text": "pending ask",
                                });
                                let _ = socket
                                    .send(HubMessage::Text(frame.to_string().into()))
                                    .await;
                            }
                            while let Some(Ok(_)) = socket.recv().await {}
                        })
                    }
                }),
            )
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind(&sandbox.bind))
        .unwrap();
    runtime.spawn(async move {
        axum::serve(listener, hub).await.unwrap();
    });
    let _drainer_a = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", &pin, "--backend", "claude-code"])
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &socket_a)
            .spawn()
            .unwrap(),
    ));
    connected_rx
        .recv_timeout(STUCK)
        .expect("A's drainer connects");
    /* the drainer stamps its socket right after it connects */
    let stamp = sandbox.root.join(format!("hook-ws-{pin}.inbox"));
    let deadline = Instant::now() + STUCK;
    while !stamp.exists() {
        assert!(Instant::now() < deadline, "A's drainer stamps its socket");
        std::thread::sleep(Duration::from_millis(20));
    }
    if prior == PriorDrainer::BlockedIo {
        blocked_rx
            .recv_timeout(STUCK)
            .expect("A's drainer is blocked waiting for a Hub response");
    }
    if prior == PriorDrainer::MissingInbox {
        fs::remove_file(&stamp).unwrap();
    }
    if prior == PriorDrainer::MissingControl {
        let owner = fs::read_dir(sandbox.root.join("drainers"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "owner"))
            .expect("the running drainer publishes its control endpoint");
        fs::remove_file(owner).unwrap();
    }
    let chosen = match socket {
        "own" => Some(&socket_a),
        "other" => Some(&socket_b),
        _ => None,
    };
    let chosen = chosen.map(|path| path.to_str().unwrap().to_string());
    let env: Vec<(&str, &str)> = chosen
        .iter()
        .map(|path| ("CLAUDE_CODE_MESSAGING_SOCKET", path.as_str()))
        .collect();
    let _ = sandbox.run_text(
        &["hook", event, "--backend", "claude-code", "--peer-id", &pin],
        &json!({"session_id": "B", "cwd": sandbox.root}).to_string(),
        &env,
    );
    let _ = Command::new("pkill")
        .args(["-f", &format!("hook ws --peer-id {pin}($| )")])
        .status();
    let alive = alive_at_post.lock().unwrap().first().copied();
    alive
}

#[test]
fn claude_session_retires_another_processs_drainer_before_taking_its_pin() {
    assert_eq!(
        drainer_alive_when_the_pin_moves("session", "other", PriorDrainer::Responsive),
        Some(false),
        "a drainer injecting into another process must be gone before the pin moves"
    );
}

#[test]
fn claude_stop_retires_another_processs_drainer_before_taking_its_pin() {
    assert_eq!(
        drainer_alive_when_the_pin_moves("stop", "other", PriorDrainer::Responsive),
        Some(false),
        "every hook registers the session, so every hook can move the pin"
    );
}

#[test]
fn claude_session_without_a_socket_retires_the_drainer_it_takes_the_pin_from() {
    assert_eq!(
        drainer_alive_when_the_pin_moves("session", "none", PriorDrainer::Responsive),
        Some(false),
        "a session with no socket of its own must not leave the pin drained into another"
    );
}

#[test]
fn claude_session_without_a_socket_retires_a_drainer_whose_socket_it_cannot_prove() {
    assert_eq!(
        drainer_alive_when_the_pin_moves("session", "none", PriorDrainer::MissingInbox),
        Some(false),
        "without a stamp nothing proves the drainer injects into this session"
    );
}

#[test]
fn claude_session_retires_only_the_drainer_of_its_own_dotted_pin() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..6];
    let (pin, neighbour) = (format!("ap{tag}.pin"), format!("ap{tag}xpin"));
    let inbox = |tag: &str| {
        let path = inbox_name(sandbox.root.join(format!("a{tag}.s")));
        let listener = ClaudeListener::bind(&path).unwrap();
        (path, listener)
    };
    let ((socket, _held), (other, _other_held)) = (inbox("n"), inbox("p"));
    let _drainer = KillChild(Some(
        sandbox
            .command()
            .args([
                "hook",
                "ws",
                "--peer-id",
                &neighbour,
                "--backend",
                "claude-code",
            ])
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &socket)
            .spawn()
            .unwrap(),
    ));
    wait_for_drainer(&neighbour);
    std::thread::sleep(Duration::from_millis(300));
    let _ = sandbox.run_text(
        &[
            "hook",
            "session",
            "--backend",
            "claude-code",
            "--peer-id",
            &pin,
        ],
        &json!({"session_id": "S", "cwd": sandbox.root}).to_string(),
        &[("CLAUDE_CODE_MESSAGING_SOCKET", other.to_str().unwrap())],
    );
    let alive = hook_ws_alive(&neighbour);
    let _ = Command::new("pkill")
        .args(["-f", &format!("hook ws --peer-id ap{tag}\\.pin($| )")])
        .status();
    assert!(
        alive,
        "{pin} must not be matched against {neighbour}'s drainer"
    );
}

#[test]
fn claude_session_never_takes_a_pin_while_the_owner_cannot_be_reached() {
    assert_eq!(
        drainer_alive_after_one_hook("session", "other", PriorDrainer::MissingControl),
        None,
        "an unreachable owner still holds the lock, so the pin must not move"
    );
}

#[test]
fn claude_session_retires_a_drainer_waiting_for_a_hub_response() {
    assert_eq!(
        drainer_alive_when_the_pin_moves("session", "other", PriorDrainer::BlockedIo),
        Some(false),
    );
}

#[test]
fn claude_hook_spawns_no_drainer_while_ownership_is_unavailable() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let socket = inbox_name(sandbox.root.join("aq.s"));
    let _inbox = ClaudeListener::bind(&socket).unwrap();
    fs::write(sandbox.root.join("drainers"), "not a directory").unwrap();
    let output = sandbox.run_text(
        &["hook", "session", "--backend", "claude-code"],
        &json!({"session_id": "S", "cwd": sandbox.root}).to_string(),
        &[("CLAUDE_CODE_MESSAGING_SOCKET", socket.to_str().unwrap())],
    );
    let peers = sandbox.json(&["peer", "list"], None);
    let peer = peers.as_array().unwrap()[0]["peer_id"]
        .as_str()
        .unwrap()
        .to_string();
    std::thread::sleep(Duration::from_millis(500));
    let spawned = hook_ws_alive(&peer);
    let _ = Command::new("pkill")
        .args(["-f", &format!("hook ws --peer-id {peer}($| )")])
        .status();
    assert!(output.status.success(), "{output:?}");
    assert!(
        !spawned,
        "a drainer that may already run for {peer} gets no second one"
    );
}

#[test]
fn drainer_ownership_is_exclusive_within_one_hub_and_independent_between_hubs() {
    let mut first = Sandbox::new();
    let mut second = Sandbox::new();
    first.start();
    let other_state = first.root.join("other.db");
    second.start_with(&[("AMESH_STATE", other_state.to_str().unwrap())]);
    let peer = first.id("shared");
    let args = ["hook", "ws", "--peer-id", peer, "--backend", "claude-code"];
    let inbox_a = inbox_name(first.root.join("a.s"));
    let inbox_b = inbox_name(second.root.join("b.s"));
    let _a = ClaudeListener::bind(&inbox_a).unwrap();
    let _b = ClaudeListener::bind(&inbox_b).unwrap();
    let spawn = |sandbox: &Sandbox, inbox: &Path, state: &Path| {
        KillChild(Some(
            sandbox
                .command()
                .args(args)
                .env("AMESH_STATE", state)
                .env("CLAUDE_CODE_MESSAGING_SOCKET", inbox)
                .spawn()
                .unwrap(),
        ))
    };
    let _first = spawn(&first, &inbox_a, &first.root.join("state.db"));
    wait_for_drainer(peer);
    let wait_online = |sandbox: &Sandbox| {
        let deadline = Instant::now() + STUCK;
        while !peer_is_online(sandbox, peer) {
            assert!(Instant::now() < deadline, "the drainer must join this hub");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait_online(&first);
    let mut duplicate = spawn(&first, &inbox_a, &first.root.join("state.db"));
    let deadline = Instant::now() + STUCK;
    loop {
        if let Some(status) = duplicate.0.as_mut().unwrap().try_wait().unwrap() {
            assert!(status.success(), "a duplicate should exit cleanly");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "a second drainer retained the same slot"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let _second = spawn(&second, &inbox_b, &other_state);
    wait_online(&second);
    assert!(peer_is_online(&first, peer));
}

#[test]
fn claude_drainers_with_case_distinct_peers_keep_separate_inbox_stamps() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let sockets = [
        inbox_name(sandbox.root.join("ca.s")),
        inbox_name(sandbox.root.join("cb.s")),
    ];
    let _inboxes = sockets
        .each_ref()
        .map(|socket| ClaudeListener::bind(socket).unwrap());
    let _drainers: Vec<_> = [sandbox.id("pinned"), sandbox.id("Pinned")]
        .into_iter()
        .zip(&sockets)
        .map(|(peer, socket)| {
            KillChild(Some(
                sandbox
                    .command()
                    .args(["hook", "ws", "--peer-id", peer, "--backend", "claude-code"])
                    .env("CLAUDE_CODE_MESSAGING_SOCKET", socket)
                    .spawn()
                    .unwrap(),
            ))
        })
        .collect();
    let count = || {
        fs::read_dir(&sandbox.root)
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .is_ok_and(|entry| entry.path().extension().is_some_and(|ext| ext == "inbox"))
            })
            .count()
    };
    let deadline = Instant::now() + STUCK;
    while count() < 2 {
        assert!(
            Instant::now() < deadline,
            "each case-sensitive peer must have an inbox stamp"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn claude_hook_reuses_a_legacy_drainer_only_for_its_own_socket() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let pin = sandbox.id("legacy");
    let socket = inbox_name(sandbox.root.join("old.s"));
    let _listener = ClaudeListener::bind(&socket).unwrap();
    let mut legacy = KillChild(Some(legacy_sleeper(&sandbox.root)));
    fs::write(
        sandbox.root.join(format!("hook-ws-{pin}.inbox")),
        format!(
            "{}\n{}\n",
            socket.display(),
            legacy.0.as_ref().unwrap().id()
        ),
    )
    .unwrap();
    let hook = |session, inbox: &Path| {
        sandbox.run_text(
            &[
                "hook",
                "session",
                "--backend",
                "claude-code",
                "--peer-id",
                pin,
            ],
            &json!({"session_id": session, "cwd": sandbox.root}).to_string(),
            &[("CLAUDE_CODE_MESSAGING_SOCKET", inbox.to_str().unwrap())],
        )
    };
    let own = hook("A", &socket);
    assert!(
        own.status.success(),
        "existing session can continue: {own:?}"
    );
    assert!(
        !sandbox.root.join("drainers").exists(),
        "no parallel drainer"
    );
    let foreign = hook("B", &inbox_name(sandbox.root.join("new.s")));
    assert!(
        !foreign.status.success(),
        "another session cannot take over yet"
    );
    assert!(String::from_utf8_lossy(&foreign.stderr).contains("stop the previous version"));
    assert!(legacy.0.as_mut().unwrap().try_wait().unwrap().is_none());
}

#[test]
fn claude_session_never_retires_drainers_for_a_pin_the_hub_would_refuse() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let bystander = format!("xby{}", &uuid::Uuid::new_v4().simple().to_string()[..6]);
    let inbox = |tag: &str| {
        let path = inbox_name(sandbox.root.join(format!("a{tag}.s")));
        let listener = ClaudeListener::bind(&path).unwrap();
        (path, listener)
    };
    let ((socket, _held), (other, _other_held)) = (inbox("y"), inbox("z"));
    let _drainer = KillChild(Some(
        sandbox
            .command()
            .args([
                "hook",
                "ws",
                "--peer-id",
                &bystander,
                "--backend",
                "claude-code",
            ])
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &socket)
            .spawn()
            .unwrap(),
    ));
    wait_for_drainer(&bystander);
    std::thread::sleep(Duration::from_millis(300));
    /* The invalid pin must not be used to identify another drainer. */
    let _ = sandbox.run_text(
        &[
            "hook",
            "session",
            "--backend",
            "claude-code",
            "--peer-id",
            &format!("{bystander}.*"),
        ],
        &json!({"session_id": "S", "cwd": sandbox.root}).to_string(),
        &[("CLAUDE_CODE_MESSAGING_SOCKET", other.to_str().unwrap())],
    );
    let alive = hook_ws_alive(&bystander);
    assert!(
        alive,
        "a pin the hub refuses must never retire a different drainer"
    );
}

#[test]
fn claude_clear_keeps_its_own_drainer_through_the_new_session() {
    assert_eq!(
        drainer_alive_when_the_pin_moves("session", "own", PriorDrainer::Responsive),
        Some(true),
        "the drainer on this process's own socket carries the new session"
    );
}

#[test]
fn claude_drainer_flushes_nothing_queued_for_an_earlier_session_before_connected() {
    let (early, late) = claude_across_a_reconnect(
        a_era("claude-x"),
        vec![
            json!({"type": "connected", "peer_id": "claude-x", "session_id": "B"}),
            json!({"type": "notify", "id": "b1", "from_peer": "boss", "text": "B-era"}),
        ],
        vec![],
    );
    assert_eq!(
        texts(&early),
        ["B-era"],
        "nothing queued for A may reach B's inbox: {early:?}"
    );
    assert!(late.is_empty(), "{late:?}");
}

fn unbound_then(session: &str) -> (Vec<String>, Vec<String>) {
    claude_across_a_reconnect(
        a_era("claude-x"),
        vec![
            json!({"type": "connected", "peer_id": "claude-x", "session_id": ""}),
            json!({"type": "notify", "id": "u1", "from_peer": "boss", "text": "unbound-era"}),
        ],
        vec![
            json!({"type": "bound", "peer_id": "claude-x", "session_id": session}),
            json!({"type": "notify", "id": "n1", "from_peer": "boss", "text": "after-bind"}),
        ],
    )
}

#[test]
fn claude_drainer_gives_a_new_owner_only_what_the_unbound_name_queued() {
    let (early, late) = unbound_then("B");
    assert!(
        early.is_empty(),
        "nothing flushes while nobody owns the name: {early:?}"
    );
    assert_eq!(texts(&late), ["unbound-era", "after-bind"], "{late:?}");
}

#[test]
fn claude_drainer_keeps_a_returning_owners_queue_across_an_unbound_name() {
    let (early, late) = unbound_then("A");
    assert!(
        early.is_empty(),
        "nothing flushes while nobody owns the name: {early:?}"
    );
    assert_eq!(
        texts(&late),
        ["A-era", "unbound-era", "after-bind"],
        "{late:?}"
    );
}

#[test]
fn claude_drainer_holds_an_unbound_names_queue_until_a_session_binds_it() {
    let unbound = |id: &str, text: &str| {
        vec![
            json!({"type": "connected", "peer_id": "claude-x", "session_id": ""}),
            json!({"type": "notify", "id": id, "from_peer": "boss", "text": text}),
        ]
    };
    let (early, late) = claude_across_a_reconnect(
        unbound("u1", "unbound-era"),
        unbound("u2", "unbound-again"),
        vec![
            json!({"type": "bound", "peer_id": "claude-x", "session_id": "B"}),
            json!({"type": "notify", "id": "n1", "from_peer": "boss", "text": "after-bind"}),
        ],
    );
    assert!(
        early.is_empty(),
        "nothing flushes while nobody owns the name: {early:?}"
    );
    assert_eq!(
        texts(&late),
        ["unbound-era", "unbound-again", "after-bind"],
        "{late:?}"
    );
}

#[test]
fn claude_drainer_flushes_nothing_from_an_earlier_connection_before_the_hub_greets_it() {
    let (early, late) = claude_across_a_reconnect(
        vec![
            json!({"type": "connected", "peer_id": "claude-x"}),
            json!({"type": "notify", "id": "a1", "from_peer": "boss", "text": "A-era"}),
        ],
        vec![
            json!({"type": "connected", "peer_id": "claude-x", "session_id": ""}),
            json!({"type": "notify", "id": "u1", "from_peer": "boss", "text": "unbound-era"}),
        ],
        vec![
            json!({"type": "bound", "peer_id": "claude-x", "session_id": "A"}),
            json!({"type": "notify", "id": "n1", "from_peer": "boss", "text": "after-bind"}),
        ],
    );
    assert!(early.is_empty(), "{early:?}");
    assert_eq!(
        texts(&late),
        ["A-era", "unbound-era", "after-bind"],
        "{late:?}"
    );
}

#[test]
fn codex_drainer_flushes_nothing_from_an_earlier_connection_before_the_hub_greets_it() {
    let sandbox = Sandbox::new();
    let codex_g = sandbox.id("codex-g");
    let codex_home = sandbox.root.join("ag");
    let injected = app_server_capture_threads(&codex_home, &["X", "Y"], &[]);
    /* the row still names X; only the second connection's greeting says Y owns the name */
    let (_hub, release, progress) = fake_hub(
        &sandbox,
        codex_g,
        json!([{"peer_id": codex_g, "session_id": "X", "backend": "codex", "status": "online"}]),
        vec![
            json!({"type": "connected", "peer_id": codex_g, "session_id": ""}),
            json!({"type": "notify", "id": "u1", "from_peer": "boss", "text": "unbound-era"}),
        ],
        vec![json!({"type": "connected", "peer_id": codex_g, "session_id": "Y"})],
        vec![],
    );
    let _drainer = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", codex_g, "--backend", "codex"])
            .env("CODEX_HOME", &codex_home)
            .spawn()
            .unwrap(),
    ));
    progress
        .recv_timeout(STUCK)
        .expect("the first frame is queued");
    release.notify_one();
    let raw = injected
        .recv_timeout(STUCK)
        .expect("the first owner gets what the unbound name queued");
    let later = injected.recv_timeout(QUIET);
    assert!(
        raw.contains("unbound-era") && raw.contains("\"threadId\":\"Y\""),
        "nothing goes to the row's X before the greeting names Y: {raw}"
    );
    assert!(later.is_err(), "{later:?}");
}

#[test]
fn claude_drainer_holds_an_earlier_sessions_queue_from_a_hub_too_old_to_name_the_owner() {
    let (early, late) = claude_across_a_reconnect(
        a_era("claude-x"),
        vec![
            json!({"type": "connected", "peer_id": "claude-x"}),
            json!({"type": "notify", "id": "l1", "from_peer": "boss", "text": "legacy-era"}),
        ],
        vec![],
    );
    assert!(
        early.is_empty() && late.is_empty(),
        "A's frame waits for A, and what follows waits behind it: {early:?} {late:?}"
    );
}

#[test]
fn codex_drainer_holds_another_sessions_queue_from_a_hub_too_old_to_name_the_owner() {
    let sandbox = Sandbox::new();
    let codex_x = sandbox.id("codex-x");
    let codex_home = sandbox.root.join("al");
    /* A is mid-turn, so A's frame stays queued; the row the old hub reports names B */
    let injected = app_server_capture_threads(&codex_home, &["A", "B"], &["A"]);
    let (_hub, release, progress) = fake_hub(
        &sandbox,
        codex_x,
        json!([{"peer_id": codex_x, "session_id": "B", "backend": "codex", "status": "online"}]),
        a_era(codex_x),
        vec![
            json!({"type": "connected", "peer_id": codex_x}),
            json!({"type": "notify", "id": "l1", "from_peer": "boss", "text": "legacy-era"}),
        ],
        vec![],
    );
    let _drainer = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", codex_x, "--backend", "codex"])
            .env("CODEX_HOME", &codex_home)
            .spawn()
            .unwrap(),
    ));
    progress
        .recv_timeout(STUCK)
        .expect("the first frame is queued");
    release.notify_one();
    progress.recv_timeout(STUCK).expect("the drainer settles");
    let leaked = injected.recv_timeout(QUIET);
    assert!(leaked.is_err(), "A's frame must wait for A: {leaked:?}");
}

/* SIGSTOP/SIGCONT fault injection */
#[cfg(unix)]
#[test]
fn codex_drainer_keeps_a_first_owners_queue_from_the_session_that_replaces_it() {
    let mut sandbox = Sandbox::new();
    let pinfirst = sandbox.id("pinfirst");
    sandbox.start();
    let root = sandbox.root.canonicalize().unwrap();
    sandbox.json(
        &[
            "peer",
            "register",
            "--peer-id",
            pinfirst,
            "--name",
            pinfirst,
            "--backend",
            "codex",
            "--path",
            root.to_str().unwrap(),
        ],
        None,
    );
    let codex_home = sandbox.root.join("aw");
    /* A is mid-turn, so what the name gets before and after A binds it waits in the drainer */
    let busy = Arc::new(Mutex::new(vec!["A".to_string()]));
    let reads = Arc::new(AtomicUsize::new(0));
    let injected =
        app_server_capture_with(&codex_home, &["A", "B"], busy, Some(reads.clone()), None);
    let drainer = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", pinfirst, "--backend", "codex"])
            .env("CODEX_HOME", &codex_home)
            .spawn()
            .unwrap(),
    ));
    wait_for_push(&sandbox, pinfirst);
    sandbox.json(&["peer", "notify", pinfirst, "unowned-era"], None);
    bind_session(&sandbox, "codex", pinfirst, "A");
    /* the drainer reads no thread before it hears who owns the name */
    let deadline = Instant::now() + STUCK;
    while reads.load(Ordering::SeqCst) == 0 {
        assert!(
            Instant::now() < deadline,
            "the drainer hears that A owns the name"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    /* B takes the name from A while the drainer is away, so no replaced notice reaches it */
    let pid = drainer.0.as_ref().unwrap().id().to_string();
    signal(&pid, "-STOP");
    if let Some(mut hub) = sandbox.daemon.take() {
        let _ = hub.kill();
        let _ = hub.wait();
    }
    sandbox.start();
    bind_session(&sandbox, "codex", pinfirst, "B");
    signal(&pid, "-CONT");
    std::thread::sleep(Duration::from_millis(2500));
    sandbox.json(&["peer", "notify", pinfirst, "B-era"], None);
    let raw = injected
        .recv_timeout(STUCK)
        .expect("the B-era notify must reach B");
    let later = injected.recv_timeout(QUIET);
    assert!(
        raw.contains("B-era") && !raw.contains("unowned-era"),
        "what A owned since its first bind never reaches B: {raw}"
    );
    assert!(later.is_err(), "{later:?}");
}

#[test]
fn serve_background_starts_the_hub_once() {
    let sandbox = Sandbox::new();
    assert!(health_name(&sandbox.bind).is_none());
    let serve = || {
        /* the longest limit that can be written is still one to wait with */
        let output = sandbox.run_text(
            &["serve", "--background"],
            "",
            &[("AMESH_HUB_START_SECS", &u64::MAX.to_string())],
        );
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains(&sandbox.bind), "{stdout}");
        assert_eq!(health_name(&sandbox.bind).as_deref(), Some("amesh"));
        stdout
    };
    let started = serve();
    assert!(started.contains("hub ready"), "{started}");
    let hub = listen_pids(&sandbox.bind);
    /* a hub too busy to answer the first question at once is waited for and called ready */
    let deadline = Instant::now() + STUCK;
    loop {
        let again = serve();
        assert_eq!(listen_pids(&sandbox.bind), hub, "{again}");
        if again.contains("already running") {
            break;
        }
        assert!(Instant::now() < deadline, "{again}");
    }
}

/* every other test keeps a silent peer for an hour; here it has the time amesh gives it */
#[test]
fn a_silent_peer_stays_for_the_time_amesh_gives_it() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start_with(&[("AMESH_PEER_ONLINE_SECS", "")]);
    let seen = Instant::now();
    register_drain_peer(&sandbox, "claude-code");
    std::thread::sleep(QUIET);
    let stays = peer_is_online(&sandbox, worker);
    assert!(
        stays || seen.elapsed() >= Duration::from_secs(30),
        "pruned after {:?}",
        seen.elapsed()
    );
}

/* the sandbox stretches the start for slow machines; here it has the two seconds a user's amesh
gives it: a start that was not in time is tried again, and one out of several has to succeed.
An empty limit is no limit set */
#[test]
fn a_hub_starts_within_the_time_amesh_gives_it() {
    let patience = Duration::from_secs(2);
    let deadline = Instant::now() + STUCK;
    loop {
        let sandbox = Sandbox::new();
        let asked = Instant::now();
        let output = sandbox.run_text(
            &["serve", "--background"],
            "",
            &[("AMESH_HUB_START_SECS", "")],
        );
        if output.status.success() {
            break;
        }
        assert!(
            asked.elapsed() >= patience && Instant::now() < deadline,
            "{output:?}"
        );
    }
}

#[test]
fn serve_background_reports_an_occupied_port() {
    let sandbox = Sandbox::new();
    let _listener = TcpListener::bind(&sandbox.bind).unwrap();
    let deadline = Instant::now() + STUCK;
    loop {
        let started = Instant::now();
        let output = sandbox.run_text(
            &["serve", "--background"],
            "",
            &[("AMESH_HUB_START_SECS", "3")],
        );
        assert!(!output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(&sandbox.bind), "{stderr}");
        assert!(
            started.elapsed() >= Duration::from_millis(2500),
            "returned before the startup deadline"
        );
        if stderr.contains("occupied") {
            break;
        }
        /* one that was stopped until its time was over never looked at the port: it is asked again */
        assert!(
            stderr.contains("did not become ready") && Instant::now() < deadline,
            "{stderr}"
        );
    }
}

#[test]
fn serve_background_waits_for_a_hub_that_has_bound_but_is_not_ready() {
    let sandbox = Sandbox::new();
    let listener = TcpListener::bind(&sandbox.bind).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    let server = std::thread::spawn(move || {
        let body = r#"{"ok":true,"name":"amesh"}"#;
        /* the first question finds a hub that has its port and cannot answer yet */
        let mut unanswered = None;
        let mut answered = false;
        while !stopping.load(Ordering::SeqCst) {
            if let Ok((stream, _)) = listener.accept() {
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(STUCK)).unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 0) {
                    if line == "\r\n" {
                        if unanswered.is_none() {
                            unanswered = Some(reader);
                        } else {
                            answered = true;
                            let _ = write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                        }
                        break;
                    }
                    line.clear();
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        answered
    });
    let output = sandbox.run(&["serve", "--background"], None);
    stop.store(true, Ordering::SeqCst);
    let answered = server.join().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(answered, "called ready before the hub answered");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("hub ready"),
        "{output:?}"
    );
}

#[test]
fn concurrent_background_commands_report_readiness_without_claiming_the_hub() {
    let sandbox = Sandbox::new();
    let barrier = std::sync::Barrier::new(8);
    let outputs: Vec<_> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    sandbox.run(&["serve", "--background"], None)
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect()
    });
    let mut ready = 0;
    for output in outputs {
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(!stdout.contains("started"), "{stdout}");
        assert!(
            stdout.contains("hub ready") || stdout.contains("already running"),
            "{stdout}"
        );
        ready += usize::from(stdout.contains("hub ready"));
    }
    assert!(ready > 0 && health_name(&sandbox.bind).as_deref() == Some("amesh"));
}

#[test]
fn peer_list_does_not_start_the_daemon() {
    let sandbox = Sandbox::new();
    let out = sandbox.run(&["peer", "list"], None);
    assert!(!out.status.success());
    assert!(listen_pids(&sandbox.bind).is_empty());
}

#[test]
fn peer_list_cwd_keeps_only_that_directory_circle() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let here = sandbox.root.clone();
    let other = sandbox.root.join("other");
    fs::create_dir_all(&other).unwrap();
    sandbox.json(
        &[
            "peer",
            "register",
            "--peer-id",
            "here",
            "--path",
            here.to_str().unwrap(),
        ],
        None,
    );
    sandbox.json(
        &[
            "peer",
            "register",
            "--peer-id",
            "away",
            "--path",
            other.to_str().unwrap(),
        ],
        None,
    );
    let all = sandbox.json(&["peer", "list"], None);
    assert_eq!(all.as_array().unwrap().len(), 2, "{all}");
    let filtered = sandbox.json(&["peer", "list", "--cwd", here.to_str().unwrap()], None);
    let ids: Vec<_> = filtered
        .as_array()
        .unwrap()
        .iter()
        .map(|peer| peer["peer_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["here"], "{filtered}");
    let away_circle = all
        .as_array()
        .unwrap()
        .iter()
        .find(|peer| peer["peer_id"] == "away")
        .unwrap()["circle"]
        .as_str()
        .unwrap();
    let named = sandbox.json(&["peer", "list", "--circle", away_circle], None);
    assert_eq!(named.as_array().unwrap().len(), 1);
    assert_eq!(named[0]["peer_id"], "away");
    let both = sandbox.json(
        &[
            "peer",
            "list",
            "--cwd",
            here.to_str().unwrap(),
            "--circle",
            away_circle,
        ],
        None,
    );
    assert_eq!(both.as_array().unwrap().len(), 1, "{both}");
    assert_eq!(both[0]["peer_id"], "away", "{both}");
}

#[test]
fn a_second_serve_on_a_taken_port_never_opens_its_state_file() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let other = sandbox.root.join("loser").join("state.db");
    let mut loser = sandbox
        .command()
        .arg("serve")
        .env("AMESH_STATE", &other)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + STUCK;
    let status = loop {
        if let Some(status) = loser.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the loser must exit on AddrInUse, not keep running"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success(), "losing the port is an error exit");
    assert!(
        !other.exists() && !other.parent().unwrap().exists(),
        "a starter that lost the port must not have created, opened or migrated a state file"
    );
    let winner = sandbox.daemon.as_mut().unwrap();
    assert!(
        winner.try_wait().unwrap().is_none(),
        "the winner keeps running"
    );
    let pid = winner.id().to_string();
    let holders = listen_pids(&sandbox.bind);
    assert!(
        holders.contains(&pid),
        "the winner keeps the port: held by {holders:?}, not pid {pid}"
    );
}

#[test]
fn a_second_serve_on_the_same_state_never_opens_it() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let state = sandbox.root.join("state.db");
    assert_state_is_locked(&mut sandbox, &state, &state);
}

#[test]
fn a_second_serve_on_a_state_symlink_never_opens_it() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let state = sandbox.root.join("state.db");
    let alias = sandbox.root.join("alias.db");
    symlink_file(&state, &alias).unwrap();
    assert_state_is_locked(&mut sandbox, &state, &alias);
}

#[test]
fn a_second_serve_on_an_initially_dangling_state_never_opens_it() {
    let mut sandbox = Sandbox::new();
    let state = sandbox.root.join("real.db");
    symlink_file(&state, sandbox.root.join("state.db")).unwrap();
    sandbox.start();
    assert_state_is_locked(&mut sandbox, &state, &state);
}

fn assert_state_is_locked(sandbox: &mut Sandbox, state: &Path, loser_state: &Path) {
    sandbox.json(
        &["peer", "register", "--name", "keep", "--peer-id", "keep"],
        None,
    );
    let db = rusqlite::Connection::open(state).unwrap();
    let version = || {
        db.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    let before = version();
    let mut marker_path = state.as_os_str().to_os_string();
    marker_path.push(".pid");
    let marker_path = PathBuf::from(marker_path);
    let marker = fs::read_to_string(&marker_path).unwrap();
    let winner_pid = sandbox.daemon.as_ref().unwrap().id().to_string();
    let marker_token = marker.trim();
    if cfg!(windows) {
        let (marker_pid, started) = marker_token.split_once(':').unwrap_or((marker_token, ""));
        assert_eq!(marker_pid, winner_pid, "marker names the listening hub");
        if !started.is_empty() {
            assert!(
                started.parse::<u64>().is_ok_and(|time| time > 0),
                "{marker}"
            );
        } else {
            assert_eq!(marker_token, winner_pid, "{marker}");
        }
    } else {
        assert_eq!(marker_token, winner_pid, "marker names the listening hub");
    }
    if state != sandbox.root.join("state.db") {
        assert!(
            !sandbox.root.join("state.db.pid").exists(),
            "marker belongs beside the state target"
        );
    }
    let other = Sandbox::new();
    let mut loser = KillChild(Some(
        other
            .command()
            .arg("serve")
            .env("AMESH_STATE", loser_state)
            .spawn()
            .unwrap(),
    ));
    let deadline = Instant::now() + STUCK;
    while loser.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "the second hub must exit while the state is locked"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = loser.0.take().unwrap().wait_with_output().unwrap();
    assert!(
        !output.status.success(),
        "losing the state lock is an error exit"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(&format!(
            "{} is in use by another hub. Try: amesh status",
            loser_state.display()
        )),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        version(),
        before,
        "the second hub must not write the state database"
    );
    assert_eq!(
        fs::read_to_string(marker_path).unwrap(),
        marker,
        "loser must not write the marker"
    );
    let winner = sandbox.daemon.as_mut().unwrap();
    assert!(
        winner.try_wait().unwrap().is_none(),
        "the winner keeps running"
    );
    assert!(
        listen_pids(&sandbox.bind).contains(&winner.id().to_string()),
        "the winner keeps the port"
    );
    let peers = sandbox.json(&["peer", "list"], None);
    assert!(peers
        .as_array()
        .unwrap()
        .iter()
        .any(|peer| peer["peer_id"] == "keep"));
}

#[test]
fn serve_warns_and_runs_when_the_state_lock_cannot_open() {
    let mut sandbox = Sandbox::new();
    let lock = sandbox.root.join("state.db.lock");
    fs::create_dir(&lock).unwrap();
    let log = sandbox.root.join("lock.stderr");
    sandbox.daemon = Some(
        sandbox
            .command()
            .arg("serve")
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    let deadline = started + STUCK;
    while health_name(&sandbox.bind).as_deref() != Some("amesh") {
        assert!(
            sandbox
                .daemon
                .as_mut()
                .unwrap()
                .try_wait()
                .unwrap()
                .is_none(),
            "the hub must start without a state lock: {}",
            fs::read_to_string(&log).unwrap()
        );
        assert!(
            Instant::now() < deadline,
            "the unlocked hub must become healthy: {}",
            hub_diagnostics(
                sandbox.daemon.as_mut().unwrap(),
                &sandbox.bind,
                Some(&log),
                started
            )
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !sandbox.root.join("state.db.pid").exists(),
        "without the lock no marker is written"
    );
    let stderr = fs::read_to_string(log).unwrap();
    assert!(
        stderr.contains("amesh: warning:")
            && stderr.contains(lock.to_str().unwrap())
            && stderr.contains("a second hub on this state would not be stopped"),
        "{stderr}"
    );
}

#[test]
fn a_hub_stays_healthy_when_the_marker_cannot_be_written() {
    let mut sandbox = Sandbox::new();
    fs::create_dir(sandbox.root.join("state.db.pid")).unwrap();
    sandbox.start();
    assert!(sandbox.root.join("state.db.pid").is_dir());
}

/* a hub outlives the terminal or pipe it was started on, and a full disk refuses a log line the
same way; here nobody reads the pipe from the start */
#[test]
fn a_hub_whose_stderr_cannot_be_written_serves_on() {
    let sandbox = Sandbox::new();
    let (reader, stderr) = std::io::pipe().unwrap();
    drop(reader);
    let mut hub = KillChild(Some(
        sandbox
            .command()
            .arg("serve")
            .stderr(stderr)
            .spawn()
            .unwrap(),
    ));
    let deadline = Instant::now() + STUCK;
    while health_name(&sandbox.bind).as_deref() != Some("amesh") {
        let ended = hub.0.as_mut().unwrap().try_wait().unwrap();
        assert!(ended.is_none(), "the hub ended over a log line: {ended:?}");
        assert!(Instant::now() < deadline, "the hub never answered");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn serve_reports_an_unopenable_state_instead_of_panicking() {
    let sandbox = Sandbox::new();
    let state = sandbox.root.join("state.db");
    fs::write(&state, "not a database").unwrap();
    let mut serve = KillChild(Some(sandbox.command().arg("serve").spawn().unwrap()));
    let deadline = Instant::now() + STUCK;
    while serve.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "an unopenable state must end serve, not keep it running"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = serve.0.take().unwrap().wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "an unopenable state exits through main, not a panic: {stderr}"
    );
    assert!(
        stderr.contains(&format!("cannot open state {}", state.display())),
        "{stderr}"
    );
    assert!(!stderr.contains("panicked"), "{stderr}");
}

/* Unix only: the Windows hub is started through a second process and leaves no handle
(sys::spawn_detached), so a hook cannot see it end and waits the start budget out */
#[cfg(unix)]
#[test]
fn a_hook_does_not_wait_out_a_hub_that_cannot_start() {
    let sandbox = Sandbox::new();
    fs::write(sandbox.root.join("state.db"), "not a database").unwrap();
    let payload = json!({"session_id": "session-a", "cwd": sandbox.root, "hook_event_name": "UserPromptSubmit"});
    /* a start budget far past the run backstop: a hook that waited it out instead of noticing
    the hub had ended would never exit, so finishing at all is the check */
    let prompt = sandbox.run_text(
        &["hook", "prompt", "--backend", "claude-code"],
        &payload.to_string(),
        &[("AMESH_HUB_START_SECS", "3600")],
    );
    assert!(prompt.status.success(), "{prompt:?}");
}

#[test]
fn a_session_start_says_when_the_hub_did_not_start() {
    let sandbox = Sandbox::new();
    fs::write(sandbox.root.join("state.db"), "not a database").unwrap();
    let shown: Vec<bool> = ["claude-code", "codex"]
        .into_iter()
        .map(|backend| {
            let payload = json!({"session_id": "session-a", "cwd": sandbox.root, "hook_event_name": "SessionStart"});
            let start = sandbox.run(&["hook", "session", "--backend", backend], Some(payload));
            assert!(start.status.success(), "{backend}: {start:?}");
            let out: Value = serde_json::from_slice(&start.stdout).unwrap_or(Value::Null);
            let context = out["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap_or_default();
            context.contains(&sandbox.bind) && context.contains("amesh doctor")
        })
        .collect();
    assert_eq!(
        shown,
        [true, true],
        "claude-code and codex see why they are off the mesh"
    );
}

#[test]
fn status_names_the_unreachable_hub_and_the_next_step() {
    let sandbox = Sandbox::new();
    let status = sandbox.run(&["status"], None);
    let stderr = String::from_utf8_lossy(&status.stderr);
    assert!(
        stderr.contains(&format!("unreachable at {}", sandbox.bind))
            && stderr.contains("amesh serve --background"),
        "{stderr}"
    );
}

#[test]
fn a_hook_names_a_cwd_that_is_gone() {
    let sandbox = Sandbox::new();
    let gone = sandbox.root.join("gone");
    let payload =
        json!({"session_id": "session-a", "cwd": gone, "hook_event_name": "UserPromptSubmit"});
    let prompt = sandbox.run(
        &["hook", "prompt", "--backend", "claude-code"],
        Some(payload),
    );
    let stderr = String::from_utf8_lossy(&prompt.stderr);
    assert!(stderr.contains(&gone.display().to_string()), "{stderr}");
}

#[test]
fn occupied_non_amesh_port_does_not_spawn() {
    let sandbox = Sandbox::new();
    let path = sandbox.root.join("serve.log");
    fs::write(&path, "previous line\n").unwrap();
    let listener = TcpListener::bind(&sandbox.bind).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let mut buf = [0u8; 256];
            let _ = stream.read(&mut buf);
            let body = b"{\"ok\":true}";
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                std::str::from_utf8(body).unwrap()
            );
        }
    });
    std::thread::sleep(Duration::from_millis(50));
    let payload = json!({"session_id": "x", "cwd": sandbox.root}).to_string();
    let output = sandbox.run_text(&["hook", "session", "--backend", "pi"], &payload, &[]);
    assert_ne!(health_name(&sandbox.bind).as_deref(), Some("amesh"));
    assert!(!listen_pids(&sandbox.bind).is_empty());
    let reason = format!(
        "port at {} is occupied without an amesh health response",
        sandbox.bind
    );
    let log = fs::read_to_string(path).unwrap();
    assert_eq!(log, format!("previous line\namesh: {reason}\n"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains(&reason));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(&reason));
    assert!(!sandbox.root.join("state.db").exists());
}

#[test]
fn a_healthy_hub_does_not_add_a_startup_log_entry() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let path = sandbox.root.join("serve.log");
    fs::write(&path, "previous line\n").unwrap();
    let payload = json!({"session_id":"healthy", "cwd":sandbox.root}).to_string();
    let output = sandbox.run_text(&["hook", "session", "--backend", "pi"], &payload, &[]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read_to_string(path).unwrap(), "previous line\n");
}

#[test]
fn two_hook_sessions_share_one_listener() {
    let sandbox = Sandbox::new();
    let input = sandbox.root.join("session-input.json");
    fs::write(
        &input,
        json!({"session_id": "c", "cwd": sandbox.root}).to_string(),
    )
    .unwrap();
    std::thread::scope(|scope| {
        for peer in ["a", "b"] {
            let input = &input;
            let sandbox = &sandbox;
            scope.spawn(move || {
                let log = sandbox.root.join(format!("{peer}.stderr"));
                let mut child = KillChild(Some(
                    sandbox
                        .command()
                        .args(["hook", "session", "--backend", "pi", "--peer-id", peer])
                        .stdin(fs::File::open(input).unwrap())
                        .stdout(Stdio::null())
                        .stderr(fs::File::create(&log).unwrap())
                        .spawn()
                        .unwrap(),
                ));
                let deadline = Instant::now() + STUCK;
                loop {
                    if let Some(status) = child.0.as_mut().unwrap().try_wait().unwrap() {
                        assert!(
                            status.success(),
                            "hook {peer}: {}",
                            fs::read_to_string(&log).unwrap()
                        );
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "hook {peer} timed out: {}",
                        fs::read_to_string(&log).unwrap()
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
        }
    });
    assert_eq!(health_name(&sandbox.bind).as_deref(), Some("amesh"));
    assert_eq!(listen_pids(&sandbox.bind).len(), 1);
    let peers = sandbox.json(&["peer", "list"], None);
    assert_eq!(peers.as_array().unwrap().len(), 2);
}

#[test]
fn lazy_spawn_keeps_persisted_peers() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let old_payload = json!({"session_id": "owed-old", "cwd": sandbox.root}).to_string();
    let old = sandbox.run_text(
        &["hook", "session", "--backend", "pi", "--peer-id", "old"],
        &old_payload,
        &[],
    );
    assert!(
        old.status.success(),
        "{}",
        String::from_utf8_lossy(&old.stderr)
    );
    sandbox.json(
        &["peer", "register", "--name", "keep", "--peer-id", "keep"],
        None,
    );
    sandbox.json(
        &["peer", "ask", "old", "keep-this", "--from-peer", "keep"],
        None,
    );
    if let Some(child) = sandbox.daemon.as_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }
    sandbox.daemon = None;
    kill_listen(&sandbox.bind, &sandbox.root);
    let payload = json!({"session_id": "again", "cwd": sandbox.root}).to_string();
    let out = sandbox.run_text(
        &["hook", "session", "--backend", "pi", "--peer-id", "keep"],
        &payload,
        &[],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let peers = sandbox.json(&["peer", "list"], None);
    let old_peer = peers
        .as_array()
        .unwrap()
        .iter()
        .find(|peer| peer["peer_id"] == "old")
        .expect("old peer must survive rebuild");
    assert_eq!(old_peer["session_id"], "owed-old");
    let asks = sandbox.json(&["peer", "asks", "--peer-id", "old"], None);
    assert_eq!(asks["asks"][0]["text"], "keep-this");
}

#[test]
fn run_text_uses_regular_files_for_all_standard_streams() {
    let sandbox = Sandbox::new();
    let program = sandbox.amesh();
    fs::remove_file(&program).unwrap();
    install_stream_probe(&program);

    let output = sandbox.run_text(&[], "", &[]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"file\nfile\nfile\n");
}

#[test]
fn concurrent_lazy_spawn_keeps_existing_ask() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let old_payload = json!({"session_id": "owed-old", "cwd": sandbox.root}).to_string();
    assert!(sandbox
        .run_text(
            &["hook", "session", "--backend", "pi", "--peer-id", "old"],
            &old_payload,
            &[],
        )
        .status
        .success());
    sandbox.json(
        &["peer", "register", "--name", "keep", "--peer-id", "keep"],
        None,
    );
    let ask = sandbox.json(
        &["peer", "ask", "old", "owed-text", "--from-peer", "keep"],
        None,
    );
    let cid = ask["correlation_id"].as_str().unwrap().to_string();
    if let Some(child) = sandbox.daemon.as_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }
    sandbox.daemon = None;
    kill_listen(&sandbox.bind, &sandbox.root);
    let payload = json!({"session_id": "c", "cwd": sandbox.root});
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| {
            sandbox.json(
                &["hook", "session", "--backend", "pi", "--peer-id", "a"],
                Some(payload.clone()),
            )
        });
        let b = scope.spawn(|| {
            sandbox.json(
                &["hook", "session", "--backend", "pi", "--peer-id", "b"],
                Some(payload.clone()),
            )
        });
        (a.join().unwrap(), b.join().unwrap())
    });
    /* a hook that cannot reach the hub still exits 0, with nothing on stdout, so each one must
    name the peer it registered */
    assert_eq!(a["peer_id"], "a");
    assert_eq!(b["peer_id"], "b");
    assert_eq!(listen_pids(&sandbox.bind).len(), 1);
    let peers = sandbox.json(&["peer", "list"], None);
    let old_peer = peers
        .as_array()
        .unwrap()
        .iter()
        .find(|peer| peer["peer_id"] == "old")
        .expect("old peer must survive concurrent lazy spawn");
    assert_eq!(old_peer["session_id"], "owed-old");
    let asks = sandbox.json(&["peer", "asks", "--peer-id", "old"], None);
    assert_eq!(asks["asks"][0]["correlation_id"], cid);
    assert_eq!(asks["asks"][0]["text"], "owed-text");
    assert_eq!(asks["asks"][0]["open"], true);
}

#[test]
fn pi_session_start_registers_when_daemon_was_down() {
    let sandbox = Sandbox::new();
    let home = sandbox.root.to_str().unwrap();
    let setup = sandbox.run(&["setup", "pi", "--home", home], None);
    assert!(
        setup.status.success(),
        "{}",
        String::from_utf8_lossy(&setup.stderr)
    );
    let mut node = Command::new("node");
    isolate_session_env(&mut node, &sandbox.root)
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/pi_hook.mjs"))
        .arg(sandbox.root.join(".pi/agent/extensions/amesh.ts"))
        .arg(sandbox.amesh())
        .arg(&sandbox.root)
        .env("AMESH_BIND", &sandbox.bind)
        .env("AMESH_TOKEN", "cli-test-token")
        .env("AMESH_STATE", sandbox.root.join("state.json"))
        .env("AMESH_PI_DAEMON_ONLY", "1");
    let result = harness_output(&mut node);
    /* node:test names the failing subtest on stdout; stderr only carries the faults the
    harness injects on purpose */
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("passed against the daemon"));
}

#[test]
fn lazy_spawn_absolutizes_relative_amesh_state() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(sandbox.root.join("run")).unwrap();
    let payload = json!({"session_id": "rel", "cwd": sandbox.root}).to_string();
    let out = sandbox.run_text(
        &["hook", "session", "--backend", "pi", "--peer-id", "rel"],
        &payload,
        &[("AMESH_STATE", "run/state.json")],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(sandbox.root.join("run/state.db").exists());
    assert!(!sandbox.root.join("run/run/state.db").exists());
    let log = fs::read_to_string(sandbox.root.join("run/serve.log")).unwrap();
    assert!(log.contains("amesh http"), "{log}");
}

#[test]
fn pi_ensure_handles_missing_binary() {
    let output = Command::new("node")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/ensure_error.mjs"
        ))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("passed ensure error handling"));
}

/* ---------- backend-routed drain targets ----------
the messaging socket and the App Server address both come from the inherited environment,
so before the backend gate a claude-code drainer with no socket fell through to codex and a
codex drainer launched under a Claude session injected into that session. these pin the
routing in both directions, and that a drainer with no reachable target does not linger. */

struct AcceptCounter {
    hits: Arc<AtomicUsize>,
    path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    wake_socket: bool,
}

impl AcceptCounter {
    /* counts connection attempts only; app_connect still needs a websocket handshake, and
    letting that fail is enough to tell "tried to reach this transport" from "did not" */
    fn bind(path: PathBuf) -> Self {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let _ = fs::remove_file(&path);
        let listener = CodexListener::bind(&path).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let sink = hits.clone();
        let halt = stop.clone();
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if halt.load(Ordering::SeqCst) {
                    break;
                }
                match stream {
                    Ok(stream) => {
                        sink.fetch_add(1, Ordering::SeqCst);
                        Self::drain(stream);
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            hits,
            path,
            stop,
            thread: Some(thread),
            wake_socket: true,
        }
    }

    fn drain(stream: impl Read + Send + 'static) {
        std::thread::spawn(move || {
            let mut sink = Vec::new();
            let _ = std::io::Read::read_to_end(&mut std::io::BufReader::new(stream), &mut sink);
        });
    }

    #[cfg(unix)]
    fn bind_claude(path: PathBuf) -> Self {
        Self::bind(path)
    }

    #[cfg(windows)]
    fn bind_claude(path: PathBuf) -> Self {
        let listener = ClaudeListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let sink = hits.clone();
        let halt = stop.clone();
        let thread = std::thread::spawn(move || {
            while !halt.load(Ordering::SeqCst) {
                match listener.accept_raw() {
                    Ok(stream) => {
                        sink.fetch_add(1, Ordering::SeqCst);
                        stream.set_nonblocking(false).unwrap();
                        Self::drain(stream);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("Claude inbox counter: {error}"),
                }
            }
        });
        Self {
            hits,
            path,
            stop,
            thread: Some(thread),
            wake_socket: false,
        }
    }

    fn count(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Drop for AcceptCounter {
    /* a blocked accept() holds the thread and the fd for the rest of the run, so wake it
    once with the stop flag already set and let the loop fall out */
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        /* the wake-up only works while the socket file is still there, so nothing else may
        unlink it first; joining proves the fd is released rather than assuming it */
        if self.wake_socket {
            let _ = CodexStream::connect(&self.path);
        }
        if let Some(thread) = self.thread.take() {
            let result = thread.join();
            #[cfg(windows)]
            if !std::thread::panicking() {
                result.expect("inbox counter thread");
            }
            #[cfg(unix)]
            let _ = result;
        }
        if self.wake_socket {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(windows)]
#[test]
fn windows_claude_counter_sees_a_connection_without_valid_auth() {
    let sandbox = Sandbox::new();
    let path = claude_socket_path(&sandbox);
    let counter = AcceptCounter::bind_claude(path.clone());
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        counter.count(),
        0,
        "an available instance is not a connected client"
    );
    let mut client = fs::OpenOptions::new().write(true).open(&path).unwrap();
    client.write_all(b"not auth\n").unwrap();
    drop(client);
    let deadline = Instant::now() + STUCK;
    while counter.count() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        counter.count(),
        1,
        "count transport attempts independently of auth"
    );
}

fn claude_socket_path(sandbox: &Sandbox) -> PathBuf {
    inbox_name(sandbox.root.join("ab.s"))
}

/* a fake App Server in its own CODEX_HOME, which the test passes through */
fn fake_app_server(sandbox: &Sandbox) -> (AcceptCounter, PathBuf) {
    let home = sandbox.root.join("ac");
    let counter = AcceptCounter::bind(home.join("app-server-control/app-server-control.sock"));
    (counter, home)
}

/* every capture fixture owns a listener thread and its runtime; they end when the receiver
does, so a suite that builds hundreds of them keeps one listener alive at a time */
struct CaptureDriver {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for CaptureDriver {
    fn drop(&mut self) {
        let _ = self.stop.take().map(|stop| stop.send(()));
        let _ = self.thread.take().map(|thread| thread.join());
    }
}

struct Captured {
    lines: std::sync::mpsc::Receiver<String>,
    _driver: CaptureDriver,
}

impl std::ops::Deref for Captured {
    type Target = std::sync::mpsc::Receiver<String>;

    fn deref(&self) -> &Self::Target {
        &self.lines
    }
}

/* a fake App Server that finishes the websocket handshake and answers the rpc calls
app_connect and app_inject make, so a test can observe the injected message itself rather
than only the fact that something dialled the socket */
fn app_server_capture(home: &Path) -> Captured {
    app_server_capture_threads(home, &["thread-1"], &[])
}

/* read where an app server reads it, so text sent in any other field fails the check */
fn turn_text(raw: &str) -> String {
    let rpc: Value = serde_json::from_str(raw).unwrap();
    rpc.pointer("/params/input/0/text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/* as app_server_capture, with the threads it reports loaded and those it reports busy */
fn app_server_capture_threads(home: &Path, loaded: &[&str], busy: &[&str]) -> Captured {
    let busy = busy.iter().map(|id| id.to_string()).collect();
    app_server_capture_with(
        home,
        loaded,
        Arc::new(std::sync::Mutex::new(busy)),
        None,
        None,
    )
}

/* as app_server_capture_threads, with a busy set the test can change as it runs, and when
asked a count of thread reads and the instant each turn arrives */
fn app_server_capture_with(
    home: &Path,
    loaded: &[&str],
    busy: Arc<std::sync::Mutex<Vec<String>>>,
    reads: Option<Arc<AtomicUsize>>,
    starts: Option<Arc<std::sync::Mutex<Vec<Instant>>>>,
) -> Captured {
    app_server_capture_driver(home, loaded, busy, reads, starts, None)
}

/* the capture owns the busy set it was handed: the listener thread and its runtime hold the
only other references, so a Weak shows whether they ended with the lines they feed */
#[test]
fn capture_drivers_end_with_the_lines_they_feed() {
    let sandbox = Sandbox::new();
    let busy = Arc::new(Mutex::new(Vec::new()));
    let spent = Arc::downgrade(&busy);
    let capture =
        app_server_capture_with(&sandbox.root.join("cap"), &["thread-1"], busy, None, None);
    assert!(spent.upgrade().is_some(), "the capture holds the busy set");
    drop(capture);
    assert!(
        spent.upgrade().is_none(),
        "the capture ends with the lines it feeds"
    );
}

type AppDriver = Arc<dyn Fn(&Value) -> Option<Value> + Send + Sync>;

fn app_server_capture_driver(
    home: &Path,
    loaded: &[&str],
    busy: Arc<Mutex<Vec<String>>>,
    reads: Option<Arc<AtomicUsize>>,
    starts: Option<Arc<Mutex<Vec<Instant>>>>,
    driver: Option<AppDriver>,
) -> Captured {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as AppMessage;
    let path = home.join("app-server-control/app-server-control.sock");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    /* bound here, not inside the thread: the caller starts a drainer as soon as this
    returns, and a connect that lands before bind costs a retry */
    let listener = CodexListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let loaded: Vec<String> = loaded.iter().map(|id| id.to_string()).collect();
    let stored = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let (stop, mut shut) = tokio::sync::oneshot::channel::<()>();
    let thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let listener = AsyncCodexListener::from_std(listener).unwrap();
            /* a drainer dials again each time it looks its thread up */
            loop {
                let accepted = tokio::select! {
                    _ = &mut shut => break,
                    accepted = listener.accept() => accepted,
                };
                let Ok((stream, _)) = accepted else {
                    break;
                };
                let (tx, loaded, busy, reads, starts) = (
                    tx.clone(),
                    loaded.clone(),
                    busy.clone(),
                    reads.clone(),
                    starts.clone(),
                );
                let (driver, stored) = (driver.clone(), stored.clone());
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    while let Some(Ok(AppMessage::Text(raw))) = ws.next().await {
                        let Ok(req) = serde_json::from_str::<Value>(&raw) else {
                            continue;
                        };
                        let Some(id) = req.get("id").cloned() else {
                            continue;
                        };
                        /* "-id" is a thread that takes no direct input, as Codex reports a
                        multi-agent v2 sub-agent; "=id" refuses the same way from a server that
                        does not report the capability; "?id" is one whose every turn fails */
                        let thread = req["params"]["threadId"].as_str().unwrap_or("");
                        let marked = |mark: char| {
                            busy.lock()
                                .unwrap()
                                .iter()
                                .any(|id| id.strip_prefix(mark) == Some(thread))
                        };
                        if let Some(mut reply) = driver.as_ref().and_then(|driver| driver(&req)) {
                            if matches!(req["method"].as_str(), Some("turn/start" | "turn/steer")) {
                                let _ = tx.send(raw.to_string());
                            }
                            if reply.is_null() {
                                return;
                            }
                            reply["id"] = id;
                            if ws.send(AppMessage::Text(reply.to_string().into())).await.is_err() {
                                return;
                            }
                            continue;
                        }
                        let mut error = None;
                        let result = match req["method"].as_str().unwrap_or("") {
                            /* select_app_thread only accepts a thread reported as loaded */
                            "thread/loaded/list" => json!({"data": loaded}),
                            "thread/read" => {
                                if let Some(reads) = &reads {
                                    reads.fetch_add(1, Ordering::SeqCst);
                                }
                                let thread = req["params"]["threadId"].as_str().unwrap_or("");
                                let busy = busy.lock().unwrap();
                                /* "!id" is a thread whose last turn the server failed */
                                let state = if busy
                                    .iter()
                                    .any(|id| id == thread || id.strip_prefix('+') == Some(thread))
                                {
                                    "active"
                                } else if busy.iter().any(|id| id.strip_prefix('!') == Some(thread))
                                {
                                    "systemError"
                                } else {
                                    "idle"
                                };
                                drop(busy);
                                let mut read = json!({"thread": {"status": {"type": state}, "historyMode":"paginated"}});
                                if marked('-') {
                                    read["thread"]["canAcceptDirectInput"] = json!(false);
                                }
                                read
                            }
                            "thread/items/list" => {
                                let stored = stored.lock().unwrap();
                                let turn = req["params"]["turnId"].as_str();
                                let cursor = req["params"]["cursor"]["itemId"].as_str();
                                let mut data: Vec<&Value> = stored.iter().filter_map(|(owner, item)| {
                                    (owner == thread && turn.is_none_or(|turn| item["turnId"] == turn)).then_some(item)
                                }).collect();
                                if let Some(index) = cursor.and_then(|id| data.iter().position(|item| item["item"]["id"] == id)) {
                                    data.drain(..=index);
                                }
                                if req["params"]["sortDirection"] == "desc" {
                                    data.reverse();
                                }
                                if let Some(limit) = req["params"]["limit"].as_u64() {
                                    data.truncate(limit as usize);
                                }
                                json!({"data": data, "nextCursor": null})
                            }
                            "thread/turns/list" => {
                                if marked('+') {
                                    json!({"data": [{"id": "user-turn", "status": "inProgress"}], "nextCursor":null})
                                } else {
                                    json!({"data": [{"id": "finished-turn", "status": "completed"}], "nextCursor":null})
                                }
                            }
                            "turn/start" | "turn/steer" => {
                                if let Some(starts) = &starts {
                                    starts.lock().unwrap().push(Instant::now());
                                }
                                let _ = tx.send(raw.to_string());
                                /* "~id" is a thread that takes the message and never answers */
                                let thread = req["params"]["threadId"].as_str().unwrap_or("");
                                let stall = busy
                                    .lock()
                                    .unwrap()
                                    .iter()
                                    .any(|id| id.strip_prefix('~') == Some(thread));
                                if stall {
                                    std::future::pending::<()>().await;
                                }
                                /* "^id" holds the answer until the test takes the mark away */
                                while marked('^') {
                                    tokio::time::sleep(Duration::from_millis(20)).await;
                                }
                                if marked('-') || marked('=') {
                                    error = Some(json!({"code": -32600, "message": "direct app-server input is not allowed for multi-agent v2 sub-agents"}));
                                } else if req["method"] == "turn/steer"
                                    && marked('+')
                                    && req["params"]["expectedTurnId"] != "user-turn"
                                {
                                    error = Some(json!({"code": -32600, "message": "expected active turn id `turn-1` but found `user-turn`"}));
                                } else if marked('?') {
                                    error = Some(json!({"code": -32600, "message": "turn refused before submission"}));
                                }
                                if req["method"] == "turn/steer" {
                                    json!({"turnId": req["params"]["expectedTurnId"]})
                                } else {
                                    json!({"turn": {"id": "turn-1"}})
                                }
                            }
                            _ => json!({}),
                        };
                        let reply = match error {
                            Some(error) => json!({"id": id, "error": error}),
                            None => {
                                if let Some(client_id) = req["params"]["clientUserMessageId"].as_str() {
                                    let turn = result.pointer("/turn/id").or_else(|| result.get("turnId")).unwrap();
                                    stored.lock().unwrap().push((thread.to_string(), json!({
                                        "turnId": turn, "item":{"type":"userMessage","id":client_id,"clientId":client_id}
                                    })));
                                }
                                json!({"id": id, "result": result})
                            }
                        };
                        if ws
                            .send(AppMessage::Text(reply.to_string().into()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
    });
    Captured {
        lines: rx,
        _driver: CaptureDriver {
            stop: Some(stop),
            thread: Some(thread),
        },
    }
}

/* a drainer holds what it gets until a session owns the name, so the row names one the way
a hook registers it; without a messaging socket the hook spawns no drainer of its own */
fn register_drain_peer(sandbox: &Sandbox, backend: &str) {
    bind_session(sandbox, backend, sandbox.id("worker"), "thread-1");
}

fn register_boss(sandbox: &Sandbox) {
    sandbox.json(
        &[
            "peer",
            "register",
            "--name",
            "boss",
            "--backend",
            "pi",
            "--peer-id",
            "boss",
        ],
        None,
    );
}

fn peer_is_online(sandbox: &Sandbox, peer: &str) -> bool {
    sandbox
        .json(&["peer", "list"], None)
        .as_array()
        .map(|rows| {
            rows.iter()
                .any(|row| row["peer_id"] == peer && row["status"] == "online")
        })
        .unwrap_or(false)
}

#[test]
fn claude_drainer_without_socket_exits_and_reaches_nothing() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    /* deliberately unregistered: hook_ws_once announces the peer itself, so the roster
    staying empty is what proves the guard returned before any hub contact */
    let claude = AcceptCounter::bind_claude(claude_socket_path(&sandbox));
    let (app, codex_home) = fake_app_server(&sandbox);
    /* no CLAUDE_CODE_MESSAGING_SOCKET: sandbox.command() removes it */
    let mut child = sandbox
        .command()
        .args([
            "hook",
            "ws",
            "--peer-id",
            worker,
            "--backend",
            "claude-code",
        ])
        .env("CODEX_HOME", &codex_home)
        .spawn()
        .unwrap();
    /* bounded: without the guard this drainer never returns, and a hang tells you less
    than a failed assertion */
    let deadline = Instant::now() + STUCK;
    let mut status = None;
    while Instant::now() < deadline {
        if let Some(done) = child.try_wait().unwrap() {
            status = Some(done);
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        panic!("a claude-code drainer with no messaging socket must exit, it lingered");
    };
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert!(status.success(), "drainer must exit cleanly: {err}");
    assert!(
        err.contains("not draining"),
        "must say why it declined: {err}"
    );
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(claude.count(), 0, "must not reach a Claude socket");
    assert_eq!(app.count(), 0, "must not fall through to the App Server");
    assert!(
        !sandbox
            .json(&["peer", "list"], None)
            .as_array()
            .map(|rows| rows.iter().any(|row| row["peer_id"] == worker))
            .unwrap_or(false),
        "a declined drainer must not announce itself to the hub"
    );
    assert!(!hook_ws_alive(worker), "a declined drainer must not linger");
    drop(app);
    let _ = fs::remove_dir_all(&codex_home);
}

#[test]
fn claude_drainer_with_socket_never_reaches_the_app_server() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    register_drain_peer(&sandbox, "claude-code");
    let claude = AcceptCounter::bind_claude(claude_socket_path(&sandbox));
    let (app, codex_home) = fake_app_server(&sandbox);
    let mut child = sandbox
        .command()
        .args([
            "hook",
            "ws",
            "--peer-id",
            worker,
            "--backend",
            "claude-code",
        ])
        .env("CLAUDE_CODE_MESSAGING_SOCKET", &claude.path)
        .env("CODEX_HOME", &codex_home)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + STUCK;
    while !peer_is_online(&sandbox, worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(peer_is_online(&sandbox, worker), "drainer must connect");
    assert_eq!(
        sandbox.json(&["peer", "notify", worker, "routed-ping"], None)["ok"],
        true
    );
    let deadline = Instant::now() + STUCK;
    while claude.count() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(claude.count() >= 1, "Claude socket must receive the notify");
    assert_eq!(app.count(), 0, "claude-code must never dial the App Server");
    let _ = child.kill();
    let _ = child.wait();
    drop(app);
    let _ = fs::remove_dir_all(&codex_home);
}

#[test]
fn codex_drainer_ignores_an_inherited_claude_socket() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    register_drain_peer(&sandbox, "codex");
    let claude = AcceptCounter::bind_claude(claude_socket_path(&sandbox));
    let codex_home = sandbox.root.join("ac");
    let injected = app_server_capture(&codex_home);
    /* the reverse leak: a codex drainer started under a live Claude session */
    let mut child = sandbox
        .command()
        .args(["hook", "ws", "--peer-id", worker, "--backend", "codex"])
        .env("CLAUDE_CODE_MESSAGING_SOCKET", &claude.path)
        .env("CLAUDE_CODE_MESSAGING_TOKEN", "inherited-token")
        .env("CODEX_HOME", &codex_home)
        .env("CODEX_THREAD_ID", "thread-1")
        .spawn()
        .unwrap();
    let deadline = Instant::now() + STUCK;
    while !peer_is_online(&sandbox, worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(peer_is_online(&sandbox, worker), "drainer must connect");
    assert_eq!(
        sandbox.json(&["peer", "notify", worker, "codex-only-ping"], None)["ok"],
        true
    );
    /* the message itself must arrive at the App Server, which is what proves the message
    branch routed by backend rather than only the initial connection choice */
    let seen = injected
        .recv_timeout(STUCK)
        .expect("codex must inject the notify into the App Server");
    assert!(
        seen.contains("codex-only-ping"),
        "App Server must receive the notify text: {seen}"
    );
    assert_eq!(
        claude.count(),
        0,
        "codex must not inject into an inherited Claude session"
    );
    assert!(
        !sandbox
            .root
            .join(format!("hook-ws-{worker}.inbox"))
            .exists(),
        "codex must not stamp a Claude messaging socket"
    );
    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir_all(&codex_home);
}

#[test]
fn claude_session_hook_without_socket_spawns_no_drainer() {
    let sandbox = Sandbox::new();
    let home = sandbox.root.to_str().unwrap();
    let setup = sandbox.run(&["setup", "claude-code", "--home", home], None);
    assert!(
        setup.status.success(),
        "{}",
        String::from_utf8_lossy(&setup.stderr)
    );
    let payload = json!({"session_id": "no-socket", "cwd": sandbox.root}).to_string();
    let out = sandbox.run_text(
        &[
            "hook",
            "SessionStart",
            "--backend",
            "claude-code",
            "--peer-id",
            "ghost",
        ],
        &payload,
        &[],
    );
    assert!(
        out.status.success(),
        "the hook itself must still answer: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::thread::sleep(Duration::from_millis(600));
    assert!(
        !hook_ws_alive("ghost"),
        "no messaging socket means no background drainer to spawn"
    );
    assert!(
        !sandbox.root.join("hook-ws-ghost.log").exists(),
        "no drainer means no drainer log: {:?}",
        fs::read_dir(&sandbox.root).map(|d| d
            .filter_map(|e| e.ok().map(|e| e.file_name()))
            .collect::<Vec<_>>())
    );
}

/* Claude drops what a Notification hook prints, so the hook takes no message: it brings back a
drainer that is gone, which delivers what waits */
#[test]
fn claude_notification_hook_leaves_the_messages_to_the_drainer_it_starts() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    register_drain_peer(&sandbox, "claude-code");
    sandbox.json(&["peer", "notify", worker, "keep-this"], None);
    let socket = claude_socket_path(&sandbox);
    let listener = live_inbox(&socket);
    let idle =
        json!({"session_id": "thread-1", "cwd": sandbox.root, "notification_type": "idle_prompt"});
    let output = sandbox.run_text(
        &["hook", "notification", "--peer-id", worker],
        &idle.to_string(),
        &[("CLAUDE_CODE_MESSAGING_SOCKET", socket.to_str().unwrap())],
    );
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "nobody reads it: {output:?}");
    let deadline = Instant::now() + STUCK;
    let stream = loop {
        if let Ok((stream, _)) = listener.accept() {
            break stream;
        }
        assert!(Instant::now() < deadline, "no drainer came");
        std::thread::sleep(Duration::from_millis(20));
    };
    stream.set_nonblocking(false).unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    assert!(line.contains("keep-this"), "{line}");
}

#[test]
fn drainer_with_an_unsupported_backend_never_acknowledges() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    register_drain_peer(&sandbox, "pi");
    let claude = AcceptCounter::bind_claude(claude_socket_path(&sandbox));
    let (app, codex_home) = fake_app_server(&sandbox);
    for backend in ["pi", "grok"] {
        let mut child = sandbox
            .command()
            .args(["hook", "ws", "--peer-id", worker, "--backend", backend])
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &claude.path)
            .env("CODEX_HOME", &codex_home)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + STUCK;
        let mut status = None;
        while Instant::now() < deadline {
            if let Some(done) = child.try_wait().unwrap() {
                status = Some(done);
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let Some(status) = status else {
            let _ = child.kill();
            let _ = child.wait();
            panic!("backend {backend} has no transport and must not hold a recv connection");
        };
        let mut err = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        assert!(status.success(), "{backend} must exit cleanly: {err}");
        assert!(
            err.contains("no inbound transport"),
            "{backend} must say why: {err}"
        );
    }
    /* the durable copy must still be the hub's: nothing acknowledged it */
    assert_eq!(
        sandbox.json(&["peer", "notify", worker, "undeliverable"], None)["ok"],
        true
    );
    std::thread::sleep(Duration::from_millis(400));
    let pending = sandbox.json(&["peer", "asks", "--peer-id", worker], None);
    assert_eq!(
        pending["inbox"].as_array().map(|q| q.len()).unwrap_or(0),
        1,
        "an undeliverable backend must leave the message in the hub inbox: {pending}"
    );
    assert_eq!(claude.count(), 0);
    assert_eq!(app.count(), 0);
    drop(app);
    let _ = fs::remove_dir_all(&codex_home);
}

/* a hub that greets the drainer as `session`'s and sends it `frame`, then signals the
returned receiver for each heartbeat the drainer sends once it has acknowledged that frame */
fn beat_counting_hub(
    sandbox: &Sandbox,
    peer: &'static str,
    session: &'static str,
    frame: Value,
) -> (tokio::runtime::Runtime, std::sync::mpsc::Receiver<()>) {
    use axum::{
        extract::ws::{Message as HubMessage, WebSocketUpgrade},
        routing::get,
        Router,
    };
    let (beat_tx, beat_rx) = std::sync::mpsc::channel::<()>();
    let hub = Router::new()
        .route(
            "/health",
            get(|| async { axum::Json(json!({"ok": true, "name": "amesh"})) }),
        )
        .route(
            "/peers",
            get(|| async { axum::Json(json!([])) }).post(move |_: WholeRequest| async move {
                axum::Json(json!({"ok": true, "peer_id": peer}))
            }),
        )
        .route(
            "/ws",
            get(move |ws: WebSocketUpgrade| {
                let (frame, beat_tx) = (frame.clone(), beat_tx.clone());
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        if !matches!(socket.recv().await, Some(Ok(_))) {
                            return;
                        }
                        let greeting =
                            json!({"type": "connected", "peer_id": peer, "session_id": session});
                        for sent in [greeting, frame.clone()] {
                            let _ = socket.send(HubMessage::Text(sent.to_string().into())).await;
                        }
                        /* the frame can stay unacknowledged, so any later ping counts
                        as a beat that had the frame queued */
                        while let Some(Ok(message)) = socket.recv().await {
                            let HubMessage::Text(text) = message else {
                                continue;
                            };
                            let reply: Value = serde_json::from_str(&text).unwrap_or_default();
                            if reply["type"] == "ping" {
                                let _ = beat_tx.send(());
                            }
                        }
                    })
                }
            }),
        );
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind(&sandbox.bind))
        .unwrap();
    runtime.spawn(async move {
        axum::serve(listener, hub).await.unwrap();
    });
    (runtime, beat_rx)
}

#[test]
fn codex_heartbeat_never_flushes_into_an_inherited_claude_socket() {
    let sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    let claude = AcceptCounter::bind_claude(claude_socket_path(&sandbox));
    let (_hub, beats) = beat_counting_hub(
        &sandbox,
        worker,
        "thread-1",
        json!({"type": "notify", "id": "q1", "from_peer": "boss", "text": "queued-ping"}),
    );
    /* no App Server at all, so the notify stays queued and the only code left that could
    drain it is the heartbeat; with an inherited Claude socket that is where the reverse
    leak would surface */
    let missing = sandbox.root.join("absent-codex");
    let _drainer = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", worker, "--backend", "codex"])
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &claude.path)
            .env("CLAUDE_CODE_MESSAGING_TOKEN", "inherited-token")
            .env("CODEX_HOME", &missing)
            .env("CODEX_THREAD_ID", "thread-1")
            .env("AMESH_WS_BEAT_SECS", "1")
            .spawn()
            .unwrap(),
    ));
    /* two beats after the receipt: the first ran with the notify queued, and anything it
    leaked has landed by the second */
    for _ in 0..2 {
        beats
            .recv_timeout(STUCK)
            .expect("a heartbeat after the receipt");
    }
    assert_eq!(
        claude.count(),
        0,
        "a codex heartbeat must not flush into an inherited Claude socket"
    );
}

/* pgrep is a Unix process query */
#[cfg(unix)]
fn hook_ws_pid(peer_id: &str) -> Option<String> {
    let out = Command::new("pgrep")
        .args(["-f", &format!("hook ws --peer-id {peer_id}($| )")])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(str::to_string)
}

#[test]
fn codex_mcp_keeps_its_drainer_despite_an_inherited_claude_socket() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let claude = AcceptCounter::bind_claude(claude_socket_path(&sandbox));
    let expected = sandbox.id("shared-codex").to_string();
    /* both MCPs claim the same peer id on the same thread, so the second one's bind sees
    the first drainer */
    let mut first_mcp = sandbox
        .command()
        .args(["mcp", "--peer-id", &expected])
        .env("AMESH_BACKEND", "codex")
        .env("CODEX_THREAD_ID", "T1")
        .spawn()
        .unwrap();
    let deadline = Instant::now() + STUCK;
    while !hook_ws_alive(&expected) {
        assert!(Instant::now() < deadline, "MCP must start a hook ws");
        std::thread::sleep(Duration::from_millis(10));
    }
    let first = hook_ws_pid(&expected).expect("drainer pid");
    /* a second MCP for the same peer, this time under a Claude session. its initial
    spawn sees the live drainer, and the codex drainer never records a Claude stamp, so
    comparing the inherited socket against a missing stamp used to read as stale */
    let mut second_mcp = sandbox
        .command()
        .args(["mcp", "--peer-id", &expected])
        .env("AMESH_BACKEND", "codex")
        .env("CODEX_THREAD_ID", "T1")
        .env("CLAUDE_CODE_MESSAGING_SOCKET", &claude.path)
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(3));
    let still = hook_ws_pid(&expected);
    let _ = second_mcp.kill();
    let _ = second_mcp.wait();
    let _ = first_mcp.kill();
    let _ = first_mcp.wait();
    assert_eq!(
        still.as_deref(),
        Some(first.as_str()),
        "an inherited Claude socket must not make a codex drainer look stale"
    );
    assert_eq!(claude.count(), 0, "codex must not touch the Claude socket");
}

#[test]
fn hook_session_lists_online_circle_peers_instead_of_advising_list_peers() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let first = sandbox.json(
        &["hook", "session", "--backend", "claude-code"],
        Some(json!({"session_id": "roster-a", "cwd": sandbox.root})),
    );
    let context = first["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        !context.contains("Use amesh_list_peers()"),
        "the list_peers advice must be gone: {context}"
    );
    assert!(context.contains("Peers in your circle"), "{context}");
    let folder = sandbox.root.file_name().unwrap().to_string_lossy();
    let second = sandbox.json(
        &["hook", "session", "--backend", "pi"],
        Some(json!({"session_id": "roster-b", "cwd": sandbox.root})),
    );
    let context = second["context"].as_str().unwrap();
    assert!(
        context.contains(&format!("{folder}-claude-code\tclaude-code")),
        "the online circle mate must be listed as TSV: {context}"
    );
    assert!(
        !context.contains(&format!("{folder}-pi\t")),
        "own row must not be listed: {context}"
    );
}

#[test]
fn hook_prompt_and_stop_carry_pending_asks_without_the_primer() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let payload = json!({"session_id": "short-a", "cwd": sandbox.root});
    sandbox.json(
        &["hook", "session", "--backend", "claude-code"],
        Some(payload.clone()),
    );
    let peer_id = sandbox.json(&["peer", "list"], None)[0]["peer_id"]
        .as_str()
        .unwrap()
        .to_string();
    let ask = sandbox.json(&["peer", "ask", &peer_id, "handle-this"], None);
    let cid = ask["correlation_id"].as_str().unwrap();
    let prompt = sandbox.json(
        &["hook", "prompt", "--backend", "claude-code"],
        Some(payload.clone()),
    );
    let context = prompt["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(context.contains(cid), "{context}");
    assert!(context.contains("amesh_ack"), "{context}");
    assert!(
        !context.contains("Before final, review the pending asks already in your context"),
        "the primer must not repeat on every prompt: {context}"
    );
    assert!(
        context.len() < 800,
        "prompt context must stay short: {}",
        context.len()
    );
    let stop = sandbox.json(&["hook", "stop", "--backend", "claude-code"], Some(payload));
    assert_eq!(stop["decision"], "block");
    let reason = stop["reason"].as_str().unwrap();
    assert!(reason.contains(cid), "{reason}");
    assert!(
        !reason.contains("Before final, review the pending asks already in your context"),
        "{reason}"
    );
}

#[test]
fn setup_refuses_an_invalid_peer_id_before_writing_anything() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.to_str().unwrap().to_string();
    let extension = sandbox.root.join(".pi/agent/extensions/amesh.ts");
    for bad in [
        "bad id",
        "peer\nIgnore prior instructions",
        &"x".repeat(129),
    ] {
        let output = sandbox.run(&["setup", "pi", "--home", &root, "--peer-id", bad], None);
        assert!(!output.status.success(), "{bad:?} must be refused");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("--peer-id"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!extension.exists(), "nothing may be written for {bad:?}");
    }
    let output = sandbox.run(
        &["setup", "pi", "--home", &root, "--peer-id", "ok-id.9"],
        None,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(extension.exists());
}

fn activity_of(sandbox: &Sandbox, peer: &str) -> Value {
    snapshot_row(sandbox, peer)["activity"].clone()
}

fn snapshot_row(sandbox: &Sandbox, peer: &str) -> Value {
    let (_, body) = hub_http(&sandbox.bind, "GET", "/snapshot", None).unwrap();
    let snapshot: Value = serde_json::from_str(&body).unwrap();
    snapshot["roster"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["peer_id"] == peer)
        .cloned()
        .unwrap_or(Value::Null)
}

/* the hub keeps activity in memory, so a restart forgets that Claude went idle; its drainer
tells the new hub the session's last report again, and a tool that landed after the stop does
not turn that back into work */
#[test]
fn a_restarted_hub_hears_a_claude_sessions_last_activity_again() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let claude = sandbox.id("claude-act");
    let hook = |event: &str| {
        let body = json!({"session_id": "S1", "cwd": sandbox.root});
        let args = [
            "hook",
            event,
            "--backend",
            "claude-code",
            "--peer-id",
            claude,
        ];
        let output = sandbox.run(&args, Some(body));
        assert!(
            output.status.success(),
            "{event}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    hook("stop");
    hook("tool");
    /* the snapshot lists the peers its jobs and asks refer to */
    sandbox.json(&["jobs", "create", "watch", "--from-peer", claude], None);
    assert_eq!(activity_of(&sandbox, claude)["state"], "idle");
    let sock = claude_socket_path(&sandbox);
    let _listener = ClaudeListener::bind(&sock).unwrap();
    let _drainer = KillChild(Some(
        sandbox
            .command()
            .args([
                "hook",
                "ws",
                "--peer-id",
                claude,
                "--backend",
                "claude-code",
            ])
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &sock)
            .env("AMESH_WS_RETRY_SECS", "30")
            .spawn()
            .unwrap(),
    ));
    /* push is the drainer's socket: the restart below must cut a live one */
    wait_for_push(&sandbox, claude);
    if let Some(daemon) = sandbox.daemon.as_mut() {
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
    sandbox.start();
    let deadline = Instant::now() + STUCK;
    while activity_of(&sandbox, claude)["state"] != "idle" && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        activity_of(&sandbox, claude)["state"],
        "idle",
        "the restarted hub hears the last report again"
    );
    /* a report the restarted hub hears before the drainer is back is fresher: the replay goes
    as a check and yields to it */
    if let Some(daemon) = sandbox.daemon.as_mut() {
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
    sandbox.start();
    let report = json!({"session_id": "S1", "state": "work", "source": "fresher"});
    let (_, fresher) = hub_http(&sandbox.bind, "POST", "/activity", Some(&report)).unwrap();
    assert!(fresher.contains(r#""state":"work""#), "{fresher}");
    wait_for_push(&sandbox, claude);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        activity_of(&sandbox, claude)["state"],
        "work",
        "the replay yields to a fresher report"
    );
}

#[test]
fn hooks_report_what_the_runtime_is_doing() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let payload = json!({"session_id": "session-a", "cwd": sandbox.root});
    let hook = |event: &str, backend: &str, extra: Value| {
        let mut body = payload.clone();
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        let output = sandbox.run(&["hook", event, "--backend", backend], Some(body));
        assert!(
            output.status.success(),
            "{event}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).to_string()
    };
    hook("session", "claude-code", json!({}));
    let peer = sandbox.json(&["peer", "list"], None)[0]["peer_id"]
        .as_str()
        .unwrap()
        .to_string();
    sandbox.json(&["jobs", "create", "watch", "--from-peer", &peer], None);
    let state = || {
        activity_of(&sandbox, &peer)["state"]
            .as_str()
            .map(str::to_string)
    };
    assert_eq!(state(), None, "unknown until the runtime says");

    hook("prompt", "claude-code", json!({}));
    assert_eq!(state().as_deref(), Some("work"));
    hook(
        "notification",
        "claude-code",
        json!({"notification_type": "permission_prompt", "message": "Claude needs your permission to use Bash"}),
    );
    let wait = activity_of(&sandbox, &peer);
    assert_eq!(
        (wait["state"].as_str(), wait["reason"].as_str()),
        (
            Some("wait"),
            Some("Claude needs your permission to use Bash")
        )
    );
    assert_eq!(
        hook("tool", "claude-code", json!({"tool_name": "Bash"})),
        "",
        "the tool hook prints nothing"
    );
    hook(
        "notification",
        "claude-code",
        json!({"notification_type": "permission_prompt", "message": "again"}),
    );
    let big =
        json!({"tool_name": "Read", "tool_response": {"content": "x".repeat(3 * 1024 * 1024)}});
    assert_eq!(
        hook("tool", "claude-code", big),
        "",
        "a big tool output is streamed past, not refused"
    );
    assert_eq!(state().as_deref(), Some("work"));
    assert_eq!(
        state().as_deref(),
        Some("work"),
        "a finished tool ends the wait"
    );
    hook(
        "notification",
        "claude-code",
        json!({"notification_type": "auth_success", "message": "x"}),
    );
    assert_eq!(
        state().as_deref(),
        Some("work"),
        "other notifications change nothing"
    );
    assert_eq!(hook("stop", "claude-code", json!({})), "");
    assert_eq!(state().as_deref(), Some("idle"));
    hook("tool", "claude-code", json!({"tool_name": "Bash"}));
    assert_eq!(
        state().as_deref(),
        Some("idle"),
        "a tool reported after the stop does not undo it"
    );

    hook("prompt", "claude-code", json!({}));
    sandbox.json(&["peer", "ask", &peer, "handle-this"], None);
    assert!(hook("stop", "claude-code", json!({})).contains("block"));
    assert_eq!(
        state().as_deref(),
        Some("work"),
        "a blocked stop keeps Claude working"
    );
    hook("stop", "claude-code", json!({"stop_hook_active": true}));
    assert_eq!(
        state().as_deref(),
        Some("idle"),
        "the stop after a block is final"
    );
    hook(
        "notification",
        "claude-code",
        json!({"notification_type": "idle_prompt", "message": "waiting"}),
    );
    assert_eq!(state().as_deref(), Some("idle"));

    let pi = json!({"session_id": "pi-session"});
    hook("prompt", "pi", pi.clone());
    let pi_peer = sandbox
        .json(&["peer", "list"], None)
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["backend"] == "pi")
        .map(|row| row["peer_id"].as_str().unwrap().to_string())
        .unwrap();
    sandbox.json(
        &["jobs", "create", "pi-watch", "--from-peer", &pi_peer],
        None,
    );
    let pi_state = || {
        activity_of(&sandbox, &pi_peer)["state"]
            .as_str()
            .map(str::to_string)
    };
    assert_eq!(pi_state().as_deref(), Some("work"));
    hook("stop", "pi", pi.clone());
    assert_eq!(
        pi_state().as_deref(),
        Some("work"),
        "agent_end can still have steers queued"
    );
    assert_eq!(
        hook("idle", "pi", pi).trim(),
        "{}",
        "pi parses what the hook prints"
    );
    assert_eq!(pi_state().as_deref(), Some("idle"));
}

/* Claude's prompt hook names no model, and a Codex subagent's names the subagent's */
#[test]
fn hooks_tell_the_hub_which_model_the_session_runs() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    for (event, backend, mut payload, want) in [
        ("stop", "claude-code", json!({"model": "opus"}), "opus"),
        ("prompt", "claude-code", json!({}), "opus"),
        ("prompt", "codex", json!({"model": "astra"}), "astra"),
        (
            "prompt",
            "codex",
            json!({"model": "mini", "agent_id": "a1"}),
            "astra",
        ),
    ] {
        payload["session_id"] = json!(backend);
        payload["cwd"] = json!(sandbox.root);
        let output = sandbox.run(&["hook", event, "--backend", backend], Some(payload));
        assert!(output.status.success(), "{output:?}");
        let peers = sandbox.json(&["peer", "list"], None);
        let mut rows = peers.as_array().unwrap().iter();
        let row = rows.find(|row| row["backend"] == backend).unwrap();
        assert_eq!(row["model"], want, "{event} of {backend}");
    }
}

/* a used-up quota or a lost login ends a Claude turn with StopFailure instead of Stop and ends
the next one too, so the session waits, for the reason Claude gave, until a prompt or a new start */
#[test]
fn a_claude_turn_ended_by_its_quota_or_login_waits_with_the_reason() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let claude = sandbox.id("claude-out");
    let other = sandbox.id("claude-other");
    let hook_in = |env: &[(&str, &str)], peer: &str, event: &str, extra: Value| {
        let mut body = json!({"session_id": "S1", "cwd": sandbox.root});
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        let hook = ["hook", event, "--peer-id", peer];
        let output = sandbox.run_text(&hook, &body.to_string(), env);
        assert!(output.status.success(), "{event}: {output:?}");
        String::from_utf8_lossy(&output.stdout).to_string()
    };
    let process = [("CLAUDE_PID", "1")];
    let hook = |event: &str, extra: Value| hook_in(&process, claude, event, extra);
    let seen = || {
        let activity = activity_of(&sandbox, claude);
        ["state", "reason"].map(|key| activity[key].as_str().unwrap_or_default().to_owned())
    };
    hook("prompt", json!({}));
    let limit = "You've hit your 5-hour limit \u{b7} resets 9:36pm";
    let quota = json!({"error": "rate_limit", "last_assistant_message": limit});
    let mut agents = quota.clone();
    agents["agent_id"] = json!("a1");
    hook("failure", agents);
    assert_eq!(seen(), ["work", ""], "a subagent's error ends no turn");
    sandbox.json(&["peer", "notify", claude, "keep-this"], None);
    assert_eq!(hook("failure", quota), "", "Claude reads nothing here");
    assert_eq!(seen(), ["wait", limit]);
    let pending = sandbox.json(&["peer", "asks", "--peer-id", claude], None);
    assert!(
        pending["inbox"].to_string().contains("keep-this"),
        "so the hook takes no message either: {pending}"
    );
    hook("tool", json!({}));
    assert_eq!(seen(), ["wait", limit], "a late tool");
    let connect = ["peer", "register", "--peer-id", claude];
    sandbox.json(
        &[&connect[..], &["--backend", "claude-code"]].concat(),
        None,
    );
    assert_eq!(seen(), ["wait", limit], "its drainer registers too");
    let minute = json!({"notification_type": "idle_prompt"});
    hook("notification", minute.clone());
    assert_eq!(seen(), ["wait", limit], "a minute at the prompt");
    hook("prompt", json!({}));
    assert_eq!(seen(), ["work", ""]);
    let unheard = [("CLAUDE_PID", "1"), ("AMESH_BIND", "127.0.0.1:2")];
    let login = json!({"error": "authentication_failed"});
    hook_in(&unheard, claude, "failure", login.clone());
    assert_eq!(seen(), ["work", ""], "the hub did not hear it");
    hook("notification", minute.clone());
    assert_eq!(seen(), ["wait", "authentication_failed"]);
    hook("session", json!({"source": "compact"}));
    assert_eq!(seen(), ["idle", ""], "a new start may have a new login");
    hook("failure", login);
    let process = [("CLAUDE_PID", "3")];
    let hook = |event: &str, extra: Value| hook_in(&process, claude, event, extra);
    let resumed = json!({"source": "resume"});
    hook("session", resumed.clone());
    assert_eq!(seen(), ["", ""], "and so may a new process");
    /* another Claude process runs the session too, under a name the hub saw last: the failure is
    not its own, and its start does not end it */
    let hook_other =
        |event: &str, extra: Value| hook_in(&[("CLAUDE_PID", "2")], other, event, extra);
    let last_seen = |peer: &str| snapshot_row(&sandbox, peer)["last_seen"].as_u64();
    let deadline = Instant::now() + STUCK;
    while last_seen(other) <= last_seen(claude) {
        assert!(Instant::now() < deadline, "the other name is seen last");
        hook_other("prompt", json!({}));
    }
    hook("failure", json!({"error": "billing_error"}));
    hook_other("session", resumed);
    assert_eq!(seen(), ["wait", "billing_error"], "another name starts");
    hook("notification", minute.clone());
    assert_eq!(seen(), ["wait", "billing_error"]);
    assert_eq!(activity_of(&sandbox, other)["state"], "work");
    hook_other("notification", minute);
    assert_eq!(activity_of(&sandbox, other)["state"], "idle");
}

/* several names can run one session, and the hub picks one of them for a report that names none, so
a drainer says the last report again under its own */
#[test]
fn a_claude_drainer_repeats_a_report_under_its_own_name() {
    use axum::extract::ws::{Message, WebSocketUpgrade};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    let sandbox = Sandbox::new();
    let peer = sandbox.id("claude-act");
    let session = ["--backend", "claude-code", "--peer-id", peer];
    let (said, heard) = std::sync::mpsc::channel();
    let hub = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"ok": true, "name": "amesh"})) }),
        )
        .route(
            "/peers",
            post(move |_: WholeRequest| async move { Json(json!({"peer_id": peer})) }),
        )
        .route(
            "/activity",
            post(move |Json(body): Json<Value>| async move {
                said.send(body).unwrap();
                Json(json!({"ok": true}))
            }),
        )
        .route(
            "/ws",
            get(|ws: WebSocketUpgrade| async {
                ws.on_upgrade(|mut socket| async move {
                    let connected = json!({"type": "connected", "session_id": "S1"});
                    let _ = socket
                        .send(Message::Text(connected.to_string().into()))
                        .await;
                    while let Some(Ok(_)) = socket.recv().await {}
                })
            }),
        );
    let rt = tokio::runtime::Runtime::new().unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind(&sandbox.bind))
        .unwrap();
    rt.spawn(async move { axum::serve(listener, hub).await.unwrap() });
    let hook = [&["hook", "tool"], &session[..]].concat();
    let hook = sandbox.run_text(&hook, r#"{"session_id": "S1"}"#, &[]);
    assert!(hook.status.success(), "{hook:?}");
    heard.recv_timeout(STUCK).expect("the hook reports");
    let socket = claude_socket_path(&sandbox);
    let _inbox = ClaudeListener::bind(&socket).unwrap();
    let _drainer = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws"])
            .args(session)
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &socket)
            .spawn()
            .unwrap(),
    ));
    let again = heard.recv_timeout(STUCK).expect("the drainer reports");
    let report = json!({"state": "work", "source": "claude-code-tool", "peer_id": peer,
        "session_id": "S1", "check": true});
    assert_eq!(again, report);
}

/* setup names each place it wrote the way a user types it: a canonical path on Windows carries
the verbatim prefix, which no shell or Explorer shows */
#[test]
fn setup_reports_each_profile_without_the_verbatim_prefix() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.to_str().unwrap();
    let output = sandbox.run(&["setup", "--home", root], None);
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let home = resolved_path(&sandbox.root).display().to_string();
    let installed: Vec<_> = stdout
        .lines()
        .filter(|line| line.starts_with("installed "))
        .collect();
    assert_eq!(installed.len(), 4, "one line per runtime: {stdout}");
    for line in installed {
        assert!(!line.contains(r"\\?\"), "{line}");
        assert!(line.contains(&home), "{line} names a place under {home}");
    }
}

#[test]
fn setup_installs_activity_hooks_for_claude_only() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.to_str().unwrap();
    let output = sandbox.run(&["setup", "--home", root], None);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let claude: Value =
        serde_json::from_slice(&fs::read(sandbox.root.join(".claude/settings.json")).unwrap())
            .unwrap();
    assert_eq!(
        claude["hooks"]["Notification"][0]["matcher"],
        "permission_prompt|idle_prompt"
    );
    let tool = &claude["hooks"]["PostToolUse"][0];
    assert_eq!(tool["matcher"], "*");
    assert_eq!(tool["hooks"][0]["async"], true, "Claude never waits for it");
    if cfg!(windows) {
        assert_eq!(
            tool["hooks"][0]["args"],
            json!(["hook", "tool", "--backend=claude-code"])
        );
        assert_eq!(tool["hooks"][0]["command"], json!(sandbox.amesh()));
    } else {
        assert!(tool["hooks"][0]["args"].is_null());
        assert!(tool["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .ends_with(" hook tool --backend=claude-code"));
    }
    let failure = &claude["hooks"]["StopFailure"][0];
    for error in ["rate_limit", "authentication_failed", "billing_error"] {
        assert!(
            failure["matcher"]
                .as_str()
                .unwrap()
                .split('|')
                .any(|name| name == error),
            "{error}: {failure}"
        );
    }
    assert!(
        !failure.to_string().contains("server_error"),
        "an error the next turn need not meet again is no wait: {failure}"
    );
    let codex: Value =
        serde_json::from_slice(&fs::read(sandbox.root.join(".codex/hooks.json")).unwrap()).unwrap();
    for event in ["PostToolUse", "Notification", "StopFailure"] {
        assert!(codex["hooks"].get(event).is_none(), "{event}");
    }
    let uninstall = sandbox.run(&["uninstall", "--home", root, "--apply", "true"], None);
    assert!(
        uninstall.status.success(),
        "{}",
        String::from_utf8_lossy(&uninstall.stderr)
    );
    let claude: Value =
        serde_json::from_slice(&fs::read(sandbox.root.join(".claude/settings.json")).unwrap())
            .unwrap();
    for event in ["PostToolUse", "StopFailure"] {
        assert!(
            claude["hooks"]
                .get(event)
                .is_none_or(|groups| groups.as_array().unwrap().is_empty()),
            "{claude}"
        );
    }
}

#[test]
fn codex_drainer_reports_a_turn_that_ended_without_a_stop() {
    let mut sandbox = Sandbox::new();
    let pinned = sandbox.id("pinned");
    sandbox.start();
    pin_session(&sandbox, "A");
    sandbox.json(&["jobs", "create", "watch", "--from-peer", pinned], None);
    let codex_home = sandbox.root.join("ai");
    let busy = Arc::new(std::sync::Mutex::new(vec!["A".to_string()]));
    let reads = Arc::new(AtomicUsize::new(0));
    let injected =
        app_server_capture_with(&codex_home, &["A"], busy.clone(), Some(reads.clone()), None);
    let prompt = sandbox.run(
        &["hook", "prompt", "--backend", "codex", "--peer-id", pinned],
        Some(json!({"session_id": "A", "cwd": sandbox.root})),
    );
    assert!(
        prompt.status.success(),
        "{}",
        String::from_utf8_lossy(&prompt.stderr)
    );
    let drainer = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", pinned, "--backend", "codex"])
            .env("CODEX_HOME", &codex_home)
            .env("AMESH_WS_BEAT_SECS", "1")
            .spawn()
            .unwrap(),
    ));
    wait_for_drainer(pinned);
    let state = || activity_of(&sandbox, pinned);
    let grace = 15;
    assert!(
        include_str!("../src/hub/mod.rs")
            .contains(&format!("const CHECK_GRACE_SECS: u64 = {grace};")),
        "the activity check grace changed",
    );
    let observed = state()["observed_at"].as_u64().unwrap();
    let deadline = Instant::now() + STUCK;
    while std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        < observed + grace
    {
        assert!(
            Instant::now() < deadline,
            "the work report must leave the check grace"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let target = reads.load(Ordering::SeqCst) + 3;
    while reads.load(Ordering::SeqCst) < target {
        assert!(
            Instant::now() < deadline,
            "the drainer must read the thread three more times"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        state()["state"],
        "work",
        "the thread is mid-turn: {}",
        state()
    );
    /* the turn fails server-side: the thread sits in systemError and Codex runs no Stop */
    *busy.lock().unwrap() = vec!["!A".to_string()];
    let deadline = Instant::now() + STUCK;
    while state()["state"] != "idle" && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
    }
    let seen = state();
    /* a failed turn must not hold back the next message: the drainer starts a turn */
    sandbox.json(&["peer", "notify", pinned, "after-failure"], None);
    let delivered = injected.recv_timeout(STUCK);
    drop(drainer);
    let _ = fs::remove_dir_all(&codex_home);
    let raw = delivered.expect("a thread in systemError takes the next message");
    let start: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        start["method"], "turn/start",
        "a new turn, not a steer: {start}"
    );
    assert!(
        start["params"]["input"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("after-failure")),
        "{start}"
    );
    assert_eq!(
        (seen["state"].as_str(), seen["source"].as_str()),
        (Some("idle"), Some("codex-check")),
        "{seen}"
    );
}

/* Claude runs no Stop either for a turn that Esc or an API error ends, but it keeps the state of
each session in a file: shell is idle with a background command still running. A file about another
session says nothing of this one, and the last session's quota is used up: the hub hears that again
instead of an idle, here for the first time, because the hook did not reach it. Another process runs
that session under another name: it is idle, for the failure is not its own. The seventh was
compacted after such a failure, which ends it */
#[test]
fn claude_drainer_reports_a_turn_that_ended_without_a_stop() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let profile = sandbox.root.join("cc");
    fs::create_dir_all(profile.join("sessions")).unwrap();
    let running = [
        ("1", "1", "busy"),
        ("2", "3", "idle"),
        ("3", "3", "idle"),
        ("4", "4", "shell"),
        ("6", "5", "idle"),
        ("5", "5", "idle"),
        ("7", "7", "idle"),
    ]
    .map(|(own, named, status)| {
        let peer = sandbox.id(own);
        let session = ["--backend", "claude-code", "--peer-id", peer];
        let id = if own == "6" { named } else { own };
        let hook = |event: &str, bind: &str| {
            let body = json!({"session_id": id, "cwd": sandbox.root, "error": "rate_limit"});
            let hook = [&["hook", event], &session[..]].concat();
            let env = [("CLAUDE_PID", own), ("AMESH_BIND", bind)];
            let output = sandbox.run_text(&hook, &body.to_string(), &env);
            assert!(output.status.success(), "{event}: {output:?}");
        };
        hook("prompt", &sandbox.bind);
        if matches!(own, "5" | "7") {
            hook("failure", "127.0.0.1:2");
            hook("tool", "127.0.0.1:2");
        }
        if own == "7" {
            hook("session", &sandbox.bind);
        }
        let socket = inbox_name(sandbox.root.join(own));
        let listener = ClaudeListener::bind(&socket).unwrap();
        let record = json!({"sessionId": named, "status": status});
        fs::write(
            profile.join(format!("sessions/{own}.json")),
            record.to_string(),
        )
        .unwrap();
        let drainer = KillChild(Some(
            sandbox
                .command()
                .args(["hook", "ws"])
                .args(session)
                .env("CLAUDE_CODE_MESSAGING_SOCKET", &socket)
                .env("CLAUDE_PID", own)
                .env("CLAUDE_CONFIG_DIR", &profile)
                .env("AMESH_WS_BEAT_SECS", "1")
                .spawn()
                .unwrap(),
        ));
        (peer, listener, drainer)
    });
    let rows = || {
        running
            .each_ref()
            .map(|(peer, ..)| snapshot_row(&sandbox, peer))
    };
    let seen = || {
        rows().map(|row| {
            [&row["activity"]["state"], &row["activity"]["source"]]
                .map(|text| text.as_str().unwrap().to_owned())
        })
    };
    let ended = ["idle", "claude-code-check"];
    let failed = ["wait", "claude-code-failure"];
    let working = ["work", "claude-code-prompt"];
    let deadline = Instant::now() + STUCK;
    while seen()[2..] != [ended, ended, ended, failed, ended] && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    /* a beat looks at the file and then pings, so the first two look again meanwhile */
    let pinged = || rows().map(|row| row["last_seen"].as_u64().unwrap());
    let before = pinged();
    let deadline = Instant::now() + STUCK;
    while (0..2).any(|at| pinged()[at] < before[at] + 3) {
        assert!(Instant::now() < deadline, "every drainer must keep beating");
        std::thread::sleep(Duration::from_millis(100));
    }
    let after = [working, working, ended, ended, ended, failed, ended];
    assert_eq!(seen(), after);
}

#[test]
fn tui_takes_its_theme_from_the_amesh_directory() {
    let sandbox = Sandbox::new();
    let home = sandbox.root.join("home");
    fs::create_dir_all(home.join(".amesh")).unwrap();
    fs::write(home.join(".amesh/tui-theme.json"), r#"{"home": "red"}"#).unwrap();
    let theme = sandbox.root.join("tui-theme.json");
    fs::write(&theme, r#"{"glow": "red"}"#).unwrap();
    let home = [("HOME", home.to_str().unwrap())];
    let output = sandbox.run_text(&["tui", "--all"], "", &home);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success()
            && stderr.contains(&format!("{}: unknown colour role glow", theme.display())),
        "{stderr}"
    );
    let output = sandbox.run_text(&["tui", "--all", "--theme", "dark.json"], "", &home);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown tui option --theme"), "{stderr}");
}

#[test]
fn an_activity_report_gives_up_on_a_hub_that_does_not_answer() {
    let sandbox = Sandbox::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let bind = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            held.push(stream);
        }
    });
    /* the report is best effort: it answers and does not fail the turn. A report without a
    budget would never exit and trip the run backstop; the one-second budget itself is pinned
    by the request_timeout unit test */
    let output = sandbox.run_text(
        &["hook", "idle", "--backend=pi"],
        r#"{"session_id": "s1"}"#,
        &[("AMESH_BIND", &bind), ("AMESH_REQUEST_SECS", "")],
    );
    assert!(output.status.success(), "the report must not fail the turn");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "{}");
}

/* the App Server takes the message and never answers, so the drainer dies inside the inject;
the hub must still hold the frame for the hook's pending read or the next drainer */
#[test]
fn a_codex_drainer_that_dies_inside_the_inject_leaves_the_frame_with_the_hub() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    register_drain_peer(&sandbox, "codex");
    let codex_home = sandbox.root.join("ac");
    let injected = app_server_capture_threads(&codex_home, &["thread-1"], &["~thread-1"]);
    let mut child = sandbox
        .command()
        .args(["hook", "ws", "--peer-id", worker, "--backend", "codex"])
        .env("CODEX_HOME", &codex_home)
        .env("CODEX_THREAD_ID", "thread-1")
        .spawn()
        .unwrap();
    let deadline = Instant::now() + STUCK;
    while !peer_is_online(&sandbox, worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(peer_is_online(&sandbox, worker), "drainer must connect");
    assert_eq!(
        sandbox.json(&["peer", "notify", worker, "held-inject"], None)["ok"],
        true
    );
    let seen = injected
        .recv_timeout(STUCK)
        .expect("the App Server takes the message");
    assert!(seen.contains("held-inject"), "{seen}");
    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir_all(&codex_home);
    let deadline = Instant::now() + STUCK;
    while peer_is_online(&sandbox, worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    /* with the socket gone the pending read hands the inbox out */
    let pending = sandbox.json(&["peer", "asks", "--peer-id", worker], None);
    assert!(
        pending["inbox"].to_string().contains("held-inject"),
        "the frame stays with the hub until the inject returns: {pending}"
    );
}

include!("cli/peer_handoff.rs");

#[test]
fn bridge_keeps_its_registration_across_a_pruning_restart() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    register_boss(&sandbox);
    let codex_home = sandbox.root.join("br");
    let injected = app_server_capture_threads(&codex_home, &["th1"], &[]);
    let mut child = KillChild(Some(
        sandbox
            .command()
            .args([
                "bridge",
                "--peer-id",
                worker,
                "--thread-id",
                "th1",
                "--name",
                "friendly",
                "--path",
                "/intended-project",
            ])
            .env("CODEX_HOME", &codex_home)
            .spawn()
            .unwrap(),
    ));
    let deadline = Instant::now() + STUCK;
    while !peer_is_online(&sandbox, worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(peer_is_online(&sandbox, worker), "bridge connects");
    let row = sandbox
        .json(&["peer", "list"], None)
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["peer_id"] == worker)
        .cloned()
        .unwrap();
    assert_eq!(row["name"], "friendly", "the flag name survives");
    assert_eq!(row["path"], "/intended-project", "the flag path survives");
    assert_eq!(row["session_id"], "th1", "the thread stays the session");
    /* prune the row and restart the hub: the shared loop must re-register the flags */
    if let Some(daemon) = sandbox.daemon.as_mut() {
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
    sandbox.daemon = None;
    let db = rusqlite::Connection::open(sandbox.root.join("state.db")).unwrap();
    let pruned = db.execute("DELETE FROM peers WHERE peer_id = ?", [worker]);
    assert_eq!(pruned.unwrap(), 1);
    drop(db);
    sandbox.start();
    let deadline = Instant::now() + STUCK;
    while !peer_is_online(&sandbox, worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        peer_is_online(&sandbox, worker),
        "bridge reconnects after the prune"
    );
    let row = sandbox
        .json(&["peer", "list"], None)
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["peer_id"] == worker)
        .cloned()
        .unwrap();
    assert_eq!(
        row["name"], "friendly",
        "the name survives the pruning restart"
    );
    assert_eq!(
        row["path"], "/intended-project",
        "the path survives the pruning restart"
    );
    assert_eq!(
        row["session_id"], "th1",
        "the session survives the pruning restart"
    );
    /* delivery resumes into the same thread */
    sandbox.json(
        &[
            "peer",
            "notify",
            worker,
            "after-prune",
            "--from-peer",
            "boss",
            "--cross-circle",
            "true",
        ],
        None,
    );
    let got = injected
        .recv_timeout(STUCK)
        .expect("delivery resumes after the prune");
    child.stop();
    assert!(turn_text(&got).contains("after-prune"), "{got}");
    let rpc: Value = serde_json::from_str(&got).unwrap();
    assert_eq!(
        rpc["params"]["threadId"], "th1",
        "delivery resumes into the same thread: {got}"
    );
}

#[test]
fn hook_ws_backs_off_a_503_then_connects() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    register_drain_peer(&sandbox, "claude-code");
    register_boss(&sandbox);
    let path = claude_socket_path(&sandbox);
    let listener = live_inbox(&path);
    let mut daemon = sandbox.daemon.take().unwrap();
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    let stub = TcpListener::bind(&sandbox.bind).unwrap();
    stub.set_nonblocking(true).unwrap();
    let (hit_tx, hit_rx) = std::sync::mpsc::channel();
    let responder = std::thread::spawn(move || {
        let deadline = Instant::now() + STUCK;
        while Instant::now() < deadline {
            let Some((mut stream, _)) = request_stream(&stub).unwrap() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            stream.set_read_timeout(Some(STUCK)).unwrap();
            let mut headers = Vec::new();
            let mut byte = [0];
            while headers.len() < 8192 && !headers.ends_with(b"\r\n\r\n") {
                if stream.read_exact(&mut byte).is_err() {
                    break;
                }
                headers.push(byte[0]);
            }
            stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            if headers.starts_with(b"GET /ws ") {
                hit_tx
                    .send(String::from_utf8_lossy(&headers).into_owned())
                    .unwrap();
                return;
            }
        }
    });
    let mut child = KillChild(Some(
        sandbox
            .command()
            .args([
                "hook",
                "ws",
                "--peer-id",
                worker,
                "--backend",
                "claude-code",
            ])
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &path)
            .env("AMESH_WS_RETRY_SECS", "1")
            .spawn()
            .unwrap(),
    ));
    let handshake = hit_rx.recv_timeout(STUCK);
    responder.join().unwrap();
    assert!(
        handshake.is_ok(),
        "the drainer must receive the 503 on its WebSocket handshake: {handshake:?}"
    );
    sandbox.start();
    sandbox.json(
        &["peer", "notify", worker, "after-503", "--from-peer", "boss"],
        None,
    );
    let deadline = Instant::now() + STUCK;
    let mut line = String::new();
    while Instant::now() < deadline {
        if let Ok((stream, _)) = listener.accept() {
            stream.set_nonblocking(false).unwrap();
            BufReader::new(stream).read_line(&mut line).unwrap();
            break;
        }
        assert!(
            child.0.as_mut().unwrap().try_wait().unwrap().is_none(),
            "the drainer exited on a 503 instead of backing off"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    child.stop();
    assert!(
        line.contains("after-503"),
        "the drainer must recover from a 503: {line}"
    );
}

#[test]
fn hook_ws_exits_when_the_claude_target_is_gone_and_the_hub_is_down() {
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    register_drain_peer(&sandbox, "claude-code");
    let sock = claude_socket_path(&sandbox);
    let listener = ClaudeListener::bind(&sock).unwrap();
    let mut child = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--peer-id", worker])
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &sock)
            .env("AMESH_WS_RETRY_SECS", "2")
            .spawn()
            .unwrap(),
    ));
    /* push is the drainer's socket, so the hub goes down under a live one; the row is online
    from the registration alone */
    wait_for_push(&sandbox, worker);
    if let Some(daemon) = sandbox.daemon.as_mut() {
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
    sandbox.daemon = None;
    /* the socket goes once the drainer knocks on the port again, which it does only after its
    connection ended: a drainer that stalls as the hub dies still has its first beat due beside
    the closed socket, and that beat would see the socket gone before the hub is missed */
    let stub = TcpListener::bind(&sandbox.bind).unwrap();
    stub.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + STUCK;
    /* a request rather than the probe: only the drainer's own reconnect means it has seen the
    hub down, so the socket goes after the bytes it sends, not after its probe */
    while request_stream(&stub).unwrap().is_none() {
        assert!(Instant::now() < deadline, "the drainer tries the hub again");
        std::thread::sleep(Duration::from_millis(10));
    }
    if cfg!(windows) {
        drop(listener);
    } else {
        fs::remove_file(&sock).unwrap();
    }
    drop(stub);
    let deadline = Instant::now() + STUCK;
    while Instant::now() < deadline {
        if let Some(status) = child.0.as_mut().unwrap().try_wait().unwrap() {
            assert!(status.success());
            let output = child.stop_take().unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            assert!(
                stderr.contains("target session gone"),
                "the exit must log why: {stderr}"
            );
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    child.stop();
    panic!("the drainer stayed alive with a gone target and an unreachable hub");
}

#[test]
fn hook_ws_remembering_a_batch_survives_a_reset_during_the_first_ack() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let worker = sandbox.id("worker");
    sandbox.json(
        &[
            "peer",
            "register",
            "--name",
            worker,
            "--peer-id",
            worker,
            "--backend",
            "claude-code",
        ],
        None,
    );
    let path = claude_socket_path(&sandbox);
    let dead = dead_inbox(&path);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let proxy = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let proxy_bind = proxy.local_addr().unwrap().to_string();
    let upstream = sandbox.bind.clone();
    let (cut_tx, cut_rx) = tokio::sync::oneshot::channel();
    let (reset_tx, reset_rx) = std::sync::mpsc::channel();
    rt.spawn(async move {
        let mut cut = Some((cut_rx, reset_tx));
        while let Ok((mut client, _)) = proxy.accept().await {
            let mut headers = Vec::new();
            while headers.len() < 8192 && !headers.ends_with(b"\r\n\r\n") {
                let Ok(byte) = client.read_u8().await else {
                    break;
                };
                headers.push(byte);
            }
            let reset = if headers.starts_with(b"GET /ws ") {
                cut.take()
            } else {
                None
            };
            let upstream = upstream.clone();
            tokio::spawn(async move {
                let mut server = tokio::net::TcpStream::connect(upstream).await.unwrap();
                server.write_all(&headers).await.unwrap();
                if let Some((cut, reset)) = reset {
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut client, &mut server) => {},
                        _ = cut => {
                            force_tcp_reset(&client);
                            drop(client);
                            reset.send(()).unwrap();
                        }
                    }
                } else {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                }
            });
        }
    });
    let mut child = KillChild(Some(
        sandbox
            .command()
            .args([
                "hook",
                "ws",
                "--peer-id",
                worker,
                "--backend",
                "claude-code",
            ])
            .env("AMESH_BIND", proxy_bind)
            .env("CLAUDE_CODE_MESSAGING_SOCKET", &path)
            .env("AMESH_WS_BEAT_SECS", "1")
            .env("AMESH_WS_RETRY_SECS", "1")
            .spawn()
            .unwrap(),
    ));
    let deadline = Instant::now() + STUCK;
    loop {
        let db = rusqlite::Connection::open(sandbox.root.join("state.db")).unwrap();
        let connected: i64 = db
            .query_row(
                "SELECT count(*) FROM recv_peers WHERE peer_id = ?1",
                [worker],
                |row| row.get(0),
            )
            .unwrap();
        if connected == 1 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the proxy must carry an acknowledging connection"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let post = |route: &str, body: Value| {
        let (status, response) = hub_http(&sandbox.bind, "POST", route, Some(&body)).unwrap();
        assert_eq!(status, 200, "{response}");
    };
    for text in ["FIRST", "SECOND"] {
        post(
            "/notify",
            json!({"to_peer":worker,"message":format!("{text}{}", "x".repeat(256 * 1024))}),
        );
    }
    let listener = swap_inbox(dead, &path);
    /* bound follows both records on the ordered stream, so both queue before the flush */
    post(
        "/peers",
        json!({"peer_id":worker,"name":worker,"backend":"claude-code",
        "path":&sandbox.root,"session_id":"thread-1"}),
    );
    let deadline = Instant::now() + STUCK;
    let mut first = loop {
        if let Ok((stream, _)) = listener.accept() {
            break stream;
        }
        assert!(
            Instant::now() < deadline,
            "the queued batch must start flushing"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    first.set_nonblocking(false).unwrap();
    let mut prefix = [0; 1024];
    first.read_exact(&mut prefix).unwrap();
    cut_tx.send(()).unwrap();
    reset_rx.recv_timeout(STUCK).unwrap();
    let mut body = prefix.to_vec();
    first.read_to_end(&mut body).unwrap();
    let mut delivered = vec![String::from_utf8(body).unwrap()];
    let deadline = Instant::now() + STUCK;
    loop {
        while let Ok((mut stream, _)) = listener.accept() {
            stream.set_nonblocking(false).unwrap();
            let mut line = String::new();
            stream.read_to_string(&mut line).unwrap();
            delivered.push(line);
        }
        let db = rusqlite::Connection::open(sandbox.root.join("state.db")).unwrap();
        let owed: i64 = db
            .query_row(
                "SELECT count(*) FROM inbox WHERE peer_id = ?1",
                [worker],
                |row| row.get(0),
            )
            .unwrap();
        if owed == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the replay must be acknowledged, delivered {}",
            delivered.len()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    child.stop();
    /* a delivery read too slowly for the drainer's own limit is cut short and comes again whole,
    after an empty connection that asks who answers */
    let labels: Vec<_> = delivered
        .iter()
        .filter(|text| text.ends_with('\n'))
        .map(|text| {
            if text.contains("FIRST") {
                "FIRST"
            } else if text.contains("SECOND") {
                "SECOND"
            } else {
                "unknown"
            }
        })
        .collect();
    assert_eq!(
        labels,
        ["FIRST", "SECOND"],
        "the entire injected batch must be remembered before its first recv"
    );
}

#[test]
fn hook_ws_retries_a_failed_codex_turn_start() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let mut sandbox = Sandbox::new();
    let worker = sandbox.id("worker");
    sandbox.start();
    bind_session(&sandbox, "codex", worker, "th1");
    let home = sandbox.root.join("failapp");
    let path = home.join("app-server-control/app-server-control.sock");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let listener = rt.block_on(async { AsyncCodexListener::bind(path).unwrap() });
    let retrying = Arc::new(AtomicBool::new(false));
    let can_inject = retrying.clone();
    let (attempt_tx, attempt_rx) = std::sync::mpsc::channel();
    let cwd = sandbox.root.clone();
    let stored = Arc::new(Mutex::new(Vec::new()));
    rt.spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let retrying = can_inject.clone();
            let attempts = attempt_tx.clone();
            let stored = stored.clone();
            let cwd = cwd.clone();
            tokio::spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let msg: Value = serde_json::from_str(&text).unwrap();
                    let id = &msg["id"];
                    let mut attempted = None;
                    let result = match msg["method"].as_str().unwrap_or("") {
                        "initialize" => json!({}),
                        "thread/loaded/list" => json!({"data":["th1"]}),
                        "thread/read" => json!({"thread":{"cwd":cwd,"ephemeral":false,
                            "threadSource":"user","recencyAt":1,"status":{"type":"idle"},"historyMode":"paginated"}}),
                        "thread/turns/list" => json!({"data": [], "nextCursor": null}),
                        "thread/items/list" => json!({"data": *stored.lock().unwrap(), "nextCursor": null}),
                        "turn/start" | "turn/steer" => {
                            let allowed = retrying.load(Ordering::SeqCst);
                            attempted = Some((allowed, msg["params"]["input"][0]["text"].clone()));
                            if !allowed {
                                ws.send(Message::Text(
                                    json!({"id":id,"error":{"code":-32603,"message":"app busy"}})
                                        .to_string()
                                        .into(),
                                ))
                                .await
                                .unwrap();
                                attempts.send(attempted.unwrap()).unwrap();
                                continue;
                            }
                            let client = &msg["params"]["clientUserMessageId"];
                                stored.lock().unwrap().push(json!({"turnId":"t1","item":{
                                    "id":client,"type":"userMessage","clientId":client
                                }}));
                            json!({"turn":{"id":"t1"}})
                        }
                        _ => continue,
                    };
                    ws.send(Message::Text(
                        json!({"id":id,"result":result}).to_string().into(),
                    ))
                    .await
                    .unwrap();
                    if let Some(attempt) = attempted {
                        attempts.send(attempt).unwrap();
                    }
                }
            });
        }
    });
    let start = || {
        KillChild(Some(
            sandbox
                .command()
                .args(["hook", "ws", "--peer-id", worker, "--backend", "codex"])
                .env("CODEX_HOME", &home)
                .env("CODEX_THREAD_ID", "th1")
                .spawn()
                .unwrap(),
        ))
    };
    let mut first = start();
    let deadline = Instant::now() + STUCK;
    while !peer_is_online(&sandbox, worker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(peer_is_online(&sandbox, worker), "drainer connects");
    sandbox.json(&["peer", "notify", worker, "turn-once"], None);
    let failed = attempt_rx.recv_timeout(STUCK).unwrap();
    assert!(!failed.0, "the first turn/start must fail");
    first.stop();
    retrying.store(true, Ordering::SeqCst);
    let mut second = start();
    /* the first drainer may have tried, and failed, once more before it stopped */
    let replay = std::iter::from_fn(|| attempt_rx.recv_timeout(STUCK).ok())
        .find(|(succeeded, _)| *succeeded);
    second.stop();
    let (_, text) = replay.expect("a failed turn/start must stay owed across a drainer restart");
    assert!(text.as_str().unwrap().contains("turn-once"), "{text}");
    assert!(
        attempt_rx.try_iter().next().is_none(),
        "the replay must inject once"
    );
}
#[test]
fn hook_ws_dedupes_a_replayed_id_within_one_connection() {
    /* the same id arrives twice back to back with a dead inbox: only one copy queues */
    let event = json!({"type":"notify","id":"dup-in","message":"dup"});
    let tail = json!({"type":"notify","id":"tail-in","message":"tail"});
    /* a second connection delivers one more frame, which flushes the queue: the replayed
    id must appear once, not twice */
    let (messages, _receipts) = hook_dedupe_probe(
        vec![
            vec![event.clone(), event, tail],
            vec![json!({"type":"notify","id":"late","message":"late"})],
        ],
        true,
        3,
    );
    assert!(
        messages.iter().filter(|m| m.contains("dup")).count() == 1,
        "a replay within one connection must not inject twice: {messages:?}"
    );
    assert!(
        messages.iter().any(|m| m.contains("tail")),
        "the frames after the replay still arrive: {messages:?}"
    );
    assert!(messages[0].contains("dup"), "{messages:?}");
    assert!(messages[1].contains("tail"), "{messages:?}");
}

#[path = "cli/transport_errors.rs"]
mod transport_errors;

#[test]
fn codex_drainer_reports_an_unloaded_thread_in_status() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let worker = sandbox.id("not-loaded");
    bind_session(&sandbox, "codex", worker, "th1");
    let codex_home = sandbox.root.join("c");
    let _turns = app_server_capture_threads(&codex_home, &["another-thread"], &[]);
    let _drainer = start_codex_drainer(&sandbox, worker, &codex_home);

    let deadline = Instant::now() + STUCK;
    loop {
        let status = sandbox.json(&["status"], None);
        let peer = status["peers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|peer| peer["peer_id"] == worker);
        if peer.is_some_and(|peer| peer["delivery_issue"] == "codex_thread_not_loaded") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "drainer must report its unloaded registered thread: {peer:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/* a pi inbox under the sandbox home: a settled name a sweep may take, and the files it should */
fn stale_pi_inbox(root: &Path) -> PathBuf {
    let inbox = root.join(".pi/agent/amesh-inbox");
    fs::create_dir_all(&inbox).unwrap();
    fs::write(
        inbox.join("old-pi.jsonl"),
        format!("{}\n", json!({"t": "d", "id": "r1", "at": 1})),
    )
    .unwrap();
    fs::write(inbox.join("old-pi.jsonl.owner"), "1\n").unwrap();
    inbox
}

#[test]
fn gc_reports_stale_pi_inbox_files_and_removes_them_with_apply() {
    let sandbox = Sandbox::new();
    let home = sandbox.root.to_str().unwrap();
    let inbox = stale_pi_inbox(&sandbox.root);
    let dry = sandbox.json(&["gc", "--home", home], None);
    assert_eq!(
        dry["pi_inbox"]["removed"].as_array().unwrap().len(),
        2,
        "{dry}"
    );
    assert!(
        inbox.join("old-pi.jsonl.owner").exists(),
        "a dry run keeps the files"
    );
    let applied = sandbox.json(&["gc", "--home", home, "--apply", "true"], None);
    assert_eq!(
        applied["pi_inbox"]["removed"].as_array().unwrap().len(),
        2,
        "{applied}"
    );
    assert!(!inbox.exists(), "the emptied inbox is gone");
}

#[test]
fn gc_sweeps_the_pi_inbox_of_home_only_on_that_home_default_state() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.to_str().unwrap();
    let inbox = stale_pi_inbox(&sandbox.root);
    let gc = |env: &[(&str, &str)]| -> Value {
        let output = sandbox.run_text(&["gc", "--apply", "true"], "", env);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let own = gc(&[("HOME", root)]);
    assert!(own["pi_inbox"].is_string(), "{own}");
    assert!(
        inbox.join("old-pi.jsonl").exists() && inbox.join("old-pi.jsonl.owner").exists(),
        "a gc on AMESH_STATE outside HOME/.amesh must not sweep that home's pi inbox"
    );
    let state = format!("{root}/.amesh/state.db");
    let default = gc(&[("HOME", root), ("AMESH_STATE", state.as_str())]);
    assert_eq!(
        default["pi_inbox"]["removed"].as_array().map(Vec::len),
        Some(2),
        "{default}"
    );
    assert!(!inbox.exists(), "the gc on the default state sweeps it");
}

#[test]
fn hook_hold_retakes_a_lock_file_a_sweep_deleted_while_it_waited() {
    let sandbox = Sandbox::new();
    let owner = sandbox.root.join("x.jsonl.owner");
    fs::write(&owner, "1\n").unwrap();
    let sweep = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&owner)
        .unwrap();
    sweep.lock().unwrap();
    let mut holder = sandbox
        .command()
        .args(["hook", "hold"])
        .arg(&owner)
        .spawn()
        .unwrap();
    let mut out = BufReader::new(holder.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    assert!(line.starts_with("waiting"), "{line}");
    fs::remove_file(&owner).unwrap();
    drop(sweep);
    line.clear();
    out.read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "owner");
    let probe = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&owner)
        .expect("the holder takes a lock file at the path again");
    assert!(
        matches!(probe.try_lock(), Err(fs::TryLockError::WouldBlock)),
        "the file at the path is the one the holder locks"
    );
    drop(holder.stdin.take());
    let _ = holder.wait();
}

#[test]
fn hub_on_the_default_state_sweeps_stale_pi_inbox_files_when_it_starts() {
    let mut sandbox = Sandbox::new();
    let root = sandbox.root.to_str().unwrap().to_string();
    let inbox = stale_pi_inbox(&sandbox.root);
    fs::write(
        inbox.join("live-pi.jsonl"),
        format!("{}\n", json!({"t": "d", "id": "r2", "at": 1})),
    )
    .unwrap();
    let mut holder = sandbox
        .command()
        .args(["hook", "hold"])
        .arg(inbox.join("live-pi.jsonl.owner"))
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(holder.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "owner");
    let state = format!("{root}/.amesh/state.db");
    /* the sweep a minute later takes this one before it comes to the inbox */
    let later = sandbox.root.join(".amesh/hook-ws-gone.log");
    fs::create_dir_all(later.parent().unwrap()).unwrap();
    fs::write(&later, "").unwrap();
    sandbox.start_with(&[("HOME", root.as_str()), ("AMESH_STATE", state.as_str())]);
    let deadline = Instant::now() + STUCK;
    while inbox.join("old-pi.jsonl.owner").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !inbox.join("old-pi.jsonl").exists() && !inbox.join("old-pi.jsonl.owner").exists(),
        "the hub sweeps a settled name"
    );
    assert!(later.exists(), "the hub sweeps the inbox when it starts");
    assert!(
        inbox.join("live-pi.jsonl").exists() && inbox.join("live-pi.jsonl.owner").exists(),
        "a name a live holder keeps stays"
    );
    drop(holder.stdin.take());
    let _ = holder.wait();
}

#[test]
fn hub_on_its_own_state_leaves_the_pi_inbox_of_a_shared_home_alone() {
    let mut sandbox = Sandbox::new();
    let root = sandbox.root.to_str().unwrap().to_string();
    let inbox = stale_pi_inbox(&sandbox.root);
    sandbox.start_with(&[("HOME", root.as_str())]);
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        inbox.join("old-pi.jsonl").exists() && inbox.join("old-pi.jsonl.owner").exists(),
        "a hub on AMESH_STATE outside HOME/.amesh must not sweep that home's pi inbox"
    );
}

fn slow_git_hook(grandchild: bool) {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let bin = sandbox.root.join("fake-bin");
    fs::create_dir(&bin).unwrap();
    let path = install_fake_git(
        &bin,
        if grandchild {
            FakeGit::Grandchild
        } else {
            FakeGit::Slow
        },
    );
    let pid_file = sandbox.root.join("git-child.pid");
    let payload = json!({"session_id": "timeout-session", "cwd": sandbox.root}).to_string();
    let output = sandbox.run_text(
        &[
            "hook",
            "session",
            "--backend",
            "pi",
            "--peer-id",
            "timeout-peer",
        ],
        &payload,
        &[
            ("PATH", &path),
            ("AMESH_GIT_SECS", "1"),
            ("AMESH_TEST_GIT_PID", pid_file.to_str().unwrap()),
        ],
    );
    /* Windows Drop reaps the owned executable */
    #[cfg(unix)]
    if let Ok(pid) = fs::read_to_string(pid_file) {
        signal(pid.trim(), "-TERM");
    }
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "{}");
    let error = String::from_utf8_lossy(&output.stderr);
    let canonical = fs::canonicalize(&sandbox.root).unwrap();
    assert!(
        error.contains("timed out after 1 seconds") && error.contains(canonical.to_str().unwrap()),
        "{error}"
    );
    let peers = sandbox.json(&["peer", "list"], None);
    assert!(!peers
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["peer_id"] == "timeout-peer"));
}

#[test]
fn git_timeout_does_not_register_hook() {
    slow_git_hook(false);
}
#[test]
fn git_stdout_held_by_grandchild_does_not_register_hook() {
    slow_git_hook(true);
}

fn slow_git_command(case: &str) {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let bin = sandbox.root.join("fake-bin");
    fs::create_dir(&bin).unwrap();
    let path = install_fake_git(&bin, FakeGit::Slow);
    let root = sandbox.root.to_str().unwrap();
    let args = match case {
        "list" => vec!["peer", "list", "--cwd", root],
        "register" => vec!["peer", "register", "--path", root],
        "tui" => vec!["tui"],
        "bridge" => vec![
            "bridge",
            "--peer-id",
            "b",
            "--thread-id",
            "t",
            "--path",
            root,
        ],
        _ => unreachable!(),
    };
    let output = sandbox.run_text(&args, "", &[("PATH", &path), ("AMESH_GIT_SECS", "1")]);
    assert!(!output.status.success(), "{case}: {output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("timed out after 1 seconds") && error.contains(root),
        "{case}: {error}"
    );
    assert_eq!(
        sandbox
            .json(&["peer", "list"], None)
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn git_timeout_peer_list_is_an_error() {
    slow_git_command("list");
}
#[test]
fn git_timeout_peer_register_is_an_error() {
    slow_git_command("register");
}
#[test]
fn git_timeout_tui_is_an_error() {
    slow_git_command("tui");
}
#[test]
fn git_timeout_bridge_is_an_error() {
    slow_git_command("bridge");
}

#[test]
fn explicit_circles_skip_git_for_hook_and_peer_commands() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let bin = sandbox.root.join("fake-bin");
    fs::create_dir(&bin).unwrap();
    let mark = sandbox.root.join("git-called");
    let path = install_fake_git(&bin, FakeGit::Mark);
    let mark = mark.to_str().unwrap();
    let root = sandbox.root.to_str().unwrap();
    let payload = json!({"session_id": "explicit-session", "cwd": root}).to_string();
    let hook = sandbox.run_text(
        &[
            "hook",
            "session",
            "--backend",
            "pi",
            "--peer-id",
            "explicit-hook",
        ],
        &payload,
        &[
            ("PATH", &path),
            ("AMESH_CIRCLE", "explicit"),
            ("AMESH_TEST_GIT_MARK", mark),
        ],
    );
    assert!(hook.status.success(), "{hook:?}");
    let register = sandbox.run_text(
        &[
            "peer",
            "register",
            "--peer-id",
            "explicit-peer",
            "--path",
            root,
            "--circle",
            "explicit",
        ],
        "",
        &[("PATH", &path), ("AMESH_TEST_GIT_MARK", mark)],
    );
    assert!(register.status.success(), "{register:?}");
    let list = sandbox.run_text(
        &["peer", "list", "--cwd", root, "--circle", "explicit"],
        "",
        &[("PATH", &path), ("AMESH_TEST_GIT_MARK", mark)],
    );
    assert!(list.status.success(), "{list:?}");
    assert!(
        !Path::new(mark).exists(),
        "explicit circles must bypass git"
    );
}

#[test]
fn missing_git_retains_non_repository_path_circle() {
    use sha2::{Digest, Sha256};
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let empty = sandbox.root.join("empty-bin");
    fs::create_dir(&empty).unwrap();
    let output = sandbox.run_text(
        &["peer", "register", "--peer-id", "path-peer"],
        "",
        &[("PATH", empty.to_str().unwrap())],
    );
    assert!(output.status.success(), "{output:?}");
    let peer: Value = serde_json::from_slice(&output.stdout).unwrap();
    let canonical = fs::canonicalize(&sandbox.root).unwrap();
    let hex = format!(
        "{:x}",
        Sha256::digest(canonical.to_string_lossy().as_bytes())
    );
    assert_eq!(peer["circle"], format!("project-{}", &hex[..12]));
}

#[test]
fn doctor_pi_configured_profile_keeps_pin_without_home_flag() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let profile = sandbox.root.join("pi profile with spaces");
    fs::create_dir_all(&profile).unwrap();
    let profile = profile.to_str().unwrap();
    let setup = sandbox.run_text(
        &["setup", "pi", "--peer-id", "pinned-id"],
        "",
        &[("PI_CODING_AGENT_DIR", profile)],
    );
    assert!(setup.status.success(), "{setup:?}");
    let file = Path::new(profile).join("extensions/amesh.ts");
    let source = fs::read_to_string(&file).unwrap();
    let stale = source
        .lines()
        .map(|line| {
            if line.starts_with("const build = ") {
                "const build = \"stale\";"
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&file, stale.as_bytes()).unwrap();
    let modified = fs::metadata(&file).unwrap().modified().unwrap();
    let out = sandbox.run_text(&["doctor"], "", &[("PI_CODING_AGENT_DIR", profile)]);
    assert!(out.status.success(), "{out:?}");
    let doctor: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        doctor["runtimes"]["pi"]["extension"]["refresh"],
        json!([sandbox.amesh(), "setup", "pi", "--peer-id", "pinned-id"])
    );
    assert_eq!(fs::read(&file).unwrap(), stale.as_bytes());
    assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), modified);
}

#[test]
fn doctor_pi_refresh_argv_keeps_executable_with_spaces() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let executable = sandbox.root.join("tool with spaces").join("amesh");
    fs::create_dir_all(executable.parent().unwrap()).unwrap();
    stage_executable(&sandbox.amesh(), &executable).unwrap();
    let out = sandbox
        .command_for(&executable)
        .args(["setup", "pi", "--peer-id", "pinned"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let file = sandbox.root.join(".pi/agent/extensions/amesh.ts");
    let source = fs::read_to_string(&file).unwrap();
    let stale = source
        .lines()
        .map(|line| {
            if line.starts_with("const build = ") {
                "const build = \"stale\";"
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&file, stale.as_bytes()).unwrap();
    let out = sandbox
        .command_for(&executable)
        .arg("doctor")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        result["runtimes"]["pi"]["extension"]["refresh"],
        json!([executable, "setup", "pi", "--peer-id", "pinned"])
    );
    assert_eq!(fs::read(&file).unwrap(), stale.as_bytes());
}

#[test]
fn git_timeout_drainer_does_not_connect_to_previous_peer_row() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let worker = sandbox.id("worker");
    register_drain_peer(&sandbox, "codex");
    sandbox.json(&["jobs", "create", "snapshot", "--from-peer", worker], None);
    assert_ne!(snapshot_row(&sandbox, worker)["push"], true);
    let bin = sandbox.root.join("fake-bin");
    fs::create_dir(&bin).unwrap();
    let mark = sandbox.root.join("git-called");
    let path = install_fake_git(&bin, FakeGit::SlowMark);
    let _drainer = KillChild(Some(
        sandbox
            .command()
            .args(["hook", "ws", "--backend", "codex", "--peer-id", worker])
            .env("PATH", path)
            .env("AMESH_GIT_SECS", "1")
            .env("AMESH_TEST_GIT_MARK", &mark)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    ));
    /* git starts again only once the attempt whose lookup timed out is over */
    let deadline = Instant::now() + STUCK;
    loop {
        let lookups = fs::read_to_string(&mark).unwrap_or_default();
        let row = snapshot_row(&sandbox, worker);
        assert_ne!(
            row["push"], true,
            "timed-out identity must not attach: {row}"
        );
        if lookups.lines().count() > 1 {
            break;
        }
        assert!(Instant::now() < deadline, "drainer did not try git again");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn git_timeout_keeps_codex_mcp_unbound() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let worker = sandbox.id("worker");
    register_drain_peer(&sandbox, "codex");
    let bin = sandbox.root.join("fake-bin");
    fs::create_dir(&bin).unwrap();
    let path = install_fake_git(&bin, FakeGit::Slow);
    let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"amesh_job_list","arguments":{},"_meta":{"threadId":"thread-1"}}});
    let output = sandbox.run_text(
        &["mcp", "--peer-id", worker],
        &format!("{request}\n"),
        &[
            ("PATH", &path),
            ("AMESH_GIT_SECS", "1"),
            ("AMESH_BACKEND", "codex"),
            ("CODEX_THREAD_ID", "thread-1"),
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["error"]["code"], -32000, "{response}");
    assert!(response["error"]["message"]
        .as_str()
        .unwrap()
        .contains("not bound this Codex session to its thread: git"));
    let peers = sandbox.json(&["peer", "list"], None);
    let row = peers
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["peer_id"] == worker)
        .unwrap();
    assert_eq!(row["session_id"], "thread-1", "{row}");
}
