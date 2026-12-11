use super::*;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::CommandExt;

fn byte_path(root: &Path, name: &[u8]) -> PathBuf {
    root.join(std::ffi::OsString::from_vec(name.to_vec()))
}

fn watch_hub(sandbox: &Sandbox) -> TcpListener {
    let listener = TcpListener::bind(&sandbox.bind).unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

fn assert_hub_untouched(listener: &TcpListener) {
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

fn mcp_in_byte_cwd(sandbox: &Sandbox, cwd: &Path, bind: &str, claimed: bool) -> Output {
    let mut command = sandbox.command();
    command
        .current_dir(cwd)
        .env("AMESH_BACKEND", "claude-code")
        .env("AMESH_BIND", bind)
        .env("AMESH_HUB_START_SECS", "1")
        .arg("mcp");
    if claimed {
        command.args(["--peer-id", "explicit-peer"]);
    }
    let mut child = command.spawn().unwrap();
    let frame = json!({"jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":"amesh_whoami", "arguments":{}}});
    let _ = writeln!(child.stdin.take().unwrap(), "{frame}");
    let deadline = Instant::now() + Duration::from_secs(15);
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    if child.try_wait().unwrap().is_none() {
        child.kill().unwrap();
    }
    child.wait_with_output().unwrap()
}

#[test]
fn non_utf8_mcp_cwd_is_rejected_before_hub_contact_or_registration() {
    let mut sandbox = Sandbox::new();
    let cwd = byte_path(&sandbox.root, b"cwd-\xff");
    fs::create_dir_all(&cwd).unwrap();
    let mut failures = Vec::new();
    for claimed in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let bind = listener.local_addr().unwrap().to_string();
        let output = mcp_in_byte_cwd(&sandbox, &cwd, &bind, claimed);
        let error = String::from_utf8_lossy(&output.stderr);
        if output.status.success() || !error.contains("cwd") || !error.contains("UTF-8") {
            failures.push(format!("stub claimed={claimed}: {output:?}"));
        }
        match listener.accept() {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Ok(_) => failures.push(format!("stub claimed={claimed}: hub contacted")),
            Err(error) => failures.push(format!("stub claimed={claimed}: accept: {error}")),
        }
    }
    sandbox.start();
    for claimed in [false, true] {
        let output = mcp_in_byte_cwd(&sandbox, &cwd, &sandbox.bind, claimed);
        let error = String::from_utf8_lossy(&output.stderr);
        if output.status.success() || !error.contains("cwd") || !error.contains("UTF-8") {
            failures.push(format!("hub claimed={claimed}: {output:?}"));
        }
    }
    let peers = sandbox.json(&["peer", "list"], None);
    if peers.as_array().is_none_or(|peers| !peers.is_empty()) {
        failures.push(format!("unexpected peers: {peers}"));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn non_utf8_pi_agent_directory_is_rejected_before_setup_writes() {
    let sandbox = Sandbox::new();
    let dir = byte_path(&sandbox.root, b"pi-agent-\xff");
    fs::create_dir(&dir).unwrap();
    let output = sandbox
        .command()
        .env("PI_CODING_AGENT_DIR", &dir)
        .args(["setup", "pi"])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        error.contains("PI_CODING_AGENT_DIR") && error.contains("UTF-8"),
        "{error}"
    );
    assert!(!dir.join("extensions/amesh.ts").exists());
}

#[test]
fn non_utf8_pi_agent_directory_is_rejected_before_uninstall() {
    let sandbox = Sandbox::new();
    let dir = byte_path(&sandbox.root, b"pi-agent-\xff");
    fs::create_dir_all(dir.join("extensions")).unwrap();
    let extension = dir.join("extensions/amesh.ts");
    fs::write(&extension, b"keep").unwrap();
    let output = sandbox
        .command()
        .env("PI_CODING_AGENT_DIR", &dir)
        .args(["uninstall", "pi", "--apply", "true"])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        error.contains("PI_CODING_AGENT_DIR") && error.contains("UTF-8"),
        "{error}"
    );
    assert_eq!(fs::read(extension).unwrap(), b"keep");
}

#[test]
fn non_utf8_state_uses_the_requested_database() {
    let mut sandbox = Sandbox::new();
    let state = byte_path(&sandbox.root, b"state-\xff.db");
    sandbox.daemon = Some(
        sandbox
            .command()
            .env("AMESH_STATE", &state)
            .arg("serve")
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while health_name(&sandbox.bind).is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        health_name(&sandbox.bind).is_some(),
        "private hub did not start"
    );
    assert!(state.is_file(), "requested state was not opened");
    assert!(!sandbox.root.join(".amesh/state.db").exists());
}

