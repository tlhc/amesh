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
    requests: Arc<AtomicUsize>,
    writes: Arc<AtomicUsize>,
    redirects: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LostResponse {
    fn start(loss: ResponseLoss) -> Self {
        Self::start_within(loss, STUCK)
    }

    /* `limit` is how long a connection may stay silent */
    fn start_within(loss: ResponseLoss, limit: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let bind = listener.local_addr().unwrap().to_string();
        listener.set_nonblocking(true).unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let writes = Arc::new(AtomicUsize::new(0));
        let redirects = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn({
            let advertised = bind.clone();
            let accepted = accepted.clone();
            let requests = requests.clone();
            let writes = writes.clone();
            let redirects = redirects.clone();
            let stop = stop.clone();
            move || {
                loop {
                    /* looked at first: what came in before the stop is still read and counted */
                    let stopped = stop.load(Ordering::SeqCst);
                    let (stream, _) = match listener.accept() {
                        Ok(pair) => pair,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            if stopped {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        Err(e) => panic!("{e}"),
                    };
                    accepted.fetch_add(1, Ordering::SeqCst);
                    /* a connection that closes without a byte is the Windows probe, not a request */
                    let stream = match request_stream_from(stream, limit) {
                        Ok(Some(stream)) => stream,
                        Ok(None) => continue,
                        Err(e) => panic!("{e}"),
                    };
                    requests.fetch_add(1, Ordering::SeqCst);
                    stream.set_read_timeout(Some(limit)).unwrap();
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
                    /* a client that gave up in the meantime is no failure of the fixture */
                    if first.starts_with("GET /health ") {
                        let body = r#"{"ok":true,"name":"amesh"}"#;
                        let _ = write!(
                            reader.get_mut(),
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        continue;
                    }
                    if first.contains(" /replay ") {
                        redirects.fetch_add(1, Ordering::SeqCst);
                        let _ = write!(
                            reader.get_mut(),
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                        );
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
                            let _ = write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                        }
                        ResponseLoss::Truncated | ResponseLoss::TruncatedThenReply => {
                            let _ = write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{{}}");
                        }
                        ResponseLoss::Redirect => {
                            let _ = write!(
                                reader.get_mut(),
                                "HTTP/1.1 302 Found\r\nLocation: http://{advertised}/replay\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                        }
                        ResponseLoss::Empty => {}
                    }
                }
            }
        });
        Self {
            bind,
            accepted,
            requests,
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

fn unknown_ack(stderr: &str, bind: &str) {
    assert!(stderr.contains("amesh hub response incomplete"), "{stderr}");
    assert!(stderr.contains("outcome unknown"), "{stderr}");
    assert!(stderr.contains("check state before retrying"), "{stderr}");
    assert!(stderr.contains("POST /ack"), "{stderr}");
    assert!(stderr.contains(bind), "{stderr}");
}

fn lost_ack(loss: ResponseLoss) {
    let sandbox = Sandbox::new();
    let deadline = Instant::now() + STUCK;
    let writes = loop {
        let hub = LostResponse::start(loss);
        let output = sandbox.run_text(
            &["peer", "ack", "ask-1", "--message", "answer"],
            "",
            &[("AMESH_BIND", &hub.bind), ("AMESH_REQUEST_SECS", "")],
        );
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{output:?}");
        unknown_ack(&error, &hub.bind);
        let writes = hub.writes.clone();
        drop(hub);
        let writes = writes.load(Ordering::SeqCst);
        if writes > 0 {
            break writes;
        }
        /* one that was stopped until its time was over has sent nothing: it is asked again */
        assert!(Instant::now() < deadline, "{error}");
    };
    assert_eq!(writes, 1, "write is never automatically retried");
}

#[test]
fn a_silent_connection_fails_the_fixture_instead_of_hanging_it() {
    let hub = LostResponse::start_within(ResponseLoss::Truncated, QUIET);
    let _silent = TcpStream::connect(&hub.bind).unwrap();
    let deadline = Instant::now() + STUCK;
    while hub.accepted.load(Ordering::SeqCst) == 0 {
        assert!(
            Instant::now() < deadline,
            "the fixture accepts the silent connection"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(hub))).is_err();
    assert!(
        panicked,
        "a connection that sends nothing is a failure, not a wait"
    );
}

#[test]
fn lost_response_reads_a_request_after_accepting_the_connection() {
    let hub = LostResponse::start(ResponseLoss::Truncated);
    let mut client = TcpStream::connect(&hub.bind).unwrap();
    client.set_read_timeout(Some(STUCK)).unwrap();
    let deadline = Instant::now() + STUCK;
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
                requests: Arc::new(AtomicUsize::new(0)),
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
    let output = sandbox.run_text(&["peer", "ack", "ask-1", "--message", "answer"], "", &[]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(error.contains("amesh daemon unreachable"), "{error}");
    assert!(error.contains("amesh serve --background"), "{error}");
    assert!(!error.contains("outcome unknown"), "{error}");
}

/* as when the hub's machine is off: the queue here has one place and nobody empties it, so the next
connection never opens. The request was not sent, whichever of the two limits ends the wait */
#[cfg(unix)]
#[test]
fn a_connection_that_never_opens_is_not_an_unknown_outcome() {
    use std::os::fd::AsRawFd;
    let sandbox = Sandbox::new();
    let hub = TcpListener::bind("127.0.0.1:0").unwrap();
    assert_eq!(unsafe { libc::listen(hub.as_raw_fd(), 1) }, 0);
    let bind = hub.local_addr().unwrap();
    let mut queue = Vec::new();
    while let Ok(waiting) = TcpStream::connect_timeout(&bind, QUIET) {
        queue.push(waiting);
    }
    for limit in ["", "1"] {
        let output = sandbox.run_text(
            &["peer", "ack", "ask-1", "--message", "answer"],
            "",
            &[
                ("AMESH_BIND", &bind.to_string()),
                ("AMESH_REQUEST_SECS", limit),
            ],
        );
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{output:?}");
        assert!(error.contains("amesh daemon unreachable"), "{error}");
        assert!(!error.contains("outcome unknown"), "{error}");
    }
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
        hub.requests.load(Ordering::SeqCst),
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

fn lost_session_registration_response() -> Value {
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
    body
}

#[test]
fn session_registration_refusal_reports_only_the_status_to_the_host() {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let rows = ["claude-code", "codex"].map(|backend| {
        let output = sandbox.run(
            &[
                "hook",
                "session",
                "--backend",
                backend,
                "--peer-id",
                "bad!id",
            ],
            Some(json!({"session_id": backend, "cwd": sandbox.root})),
        );
        (backend, output)
    });
    for (backend, output) in &rows {
        assert!(output.status.success(), "{rows:?}");
        let body: Value = serde_json::from_slice(&output.stdout).unwrap();
        let hook = &body["hookSpecificOutput"];
        assert_eq!(hook["hookEventName"], "SessionStart", "{backend}");
        let context = hook["additionalContext"].as_str().unwrap();
        assert!(!context.contains("1-128"), "{backend}: {context}");
        assert_eq!(context, "amesh: session registration failed (HTTP 400), so this session may not be on the mesh.", "{backend}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("POST /peers: HTTP 400"),
            "{backend}: {output:?}"
        );
    }
}

#[test]
fn session_registration_lost_response_explains_unknown_outcome() {
    lost_session_registration_response();
}

#[test]
fn bind_session_rejects_lost_registration_response() {
    let body = lost_session_registration_response();
    let error = std::panic::catch_unwind(|| {
        assert_bound_session(&body, "claude-code", "test-peer", "test-session");
    })
    .expect_err("the binding oracle must reject a lost registration response");
    let message = error.downcast_ref::<String>().unwrap();
    assert!(
        message.contains("test-session") && message.contains("test-peer"),
        "{message}"
    );
}

#[test]
fn wait_recovers_after_truncated_response() {
    let sandbox = Sandbox::new();
    let hub = LostResponse::start(ResponseLoss::TruncatedThenReply);
    /* within the cap of one slice, so that no later slice can stand in for the retry */
    let output = sandbox.run_text(
        &["peer", "wait", "ask-1", "--timeout-seconds", "45"],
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
    for (tool, arguments) in [
        ("amesh_whoami", json!({})),
        ("amesh_wait", wait_args("ask-1")),
    ] {
        let sandbox = Sandbox::new();
        let hub = LostResponse::start(ResponseLoss::Empty);
        let output = sandbox.run_text(
            &["mcp", "--peer-id", "caller"],
            &tool_call(1, tool, arguments, None).to_string(),
            &[("AMESH_BIND", &hub.bind)],
        );
        assert!(
            output.status.success(),
            "{tool}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["id"], 1, "{tool}");
        assert_eq!(reply["error"]["code"], -32000, "{tool}");
        let message = reply["error"]["message"].as_str().unwrap();
        assert!(message.contains("outcome unknown"), "{tool}: {message}");
        assert_eq!(hub.writes.load(Ordering::SeqCst), 1, "{tool}");
    }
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

fn tool_call(id: u64, name: &str, arguments: Value, thread: Option<&str>) -> Value {
    let mut params = json!({"name": name, "arguments": arguments});
    if let Some(thread) = thread {
        params["_meta"] = json!({"threadId": thread});
    }
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params})
}

fn wait_args(ask: &str) -> Value {
    json!({"correlation_id": ask, "timeout_seconds": 30})
}

fn cancelled(id: u64) -> Value {
    json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": {"requestId": id, "reason": "the host interrupted the turn"}})
}

const LARGE: usize = 256 * 1024;

fn whole(reply: &Value, fill: u8) -> bool {
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    text.len() == LARGE && text.bytes().all(|byte| byte == fill)
}

/* a hub whose amesh_wait is held until released or until hold runs out, so a long poll stays
in flight while the rest of the MCP's stdio is driven. Tool calls are logged in arrival order.
amesh_notify_peer answers after 300 ms, so a later call that overtook it would show, and
amesh_list_peers releases the held wait as it answers, so two large replies are written at
the same moment */
struct HeldWaitHub {
    bind: String,
    calls: std::sync::mpsc::Receiver<Value>,
    release: Arc<tokio::sync::Notify>,
    answered: Arc<AtomicBool>,
    registrations: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}

impl HeldWaitHub {
    async fn start(hold: Duration, peers: Value, registered: Option<&str>) -> Self {
        use axum::extract::Json;
        use axum::http::StatusCode;
        use axum::routing::{get, post};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bind = listener.local_addr().unwrap().to_string();
        let (log, calls) = std::sync::mpsc::channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let answered = Arc::new(AtomicBool::new(false));
        let registrations = Arc::new(AtomicUsize::new(0));
        let seen = registrations.clone();
        let registered = registered.map(|id| json!({"peer_id": id}));
        let (gate, done) = (release.clone(), answered.clone());
        let app = axum::Router::new()
            .route(
                "/health",
                get(|| async { Json(json!({"name": "amesh", "ok": true})) }),
            )
            .route(
                "/peers",
                get(move || {
                    let peers = peers.clone();
                    async move { Json(peers) }
                })
                .post(move |_: WholeRequest| {
                    let registered = registered.clone();
                    let seen = seen.clone();
                    async move {
                        seen.fetch_add(1, Ordering::SeqCst);
                        registered.map(Json).ok_or(StatusCode::SERVICE_UNAVAILABLE)
                    }
                }),
            )
            .route(
                "/mcp",
                post(move |Json(rpc): Json<Value>| {
                    let (log, gate, done) = (log.clone(), gate.clone(), done.clone());
                    async move {
                        let name = rpc["params"]["name"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string();
                        if rpc["method"] == "tools/call" {
                            let _ = log.send(rpc.clone());
                        }
                        let text = match name.as_str() {
                            "amesh_wait" => {
                                let _ = tokio::time::timeout(hold, gate.notified()).await;
                                done.store(true, Ordering::SeqCst);
                                "w".repeat(LARGE)
                            }
                            "amesh_notify_peer" => {
                                tokio::time::sleep(Duration::from_millis(300)).await;
                                name
                            }
                            "amesh_list_peers" => {
                                gate.notify_one();
                                "p".repeat(LARGE)
                            }
                            _ => name,
                        };
                        Json(json!({"jsonrpc": "2.0", "id": rpc["id"],
                            "result": {"content": [{"type": "text", "text": text}]}}))
                    }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            bind,
            calls,
            release,
            answered,
            registrations,
            server,
        }
    }

    /* the next tool call to reach the hub, which must be this tool */
    fn next(&self, tool: &str) -> Value {
        let call = self
            .calls
            .recv_timeout(STUCK)
            .unwrap_or_else(|_| panic!("{tool} never reached the hub"));
        assert_eq!(call["params"]["name"], tool, "{call}");
        call
    }
}

impl Drop for HeldWaitHub {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/* an MCP on its own stdio, written to the way a host writes: whole lines, without waiting
for the replies */
struct Pipe {
    child: KillChild,
    stdin: Option<std::process::ChildStdin>,
    lines: std::sync::mpsc::Receiver<String>,
    log: PathBuf,
}

impl Pipe {
    fn start(sandbox: &Sandbox, hub: &HeldWaitHub, args: &[&str], env: &[(&str, &str)]) -> Self {
        let log = sandbox.root.join("mcp.log");
        let mut child = sandbox
            .command()
            .arg("mcp")
            .args(args)
            .env("AMESH_BIND", &hub.bind)
            .envs(env.iter().copied())
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            stdin: child.stdin.take(),
            child: KillChild(Some(child)),
            lines,
            log,
        }
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin.as_mut().unwrap(), "{message}").unwrap();
    }

    /* the next line, which must be one whole JSON-RPC response */
    fn reply(&self, what: &str) -> Value {
        let line = self.lines.recv_timeout(STUCK).unwrap_or_else(|_| {
            panic!(
                "no reply for {what}; mcp.log: {}",
                read_diagnostic_file(&self.log, 4096)
            )
        });
        let reply: Value = serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("torn line ({error}): {line:.200}"));
        assert_eq!(reply["jsonrpc"], "2.0", "{line:.200}");
        reply
    }

    /* EOF is how a host stops it; whatever it still writes comes back */
    fn close(mut self) -> Vec<String> {
        drop(self.stdin.take());
        if let Some(child) = self.child.0.as_mut() {
            let deadline = Instant::now() + STUCK;
            while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        self.child.stop();
        let quiet = Duration::from_millis(500);
        std::iter::from_fn(|| self.lines.recv_timeout(quiet).ok()).collect()
    }
}

async fn calls_overtake_a_held_wait(codex: bool) {
    let sandbox = Sandbox::new();
    let me = if codex { sandbox.id("codex") } else { "caller" };
    let thread = codex.then_some("thread-1");
    let hub = HeldWaitHub::start(Duration::from_secs(3600), json!([]), Some(me)).await;
    let mut mcp = if codex {
        Pipe::start(&sandbox, &hub, &[], &[("AMESH_BACKEND", "codex")])
    } else {
        Pipe::start(&sandbox, &hub, &["--peer-id", "caller"], &[])
    };
    mcp.send(tool_call(1, "amesh_wait", wait_args("ask-1"), thread));
    let mut calls = vec![hub.next("amesh_wait")];
    mcp.send(tool_call(
        2,
        "amesh_notify_peer",
        json!({"to_peer": "boss", "message": "progress"}),
        thread,
    ));
    mcp.send(tool_call(3, "amesh_whoami", json!({}), thread));
    for (id, tool) in [(2, "amesh_notify_peer"), (3, "amesh_whoami")] {
        let reply = mcp.reply("a call behind the held wait");
        assert_eq!(
            reply["id"], id,
            "calls answer in order, ahead of the held wait: {reply}"
        );
        assert_eq!(reply["result"]["content"][0]["text"], tool);
        calls.push(hub.next(tool));
    }
    mcp.send(tool_call(4, "amesh_list_peers", json!({}), thread));
    let mut released: Vec<Value> = (0..2)
        .map(|_| mcp.reply("the released wait and the call that released it"))
        .collect();
    released.sort_by_key(|reply| reply["id"].as_u64());
    assert_eq!(released[0]["id"], 1);
    assert!(whole(&released[0], b'w'), "the wait's reply arrives whole");
    assert_eq!(released[1]["id"], 4);
    assert!(whole(&released[1], b'p'), "the call's reply arrives whole");
    calls.push(hub.next("amesh_list_peers"));
    for call in &calls {
        assert_eq!(call["params"]["arguments"]["from_peer"], me, "{call}");
    }
    assert_eq!(mcp.close(), Vec::<String>::new(), "one reply per request");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_calls_overtake_a_wait_held_at_the_hub() {
    calls_overtake_a_held_wait(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_thread_calls_overtake_a_wait_held_at_the_hub() {
    calls_overtake_a_held_wait(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_wait_is_refused_while_one_is_held() {
    let sandbox = Sandbox::new();
    let hub = HeldWaitHub::start(Duration::from_secs(3600), json!([]), None).await;
    let mut mcp = Pipe::start(&sandbox, &hub, &["--peer-id", "caller"], &[]);
    mcp.send(tool_call(1, "amesh_wait", wait_args("ask-1"), None));
    hub.next("amesh_wait");
    mcp.send(tool_call(2, "amesh_wait", wait_args("ask-2"), None));
    let refused = mcp.reply("a second wait while one is held");
    assert_eq!(refused["id"], 2, "{refused}");
    assert_eq!(refused["error"]["code"], -32000, "{refused}");
    let message = refused["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("amesh_watch"), "{refused}");
    mcp.send(tool_call(3, "amesh_whoami", json!({}), None));
    assert_eq!(mcp.reply("a call after the refusal")["id"], 3);
    hub.next("amesh_whoami");
    hub.release.notify_one();
    let first = mcp.reply("the released wait");
    assert_eq!(first["id"], 1);
    assert!(whole(&first, b'w'), "{:.200}", first.to_string());
    /* once its reply is out the slot is free again */
    mcp.send(tool_call(4, "amesh_wait", wait_args("ask-3"), None));
    let next = hub.next("amesh_wait");
    assert_eq!(next["params"]["arguments"]["correlation_id"], "ask-3");
    hub.release.notify_one();
    assert_eq!(mcp.reply("the next wait")["id"], 4);
    assert!(
        hub.calls.try_recv().is_err(),
        "the refused wait never reached the hub"
    );
    assert_eq!(mcp.close(), Vec::<String>::new(), "one reply per request");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_wait_never_answers() {
    let sandbox = Sandbox::new();
    let hub = HeldWaitHub::start(Duration::from_secs(3600), json!([]), None).await;
    let mut mcp = Pipe::start(&sandbox, &hub, &["--peer-id", "caller"], &[]);
    mcp.send(tool_call(1, "amesh_wait", wait_args("ask-1"), None));
    hub.next("amesh_wait");
    mcp.send(cancelled(1));
    mcp.send(tool_call(2, "amesh_list_peers", json!({}), None));
    assert_eq!(
        mcp.reply("the call that released the cancelled wait")["id"],
        2
    );
    let deadline = Instant::now() + STUCK;
    while !hub.answered.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "the hub never answered the wait");
        std::thread::sleep(Duration::from_millis(10));
    }
    mcp.send(tool_call(3, "amesh_whoami", json!({}), None));
    assert_eq!(
        mcp.reply("a call after the cancelled wait was answered")["id"],
        3,
        "no late reply for the cancelled wait"
    );
    assert_eq!(
        mcp.close(),
        Vec::<String>::new(),
        "no late reply for the cancelled wait"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eof_after_a_cancelled_wait_exits_without_its_reply() {
    let sandbox = Sandbox::new();
    let input = format!(
        "{}\n{}\n",
        tool_call(1, "amesh_wait", wait_args("ask-1"), None),
        cancelled(1)
    );
    let deadline = Instant::now() + STUCK;
    loop {
        /* answers before the 40 s are over that the client gives this wait, so that a client
        which stays for the answer gets it. One held up for that long by the machine looks the
        same, and is asked again */
        let hub = HeldWaitHub::start(Duration::from_secs(30), json!([]), None).await;
        let output = sandbox.run_text(
            &["mcp", "--peer-id", "caller"],
            &input,
            &[("AMESH_BIND", &hub.bind)],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "",
            "no reply for the cancelled wait"
        );
        if !hub.answered.load(Ordering::SeqCst) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "EOF does not wait for a cancelled wait"
        );
    }
}

/* the old pipeline: one wait, then EOF, still prints its reply before exit, under the name
the serial path would have sent */
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_piped_one_shot_wait_still_answers_before_exit() {
    let sandbox = Sandbox::new();
    let codex = sandbox.id("codex");
    let peers = json!([{"peer_id": "registered", "name": "registered", "backend": "mcp",
        "path": sandbox.root}]);
    for (args, env, thread, me) in [
        (&["--peer-id", "caller"][..], &[][..], None, "caller"),
        (&[][..], &[][..], None, "registered"),
        (
            &[][..],
            &[("AMESH_BACKEND", "codex")][..],
            Some("thread-1"),
            codex,
        ),
    ] {
        let hub = HeldWaitHub::start(Duration::from_millis(300), peers.clone(), Some(codex)).await;
        let output = sandbox.run_text(
            &[&["mcp"][..], args].concat(),
            &format!(
                "{}\n",
                tool_call(1, "amesh_wait", wait_args("ask-1"), thread)
            ),
            &[env, &[("AMESH_BIND", hub.bind.as_str())][..]].concat(),
        );
        let evidence = || {
            format!(
                "stderr={:?}, registrations={}, hub_answered={}",
                String::from_utf8_lossy(&output.stderr),
                hub.registrations.load(Ordering::SeqCst),
                hub.answered.load(Ordering::SeqCst),
            )
        };
        assert!(output.status.success(), "{me}: {}", evidence());
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "{me}: one whole reply: {error}; stdout prefix={:?}; {}",
                String::from_utf8_lossy(&output.stdout)
                    .chars()
                    .take(200)
                    .collect::<String>(),
                evidence(),
            )
        });
        assert_eq!(reply["id"], 1, "{me}: {}", evidence());
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(
            whole(&reply, b'w'),
            "{me}: error={}, isError={}, text_len={}, text_prefix={:?}; {}",
            reply["error"],
            reply["result"]["isError"],
            text.len(),
            text.chars().take(200).collect::<String>(),
            evidence()
        );
        assert_eq!(
            hub.next("amesh_wait")["params"]["arguments"]["from_peer"],
            me
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unbound_codex_wait_is_refused_before_it_reaches_the_hub() {
    let sandbox = Sandbox::new();
    let hub = HeldWaitHub::start(Duration::from_millis(300), json!([]), None).await;
    let output = sandbox.run_text(
        &["mcp"],
        &format!("{}\n", tool_call(1, "amesh_wait", wait_args("ask-1"), None)),
        &[("AMESH_BACKEND", "codex"), ("AMESH_BIND", &hub.bind)],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["id"], 1, "{reply}");
    assert_eq!(reply["error"]["code"], -32000, "{reply}");
    let message = reply["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("not bound"), "{reply}");
    assert!(
        hub.calls.try_recv().is_err(),
        "an unbound wait never reaches the hub"
    );
}
