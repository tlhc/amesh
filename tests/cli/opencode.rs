use super::*;

#[test]
/* exec-on-replace */
#[cfg(unix)]
fn opencode_upgrade_refreshes_the_installed_plugin() {
    use std::os::unix::fs::MetadataExt;

    let mut sandbox = Sandbox::new();
    let config = sandbox.root.join("opencode-config");
    let vars = [("OPENCODE_CONFIG_DIR", config.to_str().unwrap())];
    let install = sandbox
        .command()
        .args(["setup", "opencode"])
        .envs(vars)
        .env("AMESH_BIND", "127.0.0.1:1")
        .output()
        .unwrap();
    assert!(
        install.status.success(),
        "{}",
        String::from_utf8_lossy(&install.stderr)
    );
    let server = config.join("plugins/amesh/server.js");
    let tui = server.with_file_name("tui.js");
    let installed = fs::read_to_string(&server).unwrap();
    let original_tui = fs::read_to_string(&tui).unwrap();
    let inode = fs::metadata(&server).unwrap().ino();

    sandbox.start_with(&vars);
    let old_build = sandbox.json(&["status"], None)["daemon"]["build"].clone();
    assert_eq!(
        inode,
        fs::metadata(&server).unwrap().ino(),
        "an ordinary start must leave current files alone"
    );

    let old_catalog = installed
        .lines()
        .find(|line| line.starts_with("const catalog = "))
        .unwrap();
    let finder_metadata = server.with_file_name(".DS_Store");
    fs::write(&finder_metadata, b"Finder metadata").unwrap();
    fs::write(
        &server,
        installed.replace(old_catalog, "const catalog = [];"),
    )
    .unwrap();
    fs::write(
        &tui,
        "/* amesh-plugin:opencode:v1 */\n// previous TUI plugin\n",
    )
    .unwrap();
    let staged = sandbox.root.join("amesh.new");
    stage_executable(&sandbox.amesh(), &staged).unwrap();
    fs::rename(staged, sandbox.amesh()).unwrap();
    let deadline = Instant::now() + STUCK;
    let new_build = loop {
        let output = sandbox.run(&["status"], None);
        if let Ok(status) = serde_json::from_slice::<Value>(&output.stdout) {
            let build = &status["daemon"]["build"];
            if build.is_string() && *build != old_build {
                break build.clone();
            }
        }
        assert!(
            Instant::now() < deadline,
            "hub did not switch to its new executable"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let refreshed = fs::read_to_string(server).unwrap();
    assert!(
        refreshed.contains(&format!("const build = {new_build};")),
        "upgrade left the old build in server.js"
    );
    assert!(
        refreshed.contains(old_catalog),
        "upgrade left the old tool catalog"
    );
    assert!(refreshed.contains("const configuredBind = \"127.0.0.1:1\";"));
    assert_eq!(fs::read_to_string(tui).unwrap(), original_tui);
    assert_eq!(fs::read(finder_metadata).unwrap(), b"Finder metadata");
}

#[test]
fn opencode_upgrade_keeps_a_configured_alias_to_the_same_installation() {
    let mut sandbox = Sandbox::new();
    let config = sandbox.root.join("opencode-config");
    let vars = [("OPENCODE_CONFIG_DIR", config.to_str().unwrap())];
    assert!(sandbox
        .run_text(&["setup", "opencode"], "", &vars)
        .status
        .success());
    let server = config.join("plugins/amesh/server.js");
    let installed = fs::read_to_string(&server).unwrap();
    let executable = installed
        .lines()
        .find(|line| line.starts_with("const executable = "))
        .unwrap();
    let updated = sandbox_binary(&sandbox);
    /* Keep the original installation path as a symlink to the replacement binary */
    fs::remove_file(sandbox.amesh()).unwrap();
    symlink_file(&updated, sandbox.amesh()).unwrap();
    sandbox.start_from(&updated, &vars);
    let build = sandbox.json(&["status"], None)["daemon"]["build"].clone();
    let build_line = format!("const build = {build};");
    assert!(build.is_string() && !installed.contains(&build_line));
    let refreshed = fs::read_to_string(&server).unwrap();
    assert!(
        refreshed.contains(&build_line),
        "upgrade skipped the configured alias"
    );
    assert!(
        refreshed.contains(executable),
        "refresh changed the configured executable"
    );
}

#[test]
fn opencode_hub_skips_a_plugin_owned_by_another_executable() {
    let mut sandbox = Sandbox::new();
    let config = sandbox.root.join("opencode-config");
    let vars = [("OPENCODE_CONFIG_DIR", config.to_str().unwrap())];
    assert!(sandbox
        .run_text(&["setup", "opencode"], "", &vars)
        .status
        .success());
    let server = config.join("plugins/amesh/server.js");
    let original = fs::read(&server).unwrap();
    let other = sandbox_binary(&sandbox);
    sandbox.start_from(&other, &vars);
    assert_eq!(sandbox.json(&["status"], None)["daemon"]["ok"], true);
    assert!(
        fs::read(server).unwrap() == original,
        "the hub replaced a plugin configured for a different executable"
    );
}

#[test]
fn opencode_setup_retries_with_an_interrupted_write() {
    let sandbox = Sandbox::new();
    let args = [
        "setup",
        "opencode",
        "--home",
        sandbox.root.to_str().unwrap(),
    ];
    let directory = sandbox.root.join(".config/opencode/plugins/amesh");
    fs::create_dir_all(&directory).unwrap();
    let temporary = directory.join(format!(".amesh-{}.tmp", uuid::Uuid::new_v4()));
    fs::write(&temporary, b"incomplete write").unwrap();
    let foreign = directory.join(".amesh-personal.tmp");
    fs::write(&foreign, b"user file").unwrap();
    assert!(!sandbox.run(&args, None).status.success());
    assert_eq!(fs::read(&foreign).unwrap(), b"user file");
    fs::remove_file(foreign).unwrap();

    let output = sandbox.run(&args, None);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(directory.join("server.js").is_file());
    assert_eq!(fs::read(temporary).unwrap(), b"incomplete write");
}

#[test]
#[cfg(target_os = "macos")]
fn opencode_setup_cleans_up_its_failed_write() {
    let sandbox = Sandbox::new();
    let args = [
        "setup",
        "opencode",
        "--home",
        sandbox.root.to_str().unwrap(),
    ];
    let installed = sandbox.run(&args, None);
    assert!(
        installed.status.success(),
        "initial install: {}",
        String::from_utf8_lossy(&installed.stderr)
    );
    let directory = sandbox.root.join(".config/opencode/plugins/amesh");
    let server = directory.join("server.js");
    let chflags = |flags: &str| {
        assert!(Command::new("/usr/bin/chflags")
            .arg(flags)
            .arg(&server)
            .status()
            .unwrap()
            .success());
    };
    let previous = "/* amesh-plugin:opencode:v1 */\nold plugin";
    fs::write(&server, previous).unwrap();
    chflags("uchg");
    let failed = sandbox.run(&args, None);
    chflags("nouchg");
    assert!(!failed.status.success());
    assert_eq!(fs::read_to_string(&server).unwrap(), previous);
    assert_eq!(
        fs::read_dir(&directory).unwrap().count(),
        2,
        "failed write left a temporary file"
    );
    let retried = sandbox.run(&args, None);
    assert!(
        retried.status.success(),
        "retry after clearing uchg: {}",
        String::from_utf8_lossy(&retried.stderr)
    );
    assert_ne!(fs::read_to_string(server).unwrap(), previous);
}

#[test]
fn opencode_setup_default_and_owned_uninstall() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    assert_eq!(sandbox.json(&["status"], None)["daemon"]["ok"], true);
    assert!(!sandbox.root.join(".config/opencode/plugins/amesh").exists());
    let args = ["setup", "--home", sandbox.root.to_str().unwrap()];
    let output = sandbox.run(&args, None);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let path = sandbox
        .root
        .join(".config/opencode/plugins/amesh/server.js");
    assert!(path.is_file(), "default setup must install OpenCode");
    let source = fs::read_to_string(&path).unwrap();
    assert!(source.contains("amesh-plugin:opencode:v1"));
    assert!(source.contains("amesh_whoami"));
    assert!(
        !source.contains("cli-test-token"),
        "token must remain runtime-only"
    );
    assert!(sandbox.run(&args, None).status.success());
    assert_eq!(source, fs::read_to_string(&path).unwrap());
    let doctor = sandbox.json(&["doctor"], None);
    assert_eq!(
        doctor["runtimes"]["opencode"]["path"],
        json!(path.canonicalize().unwrap())
    );
    assert_eq!(doctor["runtimes"]["opencode"]["hooks_installed"], true);
    let tui = path.with_file_name("tui.js");
    let tui_source = fs::read_to_string(&tui).unwrap();
    fs::remove_file(&tui).unwrap();
    let incomplete = sandbox.json(&["doctor", "--home", sandbox.root.to_str().unwrap()], None);
    assert_eq!(incomplete["runtimes"]["opencode"]["hooks_installed"], false);
    fs::write(&tui, tui_source).unwrap();
    let dry = sandbox.json(
        &["uninstall", "--home", sandbox.root.to_str().unwrap()],
        None,
    );
    assert!(dry["would_remove"].to_string().contains("server.js"));
    assert!(path.exists());
    sandbox.json(
        &[
            "uninstall",
            "--home",
            sandbox.root.to_str().unwrap(),
            "--apply",
            "true",
        ],
        None,
    );
    assert!(!path.exists());
    assert!(
        !path.parent().unwrap().exists(),
        "empty plugin directory must be removed"
    );
}

#[test]
fn opencode_setup_refuses_foreign_file_and_fixed_identity() {
    let sandbox = Sandbox::new();
    let args = [
        "setup",
        "opencode",
        "--home",
        sandbox.root.to_str().unwrap(),
    ];
    let path = sandbox
        .root
        .join(".config/opencode/plugins/amesh/server.js");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "export default {id:'foreign'};").unwrap();
    let output = sandbox.run(&args, None);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("ownership"));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "export default {id:'foreign'};"
    );
    let output = sandbox.run(
        &[
            "setup",
            "opencode",
            "--peer-id",
            "fixed",
            "--home",
            sandbox.root.to_str().unwrap(),
        ],
        None,
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--peer-id"));
}