#[test]
fn non_utf8_home_environment_is_rejected_at_pi_boundary() {
    let sandbox = Sandbox::new();
    let home = byte_path(&sandbox.root, b"home-\xff");
    fs::create_dir_all(&home).unwrap();
    let output = sandbox
        .command()
        .env("HOME", &home)
        .args(["setup", "pi"])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(error.contains("HOME") && error.contains("UTF-8"), "{error}");
    assert!(!home.join(".pi/agent/extensions/amesh.ts").exists());
}

#[test]
fn non_utf8_home_argument_is_rejected_at_pi_boundary() {
    let sandbox = Sandbox::new();
    let home = byte_path(&sandbox.root, b"home-\xff");
    fs::create_dir_all(&home).unwrap();
    let output = sandbox
        .command()
        .args(["setup", "pi", "--home"])
        .arg(&home)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        error.contains("--home") && error.contains("UTF-8"),
        "{error}"
    );
    assert!(!home.join(".pi/agent/extensions/amesh.ts").exists());
}

#[test]
fn non_utf8_inline_home_argument_is_rejected_at_pi_boundary() {
    let sandbox = Sandbox::new();
    let home = byte_path(&sandbox.root, b"home-\xff");
    fs::create_dir_all(&home).unwrap();
    let mut option = std::ffi::OsString::from("--home=");
    option.push(&home);
    let output = sandbox
        .command()
        .args(["setup", "pi"])
        .arg(option)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        error.contains("--home") && error.contains("UTF-8"),
        "{error}"
    );
    assert!(!home.join(".pi/agent/extensions/amesh.ts").exists());
}

#[test]
fn non_utf8_claude_socket_is_reported() {
    let sandbox = Sandbox::new();
    let socket = byte_path(&sandbox.root, b"socket-\xff");
    let output = sandbox
        .command()
        .env("CLAUDE_CODE_MESSAGING_SOCKET", socket)
        .args(["hook", "session", "--backend=claude-code"])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        error.contains("CLAUDE_CODE_MESSAGING_SOCKET") && error.contains("UTF-8"),
        "{error}"
    );
}

#[test]
fn non_utf8_codex_trust_path_is_rejected_before_setup_writes() {
    let sandbox = Sandbox::new();
    let home = byte_path(&sandbox.root, b"codex-\xff");
    fs::create_dir_all(&home).unwrap();
    let output = sandbox
        .command()
        .env("CODEX_HOME", &home)
        .arg("setup")
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        error.contains("CODEX_HOME") && error.contains("UTF-8"),
        "{error}"
    );
    assert!(!sandbox.root.join(".pi/agent/extensions/amesh.ts").exists());
    assert!(!home.join("hooks.json").exists());
}

