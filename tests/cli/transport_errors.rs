use super::*;

#[derive(Clone, Copy)]
enum ResponseLoss {
    Empty,
    Timeout,
    Truncated,
    TruncatedThenReply,
    Redirect,
}

struct LostResponse {
    bind: String,
    accepted: Arc<AtomicUsize>,
    writes: Arc<AtomicUsize>,
    redirects: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LostResponse {
    fn start(loss: ResponseLoss) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let bind = listener.local_addr().unwrap().to_string();
        listener.set_nonblocking(true).unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let writes = Arc::new(AtomicUsize::new(0));
        let redirects = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn({
            let advertised = bind.clone();
            let accepted = accepted.clone();
            let writes = writes.clone();
            let redirects = redirects.clone();
            let stop = stop.clone();
            move || {
                while !stop.load(Ordering::SeqCst) {
                    let (stream, _) = match listener.accept() {
                        Ok(pair) => pair,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        Err(e) => panic!("{e}"),
                    };
                    accepted.fetch_add(1, Ordering::SeqCst);
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut reader = BufReader::new(stream);
                    let mut first = String::new();
                    if reader.read_line(&mut first).unwrap() == 0 {
                        continue;
                    }
                    let mut length = 0;
                    loop {
                        let mut header = String::new();
                        if reader.read_line(&mut header).unwrap() == 0 {
                            break;
                        }
                        if header == "\r\n" {
                            break;
                        }
                        if let Some((key, value)) = header.split_once(':') {
                            if key.eq_ignore_ascii_case("content-length") {
                                length = value.trim().parse().unwrap();
                            }
                        }
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    if first.starts_with("GET /health ") {
                        let body = r#"{"ok":true,"name":"amesh"}"#;
                        write!(
                            reader.get_mut(),
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                        .unwrap();
                        continue;
                    }
                    if first.contains(" /replay ") {
                        redirects.fetch_add(1, Ordering::SeqCst);
                        write!(
                            reader.get_mut(),
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                        )
                        .unwrap();
                        continue;
                    }
                    let count = writes.fetch_add(1, Ordering::SeqCst) + 1;
                    match loss {
                        ResponseLoss::Timeout => {
                            while !stop.load(Ordering::SeqCst) {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                        }
                        ResponseLoss::TruncatedThenReply if count > 1 => {
                            let body = r#"{"correlation_id":"ask-1","open":false,"reply":"pong"}"#;
                            write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
                        }
                        ResponseLoss::Truncated | ResponseLoss::TruncatedThenReply => {
                            write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{{}}").unwrap();
                        }
                        ResponseLoss::Redirect => {
                            write!(
                                reader.get_mut(),
                                "HTTP/1.1 302 Found\r\nLocation: http://{advertised}/replay\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            )
                            .unwrap();
                        }
                        ResponseLoss::Empty => {}
                    }
                }
            }
        });
        Self {
            bind,
            accepted,
            writes,
            redirects,
            stop,
            thread: Some(thread),
        }
    }
}
impl Drop for LostResponse {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Err(error) = self.thread.take().unwrap().join() {
            if !std::thread::panicking() {
                std::panic::resume_unwind(error);
            }
        }
    }
}

fn closed_loopback() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let bind = listener.local_addr().unwrap().to_string();
    drop(listener);
    bind
}

fn unknown_ack(stderr: &str, bind: &str) {
    assert!(stderr.contains("amesh hub response incomplete"), "{stderr}");
    assert!(stderr.contains("outcome unknown"), "{stderr}");
    assert!(stderr.contains("check state before retrying"), "{stderr}");
    assert!(stderr.contains("POST /ack"), "{stderr}");
    assert!(stderr.contains(bind), "{stderr}");
}

fn lost_ack(loss: ResponseLoss) {
    let sandbox = Sandbox::new();
    let hub = LostResponse::start(loss);
    let output = sandbox.run_text(
        &["peer", "ack", "ask-1", "--message", "answer"],
        "",
        &[("AMESH_BIND", &hub.bind)],
    );
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    unknown_ack(&error, &hub.bind);
    assert_eq!(
        hub.writes.load(Ordering::SeqCst),
        1,
        "write is never automatically retried"
    );
}

#[test]
fn lost_response_reads_a_request_after_accepting_the_connection() {
    let hub = LostResponse::start(ResponseLoss::Truncated);
    let mut client = TcpStream::connect(&hub.bind).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while hub.accepted.load(Ordering::SeqCst) == 0 {
        assert!(
            Instant::now() < deadline,
            "fixture must accept the connection"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    client
        .write_all(b"POST /ack HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}")
        .unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.ends_with("\r\n\r\n{}"), "{response:?}");
    assert_eq!(hub.writes.load(Ordering::SeqCst), 1);
}

#[test]
fn lost_response_reports_worker_failure_and_preserves_an_existing_panic() {
    for already_panicking in [false, true] {
        let result = std::panic::catch_unwind(|| {
            let _hub = LostResponse {
                bind: String::new(),
                accepted: Arc::new(AtomicUsize::new(0)),
                writes: Arc::new(AtomicUsize::new(0)),
                redirects: Arc::new(AtomicUsize::new(0)),
                stop: Arc::new(AtomicBool::new(false)),
                thread: Some(std::thread::spawn(|| panic!("injected worker failure"))),
            };
            if already_panicking {
                panic!("original test failure");
            }
        });
        let error = result.expect_err("worker failures must remain visible");
        let expected = if already_panicking {
            "original test failure"
        } else {
            "injected worker failure"
        };
        assert_eq!(error.downcast_ref::<&str>(), Some(&expected));
        eprintln!("worker panic reported; existing panic={already_panicking}");
    }
}

#[test]
fn completed_write_with_lost_response_is_unknown() {
    lost_ack(ResponseLoss::Empty);
}

#[test]
fn completed_write_with_timeout_is_unknown() {
    lost_ack(ResponseLoss::Timeout);
}

#[test]
fn completed_write_with_truncated_response_is_unknown() {
    lost_ack(ResponseLoss::Truncated);
}

#[test]
fn refused_connect_keeps_connect_diagnostic() {
    let sandbox = Sandbox::new();
    let bind = closed_loopback();
    let output = sandbox.run_text(
        &["peer", "ack", "ask-1", "--message", "answer"],
        "",
        &[("AMESH_BIND", &bind)],
    );
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(error.contains("amesh daemon unreachable"), "{error}");
    assert!(error.contains("amesh doctor"), "{error}");
    assert!(!error.contains("outcome unknown"), "{error}");
}

#[test]
fn hook_transport_loss_stays_successful() {
    let sandbox = Sandbox::new();
    let hub = LostResponse::start(ResponseLoss::Empty);
    let output = sandbox.run_text(
        &["hook", "prompt", "--backend", "pi"],
        &json!({"session_id":"test-session", "cwd":sandbox.root}).to_string(),
        &[("AMESH_BIND", &hub.bind)],
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(hub.writes.load(Ordering::SeqCst), 1);
    assert_eq!(
        hub.accepted.load(Ordering::SeqCst),
        1,
        "no health preflight or replay"
    );
}

#[test]
fn hook_truncated_response_stays_successful() {
    let sandbox = Sandbox::new();
    let hub = LostResponse::start(ResponseLoss::Truncated);
    let output = sandbox.run_text(
        &["hook", "prompt", "--backend", "pi"],
        &json!({"session_id":"test-session", "cwd":sandbox.root}).to_string(),
        &[("AMESH_BIND", &hub.bind)],
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(hub.writes.load(Ordering::SeqCst), 1);
}

#[test]
fn pi_prompt_starts_the_hub_after_a_refused_registration() {
    let sandbox = Sandbox::new();
    let session = sandbox.id("cold-prompt");
    let output = sandbox.run_text(
        &["hook", "prompt", "--backend", "pi", "--peer-id", session],
        &json!({"session_id": session, "cwd": sandbox.root}).to_string(),
        &[],
    );
    assert!(output.status.success(), "{output:?}");
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["peer_id"], session);
    assert_eq!(reply["inbox"], json!([]));
}

#[test]
fn session_registration_lost_response_explains_unknown_outcome() {
    let sandbox = Sandbox::new();
    let hub = LostResponse::start(ResponseLoss::Empty);
    let output = sandbox.run_text(
        &["hook", "session", "--backend", "claude-code"],
        &json!({"session_id":"test-session", "cwd":sandbox.root}).to_string(),
        &[("AMESH_BIND", &hub.bind)],
    );
    assert!(output.status.success(), "{output:?}");
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    let text = body["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(text.contains("may already be registered"), "{text}");
    assert!(text.contains("amesh peer list"), "{text}");
    assert_eq!(hub.writes.load(Ordering::SeqCst), 1);
}

#[test]
fn wait_recovers_after_truncated_response() {
    let sandbox = Sandbox::new();
    let hub = LostResponse::start(ResponseLoss::TruncatedThenReply);
    let output = sandbox.run_text(
        &["peer", "wait", "ask-1", "--timeout-seconds", "8"],
        "",
        &[("AMESH_BIND", &hub.bind)],
    );
    assert!(output.status.success(), "{output:?}");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["reply"], "pong");
    assert_eq!(
        hub.writes.load(Ordering::SeqCst),
        2,
        "one truncated request followed by one successful wait"
    );
}

#[test]
fn request_reaches_the_hub_without_curl_on_path() {
    let sandbox = Sandbox::new();
    let empty = sandbox.root.join("empty-path");
    fs::create_dir(&empty).unwrap();
    let hub = LostResponse::start(ResponseLoss::Empty);
    let output = sandbox.run_text(
        &["peer", "ack", "ask-1", "--message", "answer"],
        "",
        &[
            ("AMESH_BIND", hub.bind.as_str()),
            ("PATH", empty.to_str().unwrap()),
        ],
    );
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    unknown_ack(&error, &hub.bind);
    assert!(
        !error.to_ascii_lowercase().contains("curl"),
        "runtime must not invoke curl: {error}"
    );
    assert_eq!(hub.writes.load(Ordering::SeqCst), 1);
}

#[test]
fn http_proxy_env_does_not_divert_loopback() {
    let sandbox = Sandbox::new();
    let hub = LostResponse::start(ResponseLoss::Empty);
    let proxy = LostResponse::start(ResponseLoss::Empty);
    let proxy_url = format!("http://{}", proxy.bind);
    let output = sandbox.run_text(
        &["peer", "ack", "ask-1", "--message", "answer"],
        "",
        &[
            ("AMESH_BIND", hub.bind.as_str()),
            ("HTTP_PROXY", proxy_url.as_str()),
            ("http_proxy", proxy_url.as_str()),
            ("HTTPS_PROXY", proxy_url.as_str()),
            ("https_proxy", proxy_url.as_str()),
            ("ALL_PROXY", proxy_url.as_str()),
            ("all_proxy", proxy_url.as_str()),
            ("NO_PROXY", ""),
            ("no_proxy", ""),
        ],
    );
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    unknown_ack(&error, &hub.bind);
    assert_eq!(hub.writes.load(Ordering::SeqCst), 1);
    assert_eq!(
        proxy.accepted.load(Ordering::SeqCst),
        0,
        "HTTP_PROXY must not intercept AMESH_BIND"
    );
}

#[test]
fn post_ack_does_not_follow_a_redirect() {
    let sandbox = Sandbox::new();
    let hub = LostResponse::start(ResponseLoss::Redirect);
    let output = sandbox.run_text(
        &["peer", "ack", "ask-1", "--message", "answer"],
        "",
        &[("AMESH_BIND", &hub.bind)],
    );
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(hub.writes.load(Ordering::SeqCst), 1);
    assert_eq!(
        hub.redirects.load(Ordering::SeqCst),
        0,
        "POST /ack must not be replayed onto Location"
    );
}

#[test]
fn mcp_stdio_does_not_replay_a_lost_post() {
    let sandbox = Sandbox::new();
    let hub = LostResponse::start(ResponseLoss::Empty);
    let output = sandbox.run_text(
        &["mcp", "--peer-id", "caller"],
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"amesh_whoami","arguments":{}}}).to_string(),
        &[("AMESH_BIND", &hub.bind)],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["error"]["code"], -32000);
    let message = reply["error"]["message"].as_str().unwrap();
    assert!(message.contains("outcome unknown"), "{message}");
    assert_eq!(hub.writes.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consecutive_mcp_calls_reuse_the_connection() {
    use axum::extract::{ConnectInfo, Json};
    use axum::routing::{get, post};
    use std::net::SocketAddr;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bind = listener.local_addr().unwrap().to_string();
    let (connections, seen) = std::sync::mpsc::channel();
    let app = axum::Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"name":"amesh", "ok":true})) }),
        )
        .route(
            "/mcp",
            post(
                move |ConnectInfo(addr): ConnectInfo<SocketAddr>, Json(rpc): Json<Value>| {
                    let connections = connections.clone();
                    async move {
                        connections.send(addr).unwrap();
                        Json(json!({"jsonrpc": "2.0", "id": rpc["id"], "result": {}}))
                    }
                },
            ),
        );
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let sandbox = Sandbox::new();
    let input = [1, 2]
        .map(|id| json!({"jsonrpc":"2.0","id":id,"method":"tools/list"}).to_string())
        .join("\n");
    let output = sandbox.run_text(
        &["mcp", "--peer-id", "caller"],
        &input,
        &[("AMESH_BIND", &bind)],
    );
    server.abort();
    assert!(output.status.success(), "{output:?}");
    let replies: Vec<Value> = serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter()
        .collect::<std::result::Result<_, _>>()
        .unwrap();
    assert_eq!(replies.len(), 2);
    for (reply, id) in replies.iter().zip([1, 2]) {
        assert_eq!(reply, &json!({"jsonrpc":"2.0", "id":id, "result":{}}));
    }
    let ports: Vec<_> = seen.try_iter().collect();
    assert_eq!(ports.len(), 2);
    assert_eq!(
        ports[0], ports[1],
        "both MCP calls should use one TCP connection"
    );
}