#[test]
fn opencode_hook_registers_without_consuming_inbox_and_reports_activity() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let payload = json!({"session_id":"opencode:ses_test", "cwd":sandbox.root});
    let registered = sandbox.json(
        &["hook", "session", "--backend", "opencode"],
        Some(payload.clone()),
    );
    let id = registered["peer_id"].as_str().unwrap();
    assert!(registered["circle"].is_string());
    assert!(registered["context"].as_str().unwrap().contains(id));
    let peer = sandbox.json(&["peer", "whoami", "--peer-id", id], None);
    assert_eq!(
        peer["status"], "offline",
        "registration alone has no live window"
    );
    sandbox.json(
        &["peer", "notify", id, "retain-inbox", "--from-peer", id],
        None,
    );
    sandbox.json(&["hook", "session", "--backend", "opencode"], Some(payload));
    let pending = sandbox.json(&["peer", "asks", "--peer-id", id], None);
    assert!(pending["inbox"].to_string().contains("retain-inbox"));
    for state in ["work", "idle", "wait"] {
        let output = sandbox.run(
            &["hook", state, "--backend", "opencode"],
            Some(json!({"session_id":"opencode:ses_test","reason":"approval","check":false})),
        );
        assert!(output.status.success());
        assert!(output.stdout.is_empty());
        let reply = sandbox.json(&["mcp", "--peer-id", id], Some(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"amesh_list_peers","arguments":{"detail":true}}})));
        let peers: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let peer = peers
            .as_array()
            .unwrap()
            .iter()
            .find(|peer| peer["peer_id"] == id)
            .unwrap();
        assert_eq!(peer["activity"]["state"], state);
        assert_eq!(peer["activity"]["reason"], "approval");
    }
}