#[test]
fn non_utf8_attachment_path_is_rejected_before_write() {
    let mut sandbox = Sandbox::new();
    let dir = byte_path(&sandbox.root, b"state-dir-\xff");
    fs::create_dir_all(&dir).unwrap();
    sandbox.daemon = Some(
        sandbox
            .command()
            .env("AMESH_STATE", dir.join("state.db"))
            .arg("serve")
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while health_name(&sandbox.bind).is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let (status, response) = hub_http(
        &sandbox.bind,
        "POST",
        "/attachments",
        Some(&json!({"filename":"a", "content_base64":"eA=="})),
        Duration::from_secs(5),
    )
    .expect("response");
    assert_eq!(status, 500, "{response}");
    assert!(
        response.contains("AMESH_STATE") && response.contains("UTF-8"),
        "{response}"
    );
    assert!(!dir.join("attachments").exists());
}

#[test]
fn non_utf8_multipart_attachment_path_is_rejected_before_write() {
    let mut sandbox = Sandbox::new();
    let dir = byte_path(&sandbox.root, b"form-state-\xff");
    fs::create_dir_all(&dir).unwrap();
    sandbox.daemon = Some(
        sandbox
            .command()
            .env("AMESH_STATE", dir.join("state.db"))
            .arg("serve")
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while health_name(&sandbox.bind).is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        health_name(&sandbox.bind).is_some(),
        "private hub did not start"
    );
    let body = "--mesh-boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.txt\"\r\nContent-Type: text/plain\r\n\r\nhello\r\n--mesh-boundary--\r\n";
    let mut stream = TcpStream::connect(&sandbox.bind).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(stream, "POST /attachments/form HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer cli-test-token\r\nContent-Type: multipart/form-data; boundary=mesh-boundary\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", sandbox.bind, body.len()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 500"), "{response}");
    assert!(
        response.contains("AMESH_STATE") && response.contains("UTF-8"),
        "{response}"
    );
    assert!(!dir.join("attachments").exists());
}

#[test]
fn non_utf8_argv_zero_does_not_panic() {
    let sandbox = Sandbox::new();
    let binary = byte_path(&sandbox.root, b"binary-\xff");
    stage_executable(&sandbox.amesh(), &binary).unwrap();
    let output = sandbox
        .command_for(&binary)
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn non_utf8_executable_path_is_rejected_before_setup_writes() {
    let sandbox = Sandbox::new();
    let binary = byte_path(&sandbox.root, b"binary-\xff");
    stage_executable(&sandbox.amesh(), &binary).unwrap();
    let output = sandbox
        .command_for(&binary)
        .arg0("amesh")
        .args(["setup", "pi"])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        error.contains("executable") && error.contains("UTF-8"),
        "{error}"
    );
    assert!(!sandbox.root.join(".pi/agent/extensions/amesh.ts").exists());
}

#[test]
fn non_utf8_cwd_is_rejected_before_registering() {
    let sandbox = Sandbox::new();
    let hub = watch_hub(&sandbox);
    let cwd = byte_path(&sandbox.root, b"cwd-\xff");
    fs::create_dir_all(&cwd).unwrap();
    let output = sandbox
        .command()
        .current_dir(&cwd)
        .args(["peer", "register"])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert_ne!(output.status.code(), Some(101), "{error}");
    assert!(error.contains("cwd") && error.contains("UTF-8"), "{error}");
    assert_hub_untouched(&hub);
}

#[test]
fn non_utf8_inline_peer_path_is_rejected_before_registering() {
    let sandbox = Sandbox::new();
    let hub = watch_hub(&sandbox);
    let mut option = std::ffi::OsString::from("--path=");
    option.push(byte_path(&sandbox.root, b"cwd-\xff"));
    let output = sandbox
        .command()
        .args(["peer", "register"])
        .arg(option)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        error.contains("--path") && error.contains("UTF-8"),
        "{error}"
    );
    assert_hub_untouched(&hub);
}

#[test]
fn non_utf8_inline_bridge_path_reports_the_argument() {
    let sandbox = Sandbox::new();
    let mut option = std::ffi::OsString::from("--path=");
    option.push(byte_path(&sandbox.root, b"cwd-\xff"));
    let output = sandbox
        .command()
        .arg("bridge")
        .arg(option)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        error.contains("--path") && error.contains("UTF-8"),
        "{error}"
    );
}

#[test]
fn non_utf8_separate_bridge_path_reports_the_argument() {
    let sandbox = Sandbox::new();
    let hub = watch_hub(&sandbox);
    let path = byte_path(&sandbox.root, b"cwd-\xff");
    let output = sandbox
        .command()
        .args(["bridge", "--path"])
        .arg(path)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        error.contains("--path") && error.contains("UTF-8"),
        "{error}"
    );
    assert_hub_untouched(&hub);
}

#[test]
fn non_utf8_inline_cwd_argument_rejects_the_project_root() {
    let mut sandbox = Sandbox::new();
    let cwd = byte_path(&sandbox.root, b"cwd-\xff");
    fs::create_dir_all(&cwd).unwrap();
    sandbox.start();
    let mut option = std::ffi::OsString::from("--cwd=");
    option.push(&cwd);
    let output = sandbox
        .command()
        .args(["peer", "list"])
        .arg(option)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        error.contains("project root") && error.contains("UTF-8"),
        "{error}"
    );
}

#[test]
fn non_utf8_tui_cwd_reports_project_root() {
    let sandbox = Sandbox::new();
    let cwd = byte_path(&sandbox.root, b"cwd-\xff");
    fs::create_dir_all(&cwd).unwrap();
    let mut child = sandbox
        .command()
        .current_dir(&cwd)
        .arg("tui")
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    if child.try_wait().unwrap().is_none() {
        child.kill().unwrap();
        child.wait().unwrap();
        panic!("tui did not reject the project root");
    }
    let output = child.wait_with_output().unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        error.contains("project root") && error.contains("UTF-8"),
        "{error}"
    );
}

#[test]
fn explicit_circle_bypasses_non_utf8_cwd_lookup() {
    let mut sandbox = Sandbox::new();
    let cwd = byte_path(&sandbox.root, b"cwd-\xff");
    fs::create_dir_all(&cwd).unwrap();
    sandbox.start();
    let output = sandbox
        .command()
        .args(["peer", "list", "--cwd"])
        .arg(&cwd)
        .args(["--circle", "chosen"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(serde_json::from_slice::<Value>(&output.stdout)
        .unwrap()
        .is_array());
}

#[test]
fn attach_reads_a_file_inside_a_non_utf8_directory() {
    let mut sandbox = Sandbox::new();
    let dir = byte_path(&sandbox.root, b"input-\xff");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("hello.txt");
    fs::write(&file, b"hello").unwrap();
    sandbox.start();
    let output = sandbox
        .command()
        .args(["peer", "attach"])
        .arg(file)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["filename"], "hello.txt");
}

#[test]
fn hook_hold_opens_a_non_utf8_path() {
    let sandbox = Sandbox::new();
    let path = byte_path(&sandbox.root, b"hold-\xff");
    let mut child = sandbox
        .command()
        .args(["hook", "hold"])
        .arg(&path)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while fs::read(&path).map_or(true, |data| data.is_empty()) && Instant::now() < deadline {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let written = fs::read(&path);
    let _ = child.kill();
    let _ = child.wait();
    assert!(!written.unwrap().is_empty());
}

fn rejects_host_config_dir(variable: &str, backend: &str) {
    let sandbox = Sandbox::new();
    let dir = byte_path(&sandbox.root, b"profile-\xff");
    fs::create_dir_all(&dir).unwrap();
    let output = sandbox
        .command()
        .env(variable, &dir)
        .args(["setup", backend])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        error.contains(variable) && error.contains("UTF-8"),
        "{error}"
    );
    assert!(!dir.join("settings.json").exists());
    assert!(!dir.join("plugins/amesh/server.js").exists());
    assert!(!dir.join("opencode/plugins/amesh/server.js").exists());
}

#[test]
fn non_utf8_claude_config_is_rejected_before_setup_writes() {
    rejects_host_config_dir("CLAUDE_CONFIG_DIR", "claude-code");
}

#[test]
fn non_utf8_opencode_config_is_rejected_before_setup_writes() {
    rejects_host_config_dir("OPENCODE_CONFIG_DIR", "opencode");
}

#[test]
fn non_utf8_xdg_config_is_rejected_before_setup_writes() {
    rejects_host_config_dir("XDG_CONFIG_HOME", "opencode");
}

#[test]
fn non_utf8_codex_home_is_rejected_before_hook_input_or_registration() {
    let sandbox = Sandbox::new();
    let hub = watch_hub(&sandbox);
    let dir = byte_path(&sandbox.root, b"codex-\xff");
    fs::create_dir_all(&dir).unwrap();
    let mut child = sandbox
        .command()
        .env("CODEX_HOME", &dir)
        .args(["hook", "prompt", "--backend=codex"])
        .spawn()
        .unwrap();
    let input = json!({"session_id": "native-path", "cwd": sandbox.root});
    let _ = writeln!(child.stdin.take().unwrap(), "{input}");
    let output = child.wait_with_output().unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        error.contains("CODEX_HOME") && error.contains("UTF-8"),
        "{error}"
    );
    assert!(!sandbox.root.join("state.db").exists());
    assert_hub_untouched(&hub);
}

#[test]
fn non_utf8_home_remains_usable_by_the_hub() {
    let mut sandbox = Sandbox::new();
    let home = byte_path(&sandbox.root, b"hub-home-\xff");
    fs::create_dir_all(&home).unwrap();
    sandbox.daemon = Some(
        sandbox
            .command()
            .env("HOME", &home)
            .env_remove("AMESH_STATE")
            .arg("serve")
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while health_name(&sandbox.bind).is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        health_name(&sandbox.bind).is_some(),
        "private hub did not start"
    );
    assert!(home.join(".amesh/state.db").is_file());
    assert!(!sandbox.root.join(".amesh/state.db").exists());
}

#[test]
fn irrelevant_non_utf8_host_variable_does_not_block_pi_setup() {
    let sandbox = Sandbox::new();
    let codex = byte_path(&sandbox.root, b"codex-\xff");
    let output = sandbox
        .command()
        .env("CODEX_HOME", &codex)
        .args(["setup", "pi"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(sandbox.root.join(".pi/agent/extensions/amesh.ts").exists());
}

#[test]
fn non_utf8_attachment_filename_is_rejected_before_upload() {
    let sandbox = Sandbox::new();
    let hub = watch_hub(&sandbox);
    let file = byte_path(&sandbox.root, b"attachment-\xff");
    fs::write(&file, b"content").unwrap();
    let output = sandbox
        .command()
        .args(["peer", "attach"])
        .arg(&file)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        error.contains("attach filename") && error.contains("UTF-8"),
        "{error}"
    );
    assert_hub_untouched(&hub);
}

#[test]
fn non_utf8_later_host_directory_is_rejected_before_any_setup_writes() {
    let sandbox = Sandbox::new();
    let dir = byte_path(&sandbox.root, b"xdg-\xff");
    fs::create_dir_all(&dir).unwrap();
    let output = sandbox
        .command()
        .env("XDG_CONFIG_HOME", &dir)
        .arg("setup")
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        error.contains("XDG_CONFIG_HOME") && error.contains("UTF-8"),
        "{error}"
    );
    assert!(!sandbox.root.join(".pi/agent/extensions/amesh.ts").exists());
    assert!(!sandbox.root.join(".claude/settings.json").exists());
    assert!(!sandbox.root.join(".codex/hooks.json").exists());
    assert!(!sandbox.root.join(".codex/config.toml").exists());
    assert!(!dir.join("opencode/plugins/amesh/server.js").exists());
}