#[test]
fn opencode_plugin_contracts() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let output = sandbox.run(
        &[
            "setup",
            "opencode",
            "--home",
            sandbox.root.to_str().unwrap(),
        ],
        None,
    );
    assert!(output.status.success());
    let mut node = Command::new("node");
    isolate_session_env(&mut node, &sandbox.root)
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/opencode_hook.mjs"
        ))
        .arg(
            sandbox
                .root
                .join(".config/opencode/plugins/amesh/server.js"),
        )
        .arg(sandbox.amesh())
        .arg(&sandbox.root)
        .env("AMESH_BIND", &sandbox.bind)
        .env("AMESH_TOKEN", "cli-test-token")
        .env("AMESH_STATE", sandbox.root.join("state.json"))
        .env("AMESH_CIRCLE", "inherited-wrong-circle")
        .env("AMESH_PEER_ID", "inherited-wrong-peer");
    let result = harness_output(&mut node);
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

fn mutation_node(sandbox: &Sandbox, script: &str) -> Command {
    let mut node = Command::new("node");
    isolate_session_env(&mut node, &sandbox.root)
        .arg(script)
        .env("HOME", &sandbox.root)
        .env("AMESH_STATE", sandbox.root.join("state.json"))
        .env("AMESH_BIND", &sandbox.bind)
        .env("AMESH_TOKEN", "cli-test-token");
    node
}

#[test]
fn opencode_mutation_harness_stops_lanes() {
    let sandbox = Sandbox::new();
    let mut node = mutation_node(
        &sandbox,
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/opencode_mutation_stop.mjs"
        ),
    );
    node.arg(&sandbox.root);
    let result = harness_output(&mut node);
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

/* every claimed mutation must actually be caught by the hook harness; the script runs the
real harness against a patched plugin for each case and asserts the failing subtest */
#[test]
fn opencode_mutations_are_detected() {
    let sandbox = Sandbox::new();
    let mut node = mutation_node(
        &sandbox,
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/opencode_mutations.mjs"),
    );
    node.arg(sandbox.amesh())
        .arg(&sandbox.root)
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/opencode_hook.mjs"
        ))
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/cli/opencode_hook.js"
        ));
    let result = harness_output(&mut node);
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        result.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        stdout.contains("PASS mutation targets"),
        "the mutation run must report success: {stdout}"
    );
}

#[test]
fn opencode_config_path_precedence_and_home_isolation() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let home = sandbox.root.to_str().unwrap();
    let configured = sandbox.root.join("configured");
    let xdg = sandbox.root.join("xdg");
    let vars = [
        ("HOME", home),
        ("OPENCODE_CONFIG_DIR", configured.to_str().unwrap()),
        ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
    ];
    let output = sandbox.run_text(&["setup", "opencode", "--home", home], "", &vars);
    assert!(output.status.success());
    assert!(sandbox
        .root
        .join(".config/opencode/plugins/amesh/server.js")
        .is_file());
    assert!(!configured.exists());
    assert!(!xdg.exists());
    assert!(sandbox
        .run_text(&["setup", "opencode"], "", &vars)
        .status
        .success());
    assert!(configured.join("plugins/amesh/server.js").is_file());
    assert!(!xdg.exists());
    let doctor = sandbox.run_text(&["doctor"], "", &vars);
    assert!(
        doctor.status.success(),
        "{}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(
        report["runtimes"]["opencode"]["path"],
        json!(configured.join("plugins/amesh/server.js"))
    );
    let dry = sandbox.run_text(&["uninstall", "opencode"], "", &vars);
    assert!(dry.status.success());
    let dry: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert!(
        dry["would_remove"].as_array().unwrap().iter().any(|entry| {
            entry["path"]
                .as_str()
                .is_some_and(|path| Path::new(path) == configured.join("plugins/amesh/server.js"))
        }),
        "{dry}"
    );
    assert!(configured.join("plugins/amesh/server.js").exists());
    let remove = sandbox.run_text(&["uninstall", "opencode", "--apply", "true"], "", &vars);
    assert!(remove.status.success());
    assert!(!configured.join("plugins/amesh/server.js").exists());
    assert!(sandbox
        .root
        .join(".config/opencode/plugins/amesh/server.js")
        .exists());
    assert!(sandbox
        .run_text(
            &["setup", "opencode"],
            "",
            &[
                ("HOME", home),
                ("OPENCODE_CONFIG_DIR", ""),
                ("XDG_CONFIG_HOME", xdg.to_str().unwrap())
            ]
        )
        .status
        .success());
    assert!(xdg.join("opencode/plugins/amesh/server.js").is_file());
    for key in ["OPENCODE_CONFIG_DIR", "XDG_CONFIG_HOME"] {
        let output = sandbox.run_text(
            &["setup", "opencode"],
            "",
            &[("HOME", home), (key, "relative-config")],
        );
        assert!(!output.status.success(), "relative {key} must fail");
        assert!(String::from_utf8_lossy(&output.stderr).contains("absolute"));
        assert!(!sandbox.root.join("relative-config").exists());
    }
}