#[test]
fn non_utf8_codex_home_alias_is_rejected_before_setup_writes() {
    let sandbox = Sandbox::new();
    let dir = sandbox.root.join("codex-real");
    fs::create_dir_all(&dir).unwrap();
    let alias = byte_path(&sandbox.root, b"codex-\xff");
    std::os::unix::fs::symlink(&dir, &alias).unwrap();
    let output = sandbox
        .command()
        .env("CODEX_HOME", &alias)
        .args(["setup", "codex"])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        error.contains("CODEX_HOME") && error.contains("UTF-8"),
        "{error}"
    );
    assert!(!dir.join("hooks.json").exists());
}

#[test]
fn non_utf8_home_alias_is_rejected_at_pi_boundary() {
    let sandbox = Sandbox::new();
    let dir = sandbox.root.join("home-real");
    fs::create_dir_all(&dir).unwrap();
    let alias = byte_path(&sandbox.root, b"home-\xff");
    std::os::unix::fs::symlink(&dir, &alias).unwrap();
    let output = sandbox
        .command()
        .env("HOME", &alias)
        .args(["setup", "pi"])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(error.contains("HOME") && error.contains("UTF-8"), "{error}");
    assert!(!dir.join(".pi/agent/extensions/amesh.ts").exists());
}

#[test]
fn non_utf8_codex_home_is_rejected_before_mcp_starts_the_hub() {
    let sandbox = Sandbox::new();
    let hub = watch_hub(&sandbox);
    let dir = byte_path(&sandbox.root, b"codex-\xff");
    fs::create_dir_all(&dir).unwrap();
    let output = sandbox
        .command()
        .env("CODEX_HOME", &dir)
        .env("AMESH_BACKEND", "codex")
        .arg("mcp")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        error.contains("CODEX_HOME") && error.contains("UTF-8"),
        "{error}"
    );
    assert!(!sandbox.root.join("state.db").exists());
    assert_hub_untouched(&hub);
}

#[test]
fn non_utf8_codex_home_is_rejected_before_bridge_hub_contact() {
    let sandbox = Sandbox::new();
    let hub = watch_hub(&sandbox);
    let dir = byte_path(&sandbox.root, b"codex-\xff");
    fs::create_dir_all(&dir).unwrap();
    let mut child = sandbox
        .command()
        .env("CODEX_HOME", &dir)
        .args(["bridge", "--peer-id", "p", "--thread-id", "t"])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    if child.try_wait().unwrap().is_none() {
        child.kill().unwrap();
    }
    let output = child.wait_with_output().unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        error.contains("CODEX_HOME") && error.contains("UTF-8"),
        "{error}"
    );
    assert_hub_untouched(&hub);
}

#[test]
fn review_non_utf8_git_root_cannot_fall_back_to_unicode_cwd() {
    let mut sandbox = Sandbox::new();
    let gitdir = byte_path(&sandbox.root, b"git-\xff");
    assert!(Command::new("git")
        .env("HOME", &sandbox.root)
        .args(["init", "--bare", "--quiet"])
        .arg(&gitdir)
        .status()
        .unwrap()
        .success());
    let found = Command::new("git")
        .current_dir(&sandbox.root)
        .env("GIT_DIR", &gitdir)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .unwrap();
    assert!(found.status.success());
    assert!(found.stdout.contains(&0xff), "{found:?}");
    sandbox.start();
    let output = sandbox
        .command()
        .env("GIT_DIR", &gitdir)
        .args(["peer", "register", "--name", "review-root"])
        .output()
        .unwrap();
    let peers = sandbox.json(&["peer", "list"], None);
    assert!(
        !output.status.success()
            && String::from_utf8_lossy(&output.stderr).contains("project root")
            && String::from_utf8_lossy(&output.stderr).contains(r"git-\xff"),
        "git output={found:?}; registration={output:?}; peers={peers}"
    );
    assert!(peers.as_array().unwrap().is_empty(), "{peers}");
}

#[test]
fn review_doctor_checks_state_before_hub_contact() {
    let sandbox = Sandbox::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let state = byte_path(&sandbox.root, b"state-\xff");
    let output = sandbox
        .command()
        .env("AMESH_BIND", listener.local_addr().unwrap().to_string())
        .env("AMESH_STATE", state)
        .arg("doctor")
        .output()
        .unwrap();
    assert!(
        !output.status.success() && String::from_utf8_lossy(&output.stderr).contains("AMESH_STATE"),
        "{output:?}"
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "doctor contacted hub before rejecting state"
    );
}