#[test]
fn opencode_check_report_yields_to_recent_activity() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let registered = sandbox.json(
        &["hook", "session", "--backend", "opencode"],
        Some(json!({"session_id":"opencode:ses_check","cwd":sandbox.root})),
    );
    for (state, check) in [("work", false), ("idle", true)] {
        assert!(sandbox
            .run(
                &["hook", state, "--backend", "opencode"],
                Some(json!({"session_id":"opencode:ses_check","check":check}))
            )
            .status
            .success());
    }
    let id = registered["peer_id"].as_str().unwrap();
    let reply=sandbox.json(&["mcp","--peer-id",id],Some(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"amesh_list_peers","arguments":{"detail":true}}})));
    let peers: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(peers[0]["activity"]["state"], "work");
}

#[test]
fn opencode_doctor_bounds_version_probe() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let path = install_slow_version_probe(&sandbox.root);
    let output = sandbox.run_text(
        &["doctor", "--home", sandbox.root.to_str().unwrap()],
        "",
        &[("PATH", &path)],
    );
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["runtimes"]["opencode"]["available"], true);
    assert_eq!(report["runtimes"]["opencode"]["version"], Value::Null);
}

/* A shell can exit successfully while its child still holds stdout. */
#[cfg(unix)]
#[test]
fn opencode_doctor_does_not_wait_for_a_child_holding_stdout() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    write_script(
        &sandbox.root.join("opencode"),
        "#!/bin/sh\n/bin/sleep 600 &\necho $! > version.pid\necho 1.2.3\n",
    );
    let root = sandbox.root.to_str().unwrap();
    /* the doctor gives the command two seconds, which a slow machine can spend before the child
    starts: then it is asked again */
    let deadline = Instant::now() + STUCK;
    let (output, pid) = loop {
        let output = sandbox.run_text(&["doctor", "--home", root], "", &[("PATH", root)]);
        let pid = fs::read_to_string(sandbox.root.join("version.pid")).unwrap_or_default();
        if !pid.is_empty() {
            break (output, pid);
        }
        assert!(Instant::now() < deadline, "no child: {output:?}");
    };
    /* Fails unless the child is still running, so the doctor did not wait for it. */
    signal(pid.trim(), "-TERM");
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["runtimes"]["opencode"].get("version"),
        Some(&Value::Null)
    );
}