#[test]
fn review_peer_list_checks_circle_before_hub_contact() {
    let sandbox = Sandbox::new();
    let bad = byte_path(&sandbox.root, b"cwd-\xff");
    fs::create_dir(&bad).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let output = sandbox
        .command()
        .env("AMESH_BIND", listener.local_addr().unwrap().to_string())
        .args(["peer", "list", "--cwd"])
        .arg(bad)
        .output()
        .unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "peer list contacted hub before refusing invalid root: {output:?}"
    );
    assert!(
        !output.status.success()
            && String::from_utf8_lossy(&output.stderr).contains("project root"),
        "{output:?}"
    );
}

#[test]
fn review_hook_ws_checks_cwd_before_hub_contact() {
    let sandbox = Sandbox::new();
    let cwd = byte_path(&sandbox.root, b"cwd-\xff");
    fs::create_dir(&cwd).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut child = sandbox
        .command()
        .current_dir(cwd)
        .env("AMESH_BIND", listener.local_addr().unwrap().to_string())
        .env("AMESH_HUB_START_SECS", "1")
        .args([
            "hook",
            "ws",
            "--backend",
            "codex",
            "--peer-id",
            "review-peer",
        ])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let exited = child.try_wait().unwrap().is_some();
    if !exited {
        child.kill().unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "hook ws contacted hub: exited={exited}, {output:?}"
    );
    assert!(
        exited
            && !output.status.success()
            && String::from_utf8_lossy(&output.stderr).contains("UTF-8"),
        "{output:?}"
    );
}