#[test]
fn opencode_subprocess_faults() {
    let sandbox = Sandbox::new();
    let output = sandbox.run(
        &[
            "setup",
            "opencode",
            "--home",
            sandbox.root.to_str().unwrap(),
        ],
        None,
    );
    assert!(output.status.success());
    let mut node = Command::new("node");
    isolate_session_env(&mut node, &sandbox.root)
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/opencode_faults.mjs"
        ))
        .arg(
            sandbox
                .root
                .join(".config/opencode/plugins/amesh/server.js"),
        )
        .arg(&sandbox.root)
        .env("AMESH_STATE", sandbox.root.join("state.json"))
        .env("AMESH_BIND", &sandbox.bind)
        .env("AMESH_TOKEN", "cli-test-token");
    let result = harness_output(&mut node);
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn opencode_tui_open_contracts() {
    let sandbox = Sandbox::new();
    let output = sandbox.run(
        &[
            "setup",
            "opencode",
            "--home",
            sandbox.root.to_str().unwrap(),
        ],
        None,
    );
    assert!(output.status.success());
    let mut node = Command::new("node");
    let result = isolate_session_env(&mut node, &sandbox.root)
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/opencode_tui.mjs"
        ))
        .arg(sandbox.root.join(".config/opencode/plugins/amesh/tui.js"))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn opencode_setup_migrates_owned_single_file_and_preserves_foreign_companion() {
    let sandbox = Sandbox::new();
    let dir = sandbox.root.join(".config/opencode/plugins");
    fs::create_dir_all(dir.join("amesh")).unwrap();
    let legacy = dir.join("amesh.js");
    let companion = dir.join("amesh/tui.js");
    fs::write(&legacy, "/* amesh-plugin:opencode:v1 */\nold plugin").unwrap();
    fs::write(&companion, "foreign plugin").unwrap();
    let args = [
        "setup",
        "opencode",
        "--home",
        sandbox.root.to_str().unwrap(),
    ];
    assert!(!sandbox.run(&args, None).status.success());
    assert!(legacy.exists());
    assert!(!dir.join("amesh/server.js").exists());
    assert_eq!(fs::read_to_string(&companion).unwrap(), "foreign plugin");
    fs::write(&companion, "/* amesh-plugin:opencode:v1 */\nold companion").unwrap();
    assert!(sandbox.run(&args, None).status.success());
    assert!(!legacy.exists());
    assert!(dir.join("amesh/server.js").is_file());
    assert!(fs::read_to_string(&companion)
        .unwrap()
        .contains("router.current"));
}

#[test]
fn opencode_setup_refuses_foreign_directory_and_symlink() {
    let sandbox = Sandbox::new();
    let directory = sandbox.root.join(".config/opencode/plugins/amesh");
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("index.js"), "foreign plugin").unwrap();
    let args = [
        "setup",
        "opencode",
        "--home",
        sandbox.root.to_str().unwrap(),
    ];
    assert!(
        !sandbox.run(&args, None).status.success(),
        "foreign directory must be rejected"
    );
    assert_eq!(
        fs::read_to_string(directory.join("index.js")).unwrap(),
        "foreign plugin"
    );
    assert!(!directory.join("server.js").exists());
    fs::remove_file(directory.join("index.js")).unwrap();
    let target = sandbox.root.join("foreign-target");
    fs::rename(&directory, &target).unwrap();
    symlink_dir(&target, &directory).unwrap();
    assert!(
        !sandbox.run(&args, None).status.success(),
        "symlink must be rejected"
    );
    assert!(!target.join("server.js").exists());
}

#[test]
fn opencode_harness_rejects_missing_state() {
    assert_harness_env_guard("opencode_hook.mjs", false, true);
}

#[test]
fn opencode_harness_rejects_missing_bind() {
    assert_harness_env_guard("opencode_hook.mjs", true, false);
}

#[test]
fn opencode_harness_rejects_missing_both() {
    assert_harness_env_guard("opencode_hook.mjs", false, false);
}