#[test]
fn gc_accepts_non_utf8_state_name_without_candidates() {
    let sandbox = Sandbox::new();
    let state = byte_path(&sandbox.root, b"state-\xff.db");
    let output = sandbox
        .command()
        .env("AMESH_STATE", &state)
        .args(["gc", "--apply", "false"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["ok"],
        true
    );
    assert!(!state.exists());
}

#[test]
fn gc_ignores_non_utf8_attachment_directory() {
    let sandbox = Sandbox::new();
    let attachments = sandbox.root.join("attachments");
    let foreign = byte_path(&attachments, b"foreign-\xff");
    fs::create_dir_all(&foreign).unwrap();
    let output = sandbox
        .command()
        .args(["gc", "--apply", "false", "--attachments-days", "0"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(foreign.is_dir());
}

#[test]
fn gc_rejects_non_utf8_attachment_candidate_before_contact() {
    let sandbox = Sandbox::new();
    let attachments = sandbox.root.join("attachments");
    fs::create_dir_all(&attachments).unwrap();
    let file = byte_path(&attachments, b"attachment-\xff");
    let handle = fs::File::create(&file).unwrap();
    handle
        .set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH))
        .unwrap();
    drop(handle);
    let hub = TcpListener::bind("127.0.0.1:0").unwrap();
    hub.set_nonblocking(true).unwrap();
    let output = sandbox
        .command()
        .env("AMESH_BIND", hub.local_addr().unwrap().to_string())
        .args(["gc", "--apply", "true", "--attachments-days", "0"])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains(&format!("{file:?}")),
        "{output:?}"
    );
    assert!(error.contains("UTF-8"), "{error}");
    assert!(file.exists());
    assert_eq!(
        hub.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn gc_checks_resolved_candidates_before_hub_contact() {
    let sandbox = Sandbox::new();
    let real = byte_path(&sandbox.root, b"actual-\xff");
    fs::create_dir_all(&real).unwrap();
    let state = real.join("state.db");
    fs::write(&state, b"").unwrap();
    let alias = sandbox.root.join("state-link.db");
    std::os::unix::fs::symlink(&state, &alias).unwrap();
    let marker = real.join("hook-ws-amesh-cli-audit.log");
    fs::write(&marker, b"keep").unwrap();
    let hub = TcpListener::bind("127.0.0.1:0").unwrap();
    hub.set_nonblocking(true).unwrap();
    let output = sandbox
        .command()
        .env("AMESH_STATE", &alias)
        .env("AMESH_BIND", hub.local_addr().unwrap().to_string())
        .args(["gc", "--apply", "true"])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains(&format!("{marker:?}")),
        "{output:?}"
    );
    assert!(marker.exists());
    assert_eq!(
        hub.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn hook_ws_stops_on_non_utf8_git_root_without_registering() {
    let mut sandbox = Sandbox::new();
    let gitdir = byte_path(&sandbox.root, b"git-\xff");
    assert!(Command::new("git")
        .env("HOME", &sandbox.root)
        .env_remove("GIT_DIR")
        .args(["init", "--bare", "--quiet"])
        .arg(&gitdir)
        .status()
        .unwrap()
        .success());
    sandbox.start();
    let mut child = sandbox
        .command()
        .env("GIT_DIR", &gitdir)
        .args([
            "hook",
            "ws",
            "--backend",
            "codex",
            "--peer-id",
            "review-peer",
        ])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let exited = child.try_wait().unwrap().is_some();
    if !exited {
        child.kill().unwrap();
    }
    let output = child.wait_with_output().unwrap();
    let peers = sandbox.json(&["peer", "list"], None);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        exited && !output.status.success() && error.contains("project root"),
        "{output:?}; peers={peers}"
    );
    assert!(peers.as_array().unwrap().is_empty(), "{peers}");
}

#[test]
fn hook_ws_without_transport_ignores_non_utf8_cwd() {
    let sandbox = Sandbox::new();
    let cwd = byte_path(&sandbox.root, b"cwd-\xff");
    fs::create_dir(&cwd).unwrap();
    let hub = TcpListener::bind("127.0.0.1:0").unwrap();
    hub.set_nonblocking(true).unwrap();
    for backend in ["pi", "claude-code", "unknown"] {
        let output = sandbox
            .command()
            .current_dir(&cwd)
            .env("AMESH_BIND", hub.local_addr().unwrap().to_string())
            .env_remove("CLAUDE_CODE_MESSAGING_SOCKET")
            .args([
                "hook",
                "ws",
                "--backend",
                backend,
                "--peer-id",
                "review-peer",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{backend}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("not draining"),
            "{backend}: {output:?}"
        );
        assert_eq!(
            hub.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

#[test]
fn doctor_home_checks_codex_socket_before_hub_contact() {
    let sandbox = Sandbox::new();
    let codex = byte_path(&sandbox.root, b"codex-\xff");
    fs::create_dir(&codex).unwrap();
    let hub = watch_hub(&sandbox);
    let output = sandbox
        .command()
        .env("CODEX_HOME", &codex)
        .args(["doctor", "--home", sandbox.root.to_str().unwrap()])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains("CODEX_HOME") && error.contains("UTF-8"),
        "{output:?}"
    );
    assert_hub_untouched(&hub);
}

#[test]
fn codex_mcp_with_non_utf8_git_root_stays_unbound_and_answers() {
    let mut sandbox = Sandbox::new();
    let gitdir = byte_path(&sandbox.root, b"git-\xff");
    assert!(Command::new("git")
        .env("HOME", &sandbox.root)
        .env_remove("GIT_DIR")
        .args(["init", "--bare", "--quiet"])
        .arg(&gitdir)
        .status()
        .unwrap()
        .success());
    sandbox.start();
    let log = sandbox.root.join("mcp-root.log");
    let mut child = KillChild(Some(
        sandbox
            .command()
            .env("GIT_DIR", &gitdir)
            .env("AMESH_BACKEND", "codex")
            .env("CODEX_THREAD_ID", "thread-1")
            .stderr(Stdio::from(fs::File::create(&log).unwrap()))
            .arg("mcp")
            .spawn()
            .unwrap(),
    ));
    let output = child.0.as_mut().unwrap().stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(output).lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let call = json!({"jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":"amesh_whoami", "arguments":{}, "_meta":{"threadId":"thread-1"}}});
    writeln!(child.0.as_mut().unwrap().stdin.as_mut().unwrap(), "{call}").unwrap();
    let first = rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
    let first: Value = serde_json::from_str(&first).unwrap();
    let before = fs::read_to_string(&log)
        .unwrap()
        .matches("project root")
        .count();
    std::thread::sleep(Duration::from_secs(10));
    let during = fs::read_to_string(&log)
        .unwrap()
        .matches("project root")
        .count();
    let list = json!({"jsonrpc":"2.0", "id":2, "method":"tools/list"});
    writeln!(child.0.as_mut().unwrap().stdin.as_mut().unwrap(), "{list}").unwrap();
    let second = rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
    let second: Value = serde_json::from_str(&second).unwrap();
    let alive = child.0.as_mut().unwrap().try_wait().unwrap().is_none();
    let peers = sandbox.json(&["peer", "list"], None);
    drop(child.0.as_mut().unwrap().stdin.take());
    let status = child.0.as_mut().unwrap().wait().unwrap();
    reader.join().unwrap();
    let stderr = fs::read_to_string(&log).unwrap();
    eprintln!("first={first}; second={second}; alive={alive}; peers={peers}; project-root logs before={before} after-10s={during}; stderr={stderr}");
    assert!(
        first["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("not bound")),
        "{first}"
    );
    assert_eq!(second["id"], 2, "{second}");
    assert!(second["result"].is_object(), "{second}");
    assert!(alive && status.success());
    assert!(peers.as_array().unwrap().is_empty(), "{peers}");
    assert!(
        stderr.contains("project root") && stderr.contains(r"git-\xff"),
        "{stderr}"
    );
    assert!(
        during >= before && during - before <= 10,
        "before={before} after={during}; {stderr}"
    );
}

#[test]
fn review_v4_doctor_checks_pi_extension_path_before_hub_contact() {
    let sandbox = Sandbox::new();
    let real = byte_path(&sandbox.root, b"home-\xff");
    fs::create_dir_all(real.join(".pi/agent/extensions")).unwrap();
    fs::write(
        real.join(".pi/agent/extensions/amesh.ts"),
        "export default function AmeshHooks() {}",
    )
    .unwrap();
    let alias = sandbox.root.join("home-alias");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let home = sandbox.root.join("profile");
    fs::create_dir(&home).unwrap();
    let hub = watch_hub(&sandbox);
    let output = sandbox
        .command()
        .env("HOME", &alias)
        .env("CLAUDE_CONFIG_DIR", &home)
        .env("CODEX_HOME", &home)
        .env("OPENCODE_CONFIG_DIR", &home)
        .arg("doctor")
        .output()
        .unwrap();
    assert!(
        !output.status.success() && String::from_utf8_lossy(&output.stderr).contains("UTF-8"),
        "{output:?}"
    );
    assert_hub_untouched(&hub);
}

#[test]
fn review_v4_gc_home_does_not_refuse_a_candidate_it_cannot_report() {
    let sandbox = Sandbox::new();
    let home = sandbox.root.join("home");
    let real = byte_path(&sandbox.root, b"actual-\xff");
    fs::create_dir_all(home.join(".amesh")).unwrap();
    fs::create_dir_all(&real).unwrap();
    fs::write(real.join("state.db"), "").unwrap();
    std::os::unix::fs::symlink(real.join("state.db"), home.join(".amesh/state.db")).unwrap();
    let marker = real.join("hook-ws-foreign.log");
    fs::write(&marker, "keep").unwrap();
    let output = sandbox
        .command()
        .args(["gc", "--home", home.to_str().unwrap(), "--apply", "false"])
        .output()
        .unwrap();
    let kept = marker.exists();
    if kept {
        fs::remove_file(&marker).unwrap();
    }
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["removed"],
        json!([])
    );
    assert!(kept);
}

#[test]
fn doctor_without_owned_pi_extension_reports_reachable_hub() {
    let mut sandbox = Sandbox::new();
    let real = byte_path(&sandbox.root, b"home-\xff");
    let extensions = real.join(".pi/agent/extensions");
    fs::create_dir_all(&extensions).unwrap();
    let alias = sandbox.root.join("home-alias");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let profile = sandbox.root.join("profile");
    fs::create_dir(&profile).unwrap();
    sandbox.start();
    let mut errors = Vec::new();
    for (case, source) in [
        ("missing", None),
        ("unowned", Some("export default function Other() {}")),
    ] {
        if let Some(source) = source {
            fs::write(extensions.join("amesh.ts"), source).unwrap();
        }
        let output = sandbox
            .command()
            .env("HOME", &alias)
            .env("CLAUDE_CONFIG_DIR", &profile)
            .env("CODEX_HOME", &profile)
            .env("OPENCODE_CONFIG_DIR", &profile)
            .arg("doctor")
            .output()
            .unwrap();
        let report = serde_json::from_slice::<Value>(&output.stdout).unwrap_or(Value::Null);
        if !output.status.success()
            || report["daemon"]["ok"] != true
            || report["runtimes"]["pi"]["hooks_installed"] != false
            || !report["runtimes"]["pi"]["extension"].is_null()
        {
            errors.push(format!("{case}: {output:?}; report={report}"));
        }
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

#[test]
fn gc_keeps_non_utf8_pi_inbox_entries() {
    let sandbox = Sandbox::new();
    let dir = sandbox.root.join(".pi/agent/amesh-inbox");
    fs::create_dir_all(&dir).unwrap();
    let file = byte_path(&dir, b"journal-\xff.jsonl");
    fs::write(&file, b"keep").unwrap();
    for apply in ["false", "true"] {
        let report = sandbox.json(
            &[
                "gc",
                "--home",
                sandbox.root.to_str().unwrap(),
                "--apply",
                apply,
            ],
            None,
        );
        assert_eq!(report["pi_inbox"]["kept"][0]["name"], "non-UTF-8 entry");
        assert_eq!(fs::read(&file).unwrap(), b"keep");
    }
}
