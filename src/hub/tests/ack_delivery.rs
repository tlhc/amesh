use super::*;

#[tokio::test]
async fn the_hook_does_not_take_what_an_attached_acknowledger_is_still_owed() {
    let path = temp_state("pending");
    let state = App {
        inner: Arc::new(Shared::new(Hub::open(&path).unwrap())),
        token: None,
        state_path: path.clone(),
    };
    let _rx = {
        let mut hub = state.inner.lock().await;
        let rx = recv_peer(&mut hub, "w");
        persist_then_deliver(
            &mut hub,
            "w",
            json!({"type": "notify", "message": "in flight"}),
            now_unix(),
        )
        .unwrap();
        rx
    };
    let (status, body) = json_req(
        router(state.clone()),
        "GET",
        "/asks/pending?peer_id=w",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["inbox"].as_array().map(Vec::len),
        Some(0),
        "a copy already on the socket must not also come back through the hook"
    );
    assert_eq!(
        state.inner.lock().await.inbox.records("w").len(),
        1,
        "the record stays until the peer's recv"
    );
    {
        let mut hub = state.inner.lock().await;
        hub.sockets.remove("w");
        hub.recv_live.remove("w");
    }
    let (status, body) = json_req(
        router(state.clone()),
        "GET",
        "/asks/pending?peer_id=w",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["inbox"].as_array().map(Vec::len),
        Some(1),
        "with nobody attached the hook is the delivery"
    );
    let (status, _) = json_req(
        router(state.clone()),
        "POST",
        "/asks/pending/settle",
        json!({"peer_id": "w", "lease": body["lease"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(state.inner.lock().await.inbox.count("w") == 0);
    let _ = fs::remove_file(&path);
}

async fn notify_worker(app: &Router, message: &str) {
    let (status, body) = json_req(
        app.clone(),
        "POST",
        "/notify",
        json!({"from_peer": "boss", "to_peer": "w", "message": message}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn read_pending(app: &Router) -> Value {
    let (status, body) = json_req(app.clone(), "GET", "/asks/pending?peer_id=w", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

fn messages(read: &Value) -> Vec<&str> {
    read["inbox"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["message"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_pending_read_leases_what_it_hands_out_until_the_reader_settles() {
    let (app, hub, path) = test_app_with_hub();
    register(app.clone(), "w", "codex", "default").await;
    notify_worker(&app, "first").await;
    notify_worker(&app, "second").await;
    let read = read_pending(&app).await;
    assert_eq!(messages(&read), ["first", "second"]);
    assert!(
        read["inbox"]
            .as_array()
            .unwrap()
            .iter()
            .all(|event| event["id"].as_str().is_some_and(|id| !id.is_empty())),
        "every record handed out carries its id: {read}"
    );
    let lease = read["lease"]
        .as_str()
        .expect("a read that hands records out names its lease");
    let again = read_pending(&app).await;
    assert!(
        messages(&again).is_empty(),
        "a second read inside the lease shows none of it: {again}"
    );
    assert!(again["lease"].is_null(), "{again}");
    notify_worker(&app, "third").await;
    let later = read_pending(&app).await;
    assert_eq!(
        messages(&later),
        ["third"],
        "a live lease holds back only its own records"
    );
    let (status, settled) = json_req(
        app.clone(),
        "POST",
        "/asks/pending/settle",
        json!({"peer_id": "w", "lease": lease}),
    )
    .await;
    assert_eq!((status, settled), (StatusCode::OK, json!({"ok": true})));
    assert_eq!(hub.lock().await.inbox.count("w"), 1, "only third is left");
    let (status, _) = json_req(
        app,
        "POST",
        "/asks/pending/settle",
        json!({"peer_id": "w", "lease": lease}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "settling twice is a no-op");
    let reopened = Hub::open(&path).unwrap();
    assert_eq!(
        reopened.inbox.records("w").len(),
        1,
        "the settled records are gone from the state file too"
    );
}

#[tokio::test]
async fn a_pending_read_drops_an_ask_closed_since_it_was_queued() {
    let (app, hub, _path) = test_app_with_hub();
    register(app.clone(), "w", "codex", "default").await;
    let (status, ask) = json_req(
        app.clone(),
        "POST",
        "/ask",
        json!({"from_peer": "boss", "to_peer": "w", "text": "still needed?"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ask}");
    let (status, closed) = json_req(
        app.clone(),
        "POST",
        "/ack",
        json!({"correlation_id": ask["correlation_id"], "message": "answered elsewhere"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    assert_eq!(
        hub.lock().await.inbox.count("w"),
        0,
        "the ack takes the ask's copy out of the queue at once"
    );
    let read = read_pending(&app).await;
    assert!(
        read["inbox"].as_array().unwrap().is_empty(),
        "a closed ask is not handed out: {read}"
    );
    assert_eq!(
        hub.lock().await.inbox.count("w"),
        0,
        "a closed ask leaves the queue instead of counting against it"
    );
}

#[tokio::test]
async fn a_hub_restart_hands_an_unsettled_lease_out_again() {
    let path = temp_state("lease-restart");
    let open = || {
        router(App {
            inner: Arc::new(Shared::new(Hub::open(&path).unwrap())),
            token: None,
            state_path: path.to_path_buf(),
        })
    };
    let first = {
        let app = open();
        register(app.clone(), "w", "codex", "default").await;
        notify_worker(&app, "kept").await;
        let read = read_pending(&app).await;
        assert!(read["lease"].is_string(), "{read}");
        read["inbox"].clone()
    };
    let read = read_pending(&open()).await;
    assert_eq!(messages(&read), ["kept"], "{read}");
    assert_eq!(
        read["inbox"], first,
        "a restart forgets the lease and hands out the same records, ids included"
    );
}

async fn settle_w(app: &Router, lease: &Value) -> StatusCode {
    let body = json!({"peer_id": "w", "lease": lease});
    json_req(app.clone(), "POST", "/asks/pending/settle", body)
        .await
        .0
}

#[tokio::test]
async fn a_failed_write_elsewhere_keeps_a_pending_read_lease() {
    let (app, hub, _path) = test_app_with_hub();
    register(app.clone(), "w", "codex", "default").await;
    notify_worker(&app, "held").await;
    let lease = read_pending(&app).await["lease"].clone();
    hub.lock().await.db.execute_batch("CREATE TEMP TRIGGER fail_write BEFORE INSERT ON inbox BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;").unwrap();
    let refused = json!({"from_peer": "boss", "to_peer": "w", "message": "refused"});
    let (status, _) = json_req(app.clone(), "POST", "/notify", refused).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    hub.lock()
        .await
        .db
        .execute_batch("DROP TRIGGER fail_write")
        .unwrap();
    let read = read_pending(&app).await;
    assert!(
        messages(&read).is_empty(),
        "the lease still holds what it handed out: {read}"
    );
    assert_eq!(settle_w(&app, &lease).await, StatusCode::OK);
    assert_eq!(
        hub.lock().await.inbox.count("w"),
        0,
        "and its settle takes it"
    );
}

#[tokio::test]
async fn a_failed_settle_keeps_its_lease_for_the_retry() {
    let (app, hub, _path) = test_app_with_hub();
    register(app.clone(), "w", "codex", "default").await;
    notify_worker(&app, "held").await;
    let lease = read_pending(&app).await["lease"].clone();
    hub.lock().await.db.execute_batch("CREATE TEMP TRIGGER fail_write BEFORE DELETE ON inbox BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;").unwrap();
    assert_eq!(
        settle_w(&app, &lease).await,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    hub.lock()
        .await
        .db
        .execute_batch("DROP TRIGGER fail_write")
        .unwrap();
    let read = read_pending(&app).await;
    assert!(
        messages(&read).is_empty(),
        "the records are back and still held for the reader: {read}"
    );
    assert_eq!(settle_w(&app, &lease).await, StatusCode::OK);
    assert_eq!(
        hub.lock().await.inbox.count("w"),
        0,
        "the retry settles them"
    );
}

#[tokio::test]
async fn a_failed_pending_read_holds_nothing_back() {
    let (app, hub, _path) = test_app_with_hub();
    register(app.clone(), "w", "codex", "default").await;
    {
        let mut hub = hub.lock().await;
        let kept = json!({"type": "notify", "id": "kept", "message": "kept"});
        let closed = json!({"type": "ask", "id": "stale", "correlation_id": "closed"});
        queue_inbox(&mut hub, "w", [kept, closed], now_unix());
        persist_ok(&mut hub).unwrap();
        hub.db.execute_batch("CREATE TEMP TRIGGER fail_write BEFORE DELETE ON inbox BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;").unwrap();
    }
    let (status, _) = json_req(app.clone(), "GET", "/asks/pending?peer_id=w", json!({})).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    hub.lock()
        .await
        .db
        .execute_batch("DROP TRIGGER fail_write")
        .unwrap();
    let read = read_pending(&app).await;
    assert_eq!(
        messages(&read),
        ["kept"],
        "a read that failed handed nothing out, so it holds nothing back: {read}"
    );
}

#[tokio::test]
async fn a_closing_acknowledging_connection_hands_nothing_back() {
    let path = temp_state("recvclose");
    let state = App {
        inner: Arc::new(Shared::new(Hub::open(&path).unwrap())),
        token: None,
        state_path: path.clone(),
    };
    let (mut rx, generation) = {
        let mut hub = state.inner.lock().await;
        let rx = recv_peer(&mut hub, "w");
        let generation = hub.conn_gen;
        persist_then_deliver(
            &mut hub,
            "w",
            json!({"type": "notify", "message": "m"}),
            now_unix(),
        )
        .unwrap();
        (rx, generation)
    };
    let copy = rx.try_recv().unwrap();
    assert_eq!(state.inner.lock().await.inbox.records("w").len(), 1);
    /* the write of that copy fails and the link dies: the record is already in the
    inbox, so handing the copy back must not make a second one */
    close_connection(&state, "w", generation, true, rx, vec![copy]).await;
    let hub = state.inner.lock().await;
    assert_eq!(
        hub.inbox.records("w").len(),
        1,
        "a closing acknowledging connection must not duplicate its records"
    );
    assert!(!hub.sockets.contains_key("w"));
    assert!(!hub.recv_live.contains("w"));
    assert!(
        hub.recv_known.contains("w"),
        "the promise outlives the connection"
    );
    let _ = fs::remove_file(&path);
}

#[test]
fn an_absent_acknowledging_peer_is_owed_records_it_can_name() {
    let path = temp_state("absent");
    let mut hub = Hub::open(&path).unwrap();
    let _rx = recv_peer(&mut hub, "w");
    hub.sockets.remove("w");
    hub.recv_live.remove("w");
    persist_then_deliver(
        &mut hub,
        "w",
        json!({"type": "ask", "correlation_id": "ask-1", "text": "q"}),
        now_unix(),
    )
    .unwrap();
    let owed = &hub.inbox.records("w");
    assert_eq!(owed.len(), 1);
    assert!(
        owed[0].event()["id"]
            .as_str()
            .unwrap_or("")
            .starts_with("evt-"),
        "what an absent acknowledger is owed still needs an id it can recv: {owed:?}"
    );
    let _ = fs::remove_file(&path);
}

#[tokio::test]
async fn a_first_time_acknowledger_gets_ids_on_its_backlog() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::connect_async;
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    let path = temp_state("legacy");
    let state = App {
        inner: Arc::new(Shared::new(Hub::open(&path).unwrap())),
        token: None,
        state_path: path.clone(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let http = router(state.clone());
    let serve_app = router(state.clone());
    tokio::spawn(async move {
        axum::serve(listener, serve_app).await.unwrap();
    });
    for id in ["p-worker", "p-boss"] {
        let _ = json_req(
            router(state.clone()),
            "POST",
            "/peers",
            json!({"name": id, "backend": "pi", "peer_id": id}),
        )
        .await;
    }
    /* queued while the peer was an old-style client with no socket: no id on disk */
    let (status, _) = json_req(
        http.clone(),
        "POST",
        "/ask",
        json!({"from_peer": "p-boss", "to_peer": "p-worker", "text": "old queued ask"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let legacy = Hub::open(&path).unwrap();
    assert!(
        legacy.inbox.records("p-worker")[0].event()["id"].is_null(),
        "precondition: the backlog has no id"
    );

    let (mut w, mut r) = {
        let (socket, _) = connect_async(format!("ws://{addr}/ws")).await.unwrap();
        let (mut w, mut r) = socket.split();
        w.send(WsMsg::Text(
            r#"{"type":"connect","peer_id":"p-worker","recv":true}"#.into(),
        ))
        .await
        .unwrap();
        assert!(r
            .next()
            .await
            .unwrap()
            .unwrap()
            .to_string()
            .contains("connected"));
        (w, r)
    };
    let frame = tokio::time::timeout(STUCK, r.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let replayed: Value = serde_json::from_str(&frame.to_string()).unwrap();
    let id = replayed["id"].as_str().unwrap_or("").to_string();
    assert!(
        id.starts_with("evt-"),
        "the backlog is replayed with an id the peer can name: {replayed}"
    );
    assert_eq!(
        Hub::open(&path).unwrap().inbox.records("p-worker")[0].event()["id"].as_str(),
        Some(id.as_str()),
        "the id is on the record on disk, not only on the copy"
    );
    w.send(WsMsg::Text(
        json!({"type": "recv", "id": id}).to_string().into(),
    ))
    .await
    .unwrap();
    until(
        &state,
        |hub| hub.inbox.count("p-worker") == 0,
        "recv of a backlog record never drained it",
    )
    .await;
    let _ = fs::remove_file(&path);
}

#[test]
fn an_acknowledging_peer_is_owed_every_event_until_it_says_recv() {
    let path = temp_state("recv");
    let mut hub = Hub::open(&path).unwrap();
    let mut rx = recv_peer(&mut hub, "w");
    persist_then_deliver(
        &mut hub,
        "w",
        json!({"type": "ack", "message": "reply"}),
        now_unix(),
    )
    .unwrap();
    let owed = hub.inbox.records("w").to_vec();
    assert_eq!(
        owed.len(),
        1,
        "the record is written before anything goes down the socket"
    );
    let id = owed[0].event()["id"].as_str().unwrap().to_string();
    assert!(
        id.starts_with("evt-"),
        "an event without an id gets one the peer can name"
    );
    let copy = rx.try_recv().unwrap();
    assert_eq!(
        copy.event()["id"],
        id,
        "what goes down the socket is a copy of the same record"
    );
    assert_eq!(
        Hub::open(&path).unwrap().inbox.records("w").len(),
        1,
        "the record is on disk before the send"
    );
    assert!(acknowledge_event(&mut hub, "w", &id));
    assert!(hub.inbox.count("w") == 0, "recv takes the record away");
    assert!(
        !acknowledge_event(&mut hub, "w", &id),
        "a repeated recv is a no-op"
    );
    assert!(
        !acknowledge_event(&mut hub, "w", "evt-nope"),
        "an unknown id is a no-op"
    );
    persist(&mut hub).unwrap();
    assert!(Hub::open(&path).unwrap().inbox.count("w") == 0);
    let _ = fs::remove_file(&path);
}

#[test]
fn what_an_acknowledging_peer_is_owed_is_never_evicted() {
    let path = temp_state("owed");
    let mut hub = Hub::open(&path).unwrap();
    let _rx = recv_peer(&mut hub, "w");
    /* the peer drops off: no socket, no live promise, only the persisted one */
    hub.sockets.remove("w");
    hub.recv_live.remove("w");
    let chatter = |n: usize| (0..n).map(|i| json!({"type": "notify", "id": format!("n{i}")}));
    queue_inbox(&mut hub, "w", chatter(INBOX_MAX + 10), now_unix());
    assert_eq!(
        hub.inbox.records("w").len(),
        INBOX_MAX + 10,
        "no cap while the peer is away"
    );
    persist(&mut hub).unwrap();
    let mut reopened = Hub::open(&path).unwrap();
    assert!(
        reopened.recv_known.contains("w"),
        "the promise survives a restart"
    );
    assert_eq!(reopened.inbox.records("w").len(), INBOX_MAX + 10);
    queue_inbox(&mut reopened, "w", chatter(10), now_unix());
    assert_eq!(
        reopened.inbox.records("w").len(),
        INBOX_MAX + 20,
        "no cap after a restart either"
    );
    let _ = fs::remove_file(&path);
}

#[tokio::test]
async fn a_reconnecting_acknowledging_client_gets_copies_not_duplicates() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::connect_async;
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    let path = temp_state("replay");
    let state = App {
        inner: Arc::new(Shared::new(Hub::open(&path).unwrap())),
        token: None,
        state_path: path.clone(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let http = router(state.clone());
    let serve_app = router(state.clone());
    tokio::spawn(async move {
        axum::serve(listener, serve_app).await.unwrap();
    });
    for id in ["p-worker", "p-boss"] {
        let _ = json_req(
            router(state.clone()),
            "POST",
            "/peers",
            json!({"name": id, "backend": "pi", "peer_id": id}),
        )
        .await;
    }
    let connect = || async {
        let (socket, _) = connect_async(format!("ws://{addr}/ws")).await.unwrap();
        let (mut w, mut r) = socket.split();
        w.send(WsMsg::Text(
            r#"{"type":"connect","peer_id":"p-worker","recv":true}"#.into(),
        ))
        .await
        .unwrap();
        assert!(r
            .next()
            .await
            .unwrap()
            .unwrap()
            .to_string()
            .contains("connected"));
        (w, r)
    };
    let owed = |state: &App| {
        let state = state.clone();
        async move {
            let hub = state.inner.lock().await;
            hub.inbox.count("p-worker")
        }
    };
    async fn read_ids<S>(r: &mut S, n: usize) -> Vec<String>
    where
        S: futures_util::Stream<
                Item = Result<
                    tokio_tungstenite::tungstenite::Message,
                    tokio_tungstenite::tungstenite::Error,
                >,
            > + Unpin,
    {
        let mut ids = Vec::new();
        for _ in 0..n {
            let frame = tokio::time::timeout(STUCK, futures_util::StreamExt::next(r))
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let v: Value = serde_json::from_str(&frame.to_string()).unwrap();
            ids.push(v["id"].as_str().unwrap().to_string());
        }
        ids
    }

    let (w1, mut r1) = connect().await;
    for text in ["one", "two"] {
        let (status, _) = json_req(
            http.clone(),
            "POST",
            "/notify",
            json!({"from_peer": "p-boss", "to_peer": "p-worker", "message": text}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    let first = read_ids(&mut r1, 2).await;
    assert_eq!(
        owed(&state).await,
        2,
        "taking the frames is not the same as acknowledging them"
    );
    drop(r1);
    drop(w1);
    until(
        &state,
        |hub| !hub.sockets.contains_key("p-worker"),
        "socket never closed",
    )
    .await;
    assert_eq!(
        owed(&state).await,
        2,
        "a dropped connection must not duplicate what was owed"
    );

    let (mut w2, mut r2) = connect().await;
    let replayed = read_ids(&mut r2, 2).await;
    assert_eq!(
        replayed, first,
        "the next connection gets copies of the same records, in order"
    );
    assert_eq!(owed(&state).await, 2, "replaying is not acknowledging");
    for id in &first {
        w2.send(WsMsg::Text(
            json!({"type": "recv", "id": id}).to_string().into(),
        ))
        .await
        .unwrap();
    }
    until(
        &state,
        |hub| hub.inbox.count("p-worker") == 0,
        "recv never drained the inbox",
    )
    .await;
    assert!(
        Hub::open(&path).unwrap().inbox.count("p-worker") == 0,
        "acknowledged records leave the disk too"
    );
    drop(r2);
    drop(w2);
    until(
        &state,
        |hub| !hub.sockets.contains_key("p-worker"),
        "socket never closed",
    )
    .await;
    let (_w3, mut r3) = connect().await;
    let quiet = Duration::from_millis(500);
    let nothing = tokio::time::timeout(quiet, r3.next()).await;
    assert!(
        nothing.is_err(),
        "nothing is owed, so nothing is replayed: {nothing:?}"
    );
    let _ = fs::remove_file(&path);
}

#[tokio::test]
async fn a_dropped_link_owes_its_events_to_the_inbox_not_to_itself() {
    let path = temp_state("drop");
    let state = App {
        inner: Arc::new(Shared::new(Hub::open(&path).unwrap())),
        token: None,
        state_path: path.clone(),
    };
    let (tx, rx) = mpsc::unbounded_channel();
    let generation = {
        let mut hub = state.inner.lock().await;
        hub.peers.insert(
            "worker".into(),
            Peer {
                peer_id: "worker".into(),
                name: "worker".into(),
                path: "/tmp".into(),
                backend: "pi".into(),
                circle: "default".into(),
                status: "online".into(),
                description: String::new(),
                session_id: String::new(),
                last_seen: now_unix(),
                model: String::new(),
            },
        );
        hub.conn_gen += 1;
        let generation = hub.conn_gen;
        hub.sockets
            .insert("worker".into(), (generation, tx.clone()));
        generation
    };
    /* one event the socket task had taken off the channel and failed to write, and one
    still sitting in the channel when the link died: both are owed to the peer */
    let taken = vec![json!({"type": "notify", "message": "owed-taken"})];
    tx.send(test_outbound(
        json!({"type": "notify", "message": "owed-buffered"}),
    ))
    .unwrap();
    drop(tx);
    close_connection(
        &state,
        "worker",
        generation,
        false,
        rx,
        taken.into_iter().map(test_outbound).collect(),
    )
    .await;
    let hub = state.inner.lock().await;
    let held: Vec<String> = hub
        .inbox
        .records("worker")
        .iter()
        .map(|event| {
            event.event()["message"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(
        held,
        vec!["owed-taken".to_string(), "owed-buffered".to_string()],
        "a closing connection must not post what it owes back into its own channel"
    );
    assert!(!hub.sockets.contains_key("worker"));
    assert_eq!(hub.peers["worker"].status, "offline");
    drop(hub);
    assert!(Hub::open(&path).unwrap().inbox.count("worker") > 0);
    let _ = fs::remove_file(&path);
}

#[tokio::test]
async fn second_connection_displaces_the_incumbent() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::connect_async;
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    let path = temp_state("displace");
    let state = App {
        inner: Arc::new(Shared::new(Hub::open(&path).unwrap())),
        token: None,
        state_path: path.to_path_buf(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let http = router(state.clone());
    let serve_app = router(state.clone());
    tokio::spawn(async move {
        axum::serve(listener, serve_app).await.unwrap();
    });
    let _ = json_req(
        http,
        "POST",
        "/peers",
        json!({"name": "worker", "backend": "pi", "peer_id": "p-worker"}),
    )
    .await;

    let (first, _) = connect_async(format!("ws://{addr}/ws")).await.unwrap();
    let (mut first_w, mut first_r) = first.split();
    first_w
        .send(WsMsg::Text(
            r#"{"type":"connect","peer_id":"p-worker"}"#.into(),
        ))
        .await
        .unwrap();
    assert!(first_r
        .next()
        .await
        .unwrap()
        .unwrap()
        .to_string()
        .contains("connected"));

    let (second, _) = connect_async(format!("ws://{addr}/ws")).await.unwrap();
    let (mut second_w, mut second_r) = second.split();
    second_w
        .send(WsMsg::Text(
            r#"{"type":"connect","peer_id":"p-worker"}"#.into(),
        ))
        .await
        .unwrap();
    assert!(second_r
        .next()
        .await
        .unwrap()
        .unwrap()
        .to_string()
        .contains("connected"));

    let notice = first_r.next().await.unwrap().unwrap().to_string();
    assert!(
        notice.contains(DISPLACED),
        "incumbent must learn it lost the peer, got: {notice}"
    );
}

async fn socket_hub() -> (App, TempState, String) {
    socket_hub_on(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap()).await
}

async fn socket_hub_on(listener: tokio::net::TcpListener) -> (App, TempState, String) {
    let path = temp_state("recv-regression");
    let state = App {
        inner: Arc::new(Shared::new(Hub::open(&path).unwrap())),
        token: None,
        state_path: path.to_path_buf(),
    };
    register(router(state.clone()), "worker", "pi", "default").await;
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    let app = router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (state, path, url)
}

type PeerSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect_worker(url: &str, recv: bool) -> PeerSocket {
    let (socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    send_connect(socket, recv).await
}

async fn send_connect(mut socket: PeerSocket, recv: bool) -> PeerSocket {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    socket
        .send(WsMsg::Text(
            json!({"type": "connect", "peer_id": "worker", "recv": recv})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    socket
}

async fn socket_frame(socket: &mut PeerSocket) -> Value {
    use futures_util::StreamExt;

    let frame = tokio::time::timeout(STUCK, socket.next())
        .await
        .expect("the expected socket frame did not arrive")
        .unwrap()
        .unwrap();
    serde_json::from_str(&frame.to_string()).unwrap()
}

/* AMESH_WS_WRITE_SECS is process-wide and the unit tests share one process, so a case that
shortens the write deadline runs in a child; the parent only checks that the child ran and
passed */
fn ran_in_child(test: &str, deadline_secs: &str) -> bool {
    if std::env::var_os("AMESH_WRITE_DEADLINE_CHILD").is_some() {
        return false;
    }
    let filter = format!("{}::{test}", module_path!().split_once("::").unwrap().1);
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &filter, "--nocapture"])
        .env("AMESH_WRITE_DEADLINE_CHILD", "1")
        .env("AMESH_WS_WRITE_SECS", deadline_secs)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && text.contains("test result: ok. 1 passed;"),
        "{test} must run and pass with a {deadline_secs} s write deadline:\n{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    true
}

/* a tuned loopback absorbs tens of MiB from a peer that stops reading; with small buffers at
both ends the hub's writes block after a few frames */
const TIGHT_BUFFER: u32 = 64 * 1024;

async fn tight_socket_hub() -> (App, TempState, String) {
    let listener = tokio::net::TcpSocket::new_v4().unwrap();
    /* an accepted socket takes the listener's send buffer */
    listener.set_send_buffer_size(TIGHT_BUFFER).unwrap();
    listener.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    socket_hub_on(listener.listen(16).unwrap()).await
}

/* connects with a tight receive buffer and reads nothing */
async fn connect_tight(url: &str, recv: bool) -> PeerSocket {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(TIGHT_BUFFER).unwrap();
    let addr = url.trim_start_matches("ws://").trim_end_matches("/ws");
    let stream = socket.connect(addr.parse().unwrap()).await.unwrap();
    let (socket, _) =
        tokio_tungstenite::client_async(url, tokio_tungstenite::MaybeTlsStream::Plain(stream))
            .await
            .unwrap();
    send_connect(socket, recv).await
}

/* takes the connected frame and nothing after it */
async fn connect_stalled_worker(url: &str, recv: bool) -> PeerSocket {
    let mut socket = connect_tight(url, recv).await;
    assert_eq!(socket_frame(&mut socket).await["type"], "connected");
    socket
}

/* far more than the tight buffers hold, and fewer than the INBOX_MAX a legacy inbox keeps,
so nothing handed back is evicted */
async fn flood(state: &App) -> Vec<Value> {
    let mut hub = state.inner.lock().await;
    (0..40)
        .map(|seq| {
            let event = json!({"type": "notify", "seq": seq, "message": "x".repeat(128 * 1024)});
            persist_then_deliver(&mut hub, "worker", event.clone(), now_unix()).unwrap();
            event
        })
        .collect()
}

async fn cut_off(state: &App, failure: &str) {
    until(
        state,
        |hub| {
            !hub.sockets.contains_key("worker")
                && hub
                    .peers
                    .get("worker")
                    .is_some_and(|peer| peer.status == "offline")
        },
        failure,
    )
    .await;
}

fn events_of(records: &[QueuedRecord]) -> Vec<Value> {
    records
        .iter()
        .map(|record| record.event().clone())
        .collect()
}

async fn owed_events(state: &App) -> Vec<Value> {
    events_of(state.inner.lock().await.inbox.records("worker"))
}

fn disk_events(hub: &Hub) -> Vec<Value> {
    let disk = read_snapshot(&hub.db).unwrap();
    events_of(disk.inbox.get("worker").map_or(&[], Vec::as_slice))
}

/* the payloads are large, so a mismatch names the records by seq */
fn seqs(events: &[Value]) -> Vec<Option<u64>> {
    events.iter().map(|event| event["seq"].as_u64()).collect()
}

#[tokio::test]
async fn an_acknowledger_that_stops_reading_is_cut_off_and_replayed_on_reconnect() {
    if ran_in_child(
        "an_acknowledger_that_stops_reading_is_cut_off_and_replayed_on_reconnect",
        "1",
    ) {
        return;
    }
    let (state, _path, url) = tight_socket_hub().await;
    let stalled = connect_stalled_worker(&url, true).await;
    let sent = flood(&state).await;
    let owed = owed_events(&state).await;
    assert_eq!(seqs(&owed), seqs(&sent));
    cut_off(&state, "the hub kept a connection that stopped reading").await;
    let left = owed_events(&state).await;
    assert!(
        left == owed,
        "copies the peer never took stay owed: {:?}",
        seqs(&left)
    );
    drop(stalled);
    let stalled = connect_stalled_worker(&url, true).await;
    cut_off(
        &state,
        "the hub kept replaying to a connection that stopped reading",
    )
    .await;
    let left = owed_events(&state).await;
    assert!(
        left == owed,
        "an unread replay stays owed: {:?}",
        seqs(&left)
    );
    drop(stalled);
    let mut socket = connect_worker(&url, true).await;
    assert_eq!(socket_frame(&mut socket).await["type"], "connected");
    for (seq, record) in owed.iter().enumerate() {
        let replay = socket_frame(&mut socket).await;
        assert!(
            replay == *record,
            "record {seq} must replay in order, got seq {}",
            replay["seq"]
        );
    }
}

#[tokio::test]
async fn a_legacy_peer_that_stops_reading_gets_its_unwritten_frames_back() {
    use futures_util::StreamExt;

    if ran_in_child(
        "a_legacy_peer_that_stops_reading_gets_its_unwritten_frames_back",
        "1",
    ) {
        return;
    }
    let (state, _path, url) = tight_socket_hub().await;
    let mut stalled = connect_stalled_worker(&url, false).await;
    let sent = flood(&state).await;
    cut_off(&state, "the hub kept a connection that stopped reading").await;
    let returned = owed_events(&state).await;
    assert!(
        !returned.is_empty(),
        "the frames the hub could not write come back to the inbox"
    );
    /* what the hub did write is still in the socket buffers: the peer takes those frames, then
    the end of the connection */
    let mut taken = Vec::new();
    while let Ok(Some(Ok(frame))) = tokio::time::timeout(STUCK, stalled.next()).await {
        taken.push(serde_json::from_str::<Value>(&frame.to_string()).unwrap());
    }
    taken.extend(returned);
    assert!(
        taken == sent,
        "every frame is either written or handed back, once and in order: {:?}",
        seqs(&taken)
    );
}

/* the acknowledging link that takes the name over is handed what the legacy link had not
written; those records were never in the inbox, so they must land there before the new link
can lose them by stalling too. The longer deadline lets the takeover happen while the legacy
link is still stuck */
#[tokio::test]
async fn a_legacy_link_taken_over_by_an_acknowledger_that_stops_reading_loses_nothing() {
    use futures_util::StreamExt;

    if ran_in_child(
        "a_legacy_link_taken_over_by_an_acknowledger_that_stops_reading_loses_nothing",
        "3",
    ) {
        return;
    }
    let (state, _path, url) = tight_socket_hub().await;
    let mut legacy = connect_stalled_worker(&url, false).await;
    let sent = flood(&state).await;
    let taker = connect_stalled_worker(&url, true).await;
    /* the handover is written down while the acknowledging link still holds the name: that
    link's own cut persists the hub again and would hide a handover that skipped its write */
    let (held, on_disk, taker_live) = tokio::time::timeout(STUCK, async {
        loop {
            {
                let hub = state.inner.lock().await;
                if !hub.inbox.records("worker").is_empty() {
                    return (
                        events_of(hub.inbox.records("worker")),
                        disk_events(&hub),
                        hub.sockets.contains_key("worker"),
                    );
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the frames the legacy link could not write never reached the inbox");
    assert!(
        taker_live,
        "the acknowledging link was cut before the handover could be checked"
    );
    assert!(
        held == on_disk,
        "the handover is on disk: memory {:?}, disk {:?}",
        seqs(&held),
        seqs(&on_disk)
    );
    cut_off(
        &state,
        "the hub kept the acknowledging link that stopped reading",
    )
    .await;
    drop(taker);
    let mut taken = Vec::new();
    while let Ok(Some(Ok(frame))) = tokio::time::timeout(STUCK, legacy.next()).await {
        let event = serde_json::from_str::<Value>(&frame.to_string()).unwrap();
        if event.get("seq").is_some() {
            taken.push(event);
        }
    }
    let mut socket = connect_worker(&url, true).await;
    assert_eq!(socket_frame(&mut socket).await["type"], "connected");
    while taken.len() < sent.len() {
        /* the inbox names a record by an id so the peer can acknowledge it */
        let mut replay = socket_frame(&mut socket).await;
        replay.as_object_mut().unwrap().remove("id");
        taken.push(replay);
    }
    assert!(
        taken == sent,
        "every accepted record reaches the peer once and in order: {:?}",
        seqs(&taken)
    );
}

/* the greeting carries the session id, so a long one is a frame the tight buffers cannot
take. Unix only: Windows takes a whole send of any size on a socket with nothing pending,
two sends deep, whatever the buffers (measured on windows-latest: an 8 MiB send went through
whole), so the first frame of a connection cannot be made unwritable there. The deadline is
the one every later frame meets, and the flood tests above hold it on Windows too */
#[cfg(unix)]
#[tokio::test]
async fn a_peer_whose_greeting_cannot_be_written_is_cut_off() {
    if ran_in_child("a_peer_whose_greeting_cannot_be_written_is_cut_off", "1") {
        return;
    }
    let (state, _path, url) = tight_socket_hub().await;
    if let Some(peer) = state.inner.lock().await.peers.get_mut("worker") {
        peer.session_id = "s".repeat(1024 * 1024);
    }
    let silent = connect_tight(&url, true).await;
    cut_off(
        &state,
        "the hub kept a connection whose greeting it could not write",
    )
    .await;
    drop(silent);
}

/* a legacy link takes its backlog out of the inbox when it connects, so a greeting it cannot
write must hand that backlog back; Unix only, for the reason above */
#[cfg(unix)]
#[tokio::test]
async fn a_legacy_peer_whose_greeting_cannot_be_written_keeps_its_backlog() {
    if ran_in_child(
        "a_legacy_peer_whose_greeting_cannot_be_written_keeps_its_backlog",
        "1",
    ) {
        return;
    }
    let (state, _path, url) = tight_socket_hub().await;
    let waiting = json!({"type": "notify", "seq": 0, "message": "waiting"});
    {
        let mut hub = state.inner.lock().await;
        persist_then_deliver(&mut hub, "worker", waiting.clone(), now_unix()).unwrap();
        if let Some(peer) = hub.peers.get_mut("worker") {
            peer.session_id = "s".repeat(1024 * 1024);
        }
    }
    let silent = connect_tight(&url, false).await;
    cut_off(
        &state,
        "the hub kept a connection whose greeting it could not write",
    )
    .await;
    drop(silent);
    let hub = state.inner.lock().await;
    let backlog = vec![waiting];
    assert_eq!(events_of(hub.inbox.records("worker")), backlog);
    assert_eq!(
        disk_events(&hub),
        backlog,
        "the returned backlog is on disk"
    );
}

#[tokio::test]
async fn a_legacy_connection_is_refused_without_losing_an_acknowledgers_backlog() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    let (state, path, url) = socket_hub().await;
    let mut socket = connect_worker(&url, true).await;
    assert_eq!(socket_frame(&mut socket).await["type"], "connected");
    drop(socket);
    until(
        &state,
        |hub| !hub.sockets.contains_key("worker"),
        "first socket stayed attached",
    )
    .await;
    {
        let mut hub = state.inner.lock().await;
        for i in 0..3 {
            persist_then_deliver(
                &mut hub,
                "worker",
                json!({"type": "notify", "message": format!("owed-{i}")}),
                now_unix(),
            )
            .unwrap();
        }
        *hub = Hub::open(&path).unwrap();
        assert!(hub.recv_known.contains("worker"));
    }
    let mut legacy = connect_worker(&url, false).await;
    assert_eq!(
        socket_frame(&mut legacy).await["error"],
        "this peer requires delivery acknowledgements; connect with recv:true"
    );
    assert!(matches!(
        tokio::time::timeout(STUCK, legacy.next())
            .await
            .expect("the refused legacy connection must close"),
        Some(Ok(WsMsg::Close(_))) | None
    ));
    drop(legacy);
    let expected = {
        let mut hub = state.inner.lock().await;
        assert!(!hub.sockets.contains_key("worker"));
        for i in 3..23 {
            persist_then_deliver(
                &mut hub,
                "worker",
                json!({"type": "notify", "message": format!("owed-{i}")}),
                now_unix(),
            )
            .unwrap();
        }
        hub.inbox
            .records("worker")
            .iter()
            .map(|record| record.event().clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(expected.len(), 23);
    assert_eq!(Hub::open(&path).unwrap().inbox.count("worker"), 23);
    let mut socket = connect_worker(&url, true).await;
    assert_eq!(socket_frame(&mut socket).await["type"], "connected");
    for (i, record) in expected.iter().enumerate() {
        let replay = socket_frame(&mut socket).await;
        assert_eq!(replay, *record, "record {i} must replay once in order");
        assert!(replay["id"].as_str().is_some_and(|id| !id.is_empty()));
        assert_eq!(replay["message"], format!("owed-{i}"));
        socket
            .send(WsMsg::Text(
                json!({"type": "recv", "id": replay["id"]})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
    }
    until(
        &state,
        |hub| hub.inbox.count("worker") == 0,
        "recv did not retire every replayed record",
    )
    .await;
    assert_eq!(Hub::open(&path).unwrap().inbox.count("worker"), 0);
    let quiet = Duration::from_millis(100);
    assert!(tokio::time::timeout(quiet, socket.next()).await.is_err());
}

#[tokio::test]
async fn a_refused_legacy_connection_keeps_the_acknowledging_socket_attached() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    let (state, _path, url) = socket_hub().await;
    let mut socket = connect_worker(&url, true).await;
    assert_eq!(socket_frame(&mut socket).await["type"], "connected");
    let generation = state.inner.lock().await.sockets["worker"].0;
    let mut legacy = connect_worker(&url, false).await;
    assert_eq!(
        socket_frame(&mut legacy).await["error"],
        "this peer requires delivery acknowledgements; connect with recv:true"
    );
    assert!(matches!(
        tokio::time::timeout(STUCK, legacy.next())
            .await
            .expect("the refused legacy connection must close"),
        Some(Ok(WsMsg::Close(_))) | None
    ));
    {
        let mut hub = state.inner.lock().await;
        assert_eq!(hub.sockets["worker"].0, generation);
        assert!(hub.recv_live.contains("worker"));
        persist_then_deliver(
            &mut hub,
            "worker",
            json!({"type": "notify", "message": "still attached"}),
            now_unix(),
        )
        .unwrap();
    }
    let frame = socket_frame(&mut socket).await;
    assert_eq!(frame["message"], "still attached");
    socket
        .send(WsMsg::Text(
            json!({"type": "recv", "id": frame["id"]})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    until(
        &state,
        |hub| hub.inbox.count("worker") == 0,
        "the incumbent could not acknowledge its record",
    )
    .await;
}

#[test]
fn a_legacy_socket_keeps_new_public_records_owed_to_an_acknowledger() {
    let (mut hub, path) = undelivered_hub();
    let mut rx = recv_peer(&mut hub, "worker");
    hub.recv_live.remove("worker");
    persist_then_deliver(
        &mut hub,
        "worker",
        json!({"type": "notify", "message": "live"}),
        now_unix(),
    )
    .unwrap();
    let copy = rx.try_recv().unwrap();
    assert_eq!(
        hub.inbox.count("worker"),
        1,
        "a legacy socket carries only a copy for a recv-promised peer"
    );
    assert_eq!(
        hub.inbox.records("worker")[0].event()["id"],
        copy.event()["id"]
    );
    assert!(copy.event()["id"].as_str().unwrap().starts_with("evt-"));
    assert_eq!(Hub::open(&path).unwrap().inbox.count("worker"), 1);
}

#[test]
fn a_legacy_socket_keeps_new_internal_records_owed_to_an_acknowledger() {
    let (mut hub, path) = undelivered_hub();
    let mut rx = recv_peer(&mut hub, "worker");
    hub.recv_live.remove("worker");
    let queued = queue_replies(
        &mut hub,
        vec![json!({"type": "notify", "to_peer": "worker", "message": "live"})],
        now_unix(),
    );
    persist_ok(&mut hub).unwrap();
    deliver_queued(&mut hub, queued);
    let copy = rx.try_recv().unwrap();
    assert_eq!(
        hub.inbox.count("worker"),
        1,
        "a legacy socket must not retire an internal record without recv"
    );
    assert_eq!(
        hub.inbox.records("worker")[0].event()["id"],
        copy.event()["id"]
    );
    assert_eq!(Hub::open(&path).unwrap().inbox.count("worker"), 1);
}

#[tokio::test]
async fn a_closing_legacy_connection_does_not_duplicate_its_durable_copies() {
    let (mut hub, path) = undelivered_hub();
    let rx = recv_peer(&mut hub, "worker");
    let generation = hub.conn_gen;
    persist_then_deliver(
        &mut hub,
        "worker",
        json!({"type": "notify", "message": "live"}),
        now_unix(),
    )
    .unwrap();
    let mut rx = rx;
    let copy = rx.try_recv().unwrap();
    let state = App {
        inner: Arc::new(Shared::new(hub)),
        token: None,
        state_path: path.to_path_buf(),
    };
    close_connection(&state, "worker", generation, false, rx, vec![copy]).await;
    assert_eq!(
        state.inner.lock().await.inbox.count("worker"),
        1,
        "a returned legacy copy is already owed"
    );
    assert_eq!(Hub::open(&path).unwrap().inbox.count("worker"), 1);
}

#[tokio::test]
async fn a_failed_connect_persist_reports_an_error_and_closes() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    let (state, _path, url) = socket_hub().await;
    {
        let mut hub = state.inner.lock().await;
        persist_then_deliver(
            &mut hub,
            "worker",
            json!({"type": "notify", "message": "older"}),
            now_unix(),
        )
        .unwrap();
        hub.db.execute_batch("CREATE TEMP TRIGGER fail_connect BEFORE INSERT ON recv_peers BEGIN SELECT RAISE(ABORT, 'forced connect failure'); END;").unwrap();
    }
    let mut socket = connect_worker(&url, true).await;
    let error = socket_frame(&mut socket).await;
    assert!(
        error["error"]
            .as_str()
            .is_some_and(|text| text.contains("forced connect failure")),
        "failed ownership persist must be an error, not connected: {error}"
    );
    let closed = tokio::time::timeout(STUCK, socket.next()).await.unwrap();
    assert!(
        matches!(closed, Some(Ok(WsMsg::Close(_)))),
        "failed ownership persist must close the socket: {closed:?}"
    );
    {
        let mut hub = state.inner.lock().await;
        assert!(
            !hub.sockets.contains_key("worker"),
            "failed connection must not own the socket"
        );
        assert!(!hub.recv_live.contains("worker"));
        assert!(!hub.recv_known.contains("worker"));
        hub.db.execute_batch("DROP TRIGGER fail_connect").unwrap();
        persist_then_deliver(
            &mut hub,
            "worker",
            json!({"type": "notify", "message": "newer"}),
            now_unix(),
        )
        .unwrap();
    }
    let mut socket = connect_worker(&url, true).await;
    assert_eq!(socket_frame(&mut socket).await["type"], "connected");
    let older = socket_frame(&mut socket).await;
    let newer = socket_frame(&mut socket).await;
    assert_eq!(older["message"], "older");
    assert_eq!(newer["message"], "newer");
    assert!(older["id"].is_string() && newer["id"].is_string());
    assert_ne!(older["id"], newer["id"]);
}

#[tokio::test]
async fn a_failed_replacement_keeps_the_incumbent_registered() {
    let (state, _path, url) = socket_hub().await;
    let mut incumbent = connect_worker(&url, true).await;
    assert_eq!(socket_frame(&mut incumbent).await["type"], "connected");
    let generation = {
        let hub = state.inner.lock().await;
        hub.db.execute_batch("CREATE TEMP TRIGGER fail_connect BEFORE INSERT ON recv_peers BEGIN SELECT RAISE(ABORT, 'forced connect failure'); END;").unwrap();
        hub.sockets["worker"].0
    };
    let mut failed = connect_worker(&url, true).await;
    let _ = socket_frame(&mut failed).await;
    {
        let mut hub = state.inner.lock().await;
        assert_eq!(
            hub.sockets.get("worker").map(|(generation, _)| *generation),
            Some(generation),
            "a failed replacement must leave the incumbent registered"
        );
        hub.db.execute_batch("DROP TRIGGER fail_connect").unwrap();
        persist_then_deliver(
            &mut hub,
            "worker",
            json!({"type": "notify", "message": "for incumbent"}),
            now_unix(),
        )
        .unwrap();
    }
    assert_eq!(
        socket_frame(&mut incumbent).await["message"],
        "for incumbent"
    );
    let mut successor = connect_worker(&url, true).await;
    assert_eq!(socket_frame(&mut successor).await["type"], "connected");
    assert_eq!(
        socket_frame(&mut successor).await["message"],
        "for incumbent"
    );
    assert_ne!(state.inner.lock().await.sockets["worker"].0, generation);
}

#[tokio::test]
async fn a_received_copy_is_not_requeued_when_a_legacy_connection_closes() {
    let (mut hub, path) = undelivered_hub();
    let mut rx = recv_peer(&mut hub, "worker");
    let generation = hub.conn_gen;
    persist_then_deliver(
        &mut hub,
        "worker",
        json!({"type": "notify", "message": "live"}),
        now_unix(),
    )
    .unwrap();
    let copy = rx.try_recv().unwrap();
    assert!(acknowledge_event(
        &mut hub,
        "worker",
        copy.event()["id"].as_str().unwrap()
    ));
    persist_ok(&mut hub).unwrap();
    let state = App {
        inner: Arc::new(Shared::new(hub)),
        token: None,
        state_path: path.to_path_buf(),
    };
    close_connection(&state, "worker", generation, false, rx, vec![copy]).await;
    assert_eq!(
        state.inner.lock().await.inbox.count("worker"),
        0,
        "closing a legacy socket must not resurrect a received copy"
    );
    assert_eq!(Hub::open(&path).unwrap().inbox.count("worker"), 0);
}

#[tokio::test]
async fn a_failed_request_does_not_undo_what_a_dropped_link_handed_back() {
    const FAIL: &str = "CREATE TEMP TRIGGER fail_write BEFORE INSERT ON inbox BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;";
    let ids = |hub: &Hub| -> Vec<String> {
        hub.inbox
            .records("worker")
            .iter()
            .filter_map(|record| record.event()["id"].as_str().map(str::to_string))
            .collect()
    };
    let (mut hub, path) = undelivered_hub();
    persist_ok(&mut hub).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    hub.sockets.insert("worker".into(), (1, tx));
    hub.db.execute_batch(FAIL).unwrap();
    let state = App {
        inner: Arc::new(Shared::new(hub)),
        token: None,
        state_path: path.to_path_buf(),
    };
    let on_the_link = vec![test_outbound(json!({"type": "notify", "id": "on-link"}))];
    close_connection(&state, "worker", 1, false, rx, on_the_link).await;
    let mut hub = state.inner.lock().await;
    for id in ["refused", "refused-again"] {
        let refused = json!({"type": "notify", "id": id});
        assert!(persist_then_deliver(&mut hub, "worker", refused, now_unix()).is_err());
        assert_eq!(
            ids(&hub),
            ["on-link"],
            "each failed request is undone and what the link handed back stays"
        );
    }
    assert_eq!(
        hub.peers["worker"].status, "offline",
        "the link stays dropped"
    );
    hub.db.execute_batch("DROP TRIGGER fail_write").unwrap();
    let landed = json!({"type": "notify", "id": "landed"});
    persist_then_deliver(&mut hub, "worker", landed, now_unix()).unwrap();
    hub.db.execute_batch(FAIL).unwrap();
    let refused = json!({"type": "notify", "id": "refused-after"});
    assert!(persist_then_deliver(&mut hub, "worker", refused, now_unix()).is_err());
    assert_eq!(
        ids(&hub),
        ["on-link", "landed"],
        "a failure after a write that landed goes back to that write"
    );
    drop(hub);
    assert_eq!(ids(&Hub::open(&path).unwrap()), ["on-link", "landed"]);
}

#[tokio::test]
async fn the_roster_names_each_socket_build_and_flags_a_stale_one() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::connect_async;
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    let path = temp_state("builds");
    let state = App {
        inner: Arc::new(Shared::new(Hub::open(&path).unwrap())),
        token: None,
        state_path: path.clone(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let serve_app = router(state.clone());
    tokio::spawn(async move {
        axum::serve(listener, serve_app).await.unwrap();
    });
    let own = crate::hub::own_build().expect("a unix binary has a build");
    let extension = crate::hub::pi_extension_build();
    let mut sockets = Vec::new();
    for (id, backend, build) in [
        ("fresh", "codex", Some(own)),
        ("old", "codex", Some("0:0")),
        ("legacy", "codex", None),
        ("away", "codex", None),
        ("pi-current", "pi", Some(extension)),
        ("pi-binary", "pi", Some(own)),
    ] {
        let _ = json_req(
            router(state.clone()),
            "POST",
            "/peers",
            json!({"name": id, "backend": backend, "peer_id": id}),
        )
        .await;
        if id == "away" {
            continue;
        }
        let (socket, _) = connect_async(format!("ws://{addr}/ws")).await.unwrap();
        let (mut w, mut r) = socket.split();
        let mut connect = json!({"type": "connect", "peer_id": id, "recv": true});
        if let Some(build) = build {
            connect["build"] = json!(build);
        }
        w.send(WsMsg::Text(connect.to_string().into()))
            .await
            .unwrap();
        assert!(r
            .next()
            .await
            .unwrap()
            .unwrap()
            .to_string()
            .contains("connected"));
        sockets.push((w, r));
    }
    let (_, health) = json_req(router(state.clone()), "GET", "/health", json!({})).await;
    assert_eq!(health["build"], own, "the hub names the build it runs");
    let (_, snap) = json_req(router(state.clone()), "GET", "/snapshot", json!({})).await;
    let row = |id: &str| {
        snap["roster"]
            .as_array()
            .unwrap()
            .iter()
            .find(|peer| peer["peer_id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("no {id} in {snap}"))
    };
    assert_eq!(row("fresh")["build"], own);
    assert_eq!(
        row("fresh")["stale"],
        false,
        "a client on the hub's build is current"
    );
    assert_eq!(
        row("old")["stale"],
        true,
        "a client on another build is stale"
    );
    assert_eq!(
        row("legacy")["stale"],
        true,
        "a client that names no build predates the field"
    );
    assert!(
        row("away")["stale"].is_null(),
        "without a socket there is nothing to judge"
    );
    assert!(row("away")["build"].is_null());
    assert_eq!(
        row("pi-current")["stale"],
        false,
        "a Pi extension rendered from this binary's template is current"
    );
    assert_eq!(
        row("pi-binary")["stale"],
        true,
        "a Pi extension that names a binary was rendered before the template label"
    );
}

#[cfg(unix)]
#[test]
fn a_build_changes_when_its_file_is_rewritten_in_place() {
    use std::os::unix::fs::MetadataExt;
    let path = temp_state("build-of");
    fs::write(&*path, b"first build").unwrap();
    let first = crate::sys::build_of(&path).unwrap();
    let inode = fs::metadata(&*path).unwrap().ino();
    std::thread::sleep(Duration::from_millis(20));
    /* the same length, so only the time tells the two apart */
    fs::write(&*path, b"other build").unwrap();
    assert_eq!(
        fs::metadata(&*path).unwrap().ino(),
        inode,
        "precondition: a rewrite in place keeps the inode"
    );
    assert_ne!(
        crate::sys::build_of(&path).unwrap(),
        first,
        "a rewrite in place is another build"
    );
}

#[cfg(unix)]
#[test]
fn a_build_names_its_file_without_the_device_number() {
    use std::os::unix::fs::MetadataExt;
    let path = temp_state("build-dev");
    fs::write(&*path, b"build").unwrap();
    let meta = fs::metadata(&*path).unwrap();
    /* st_dev changes across macOS boots while the file stays the same */
    assert_eq!(
        crate::sys::build_of(&path).unwrap(),
        format!(
            "{}:{}:{}.{:09}",
            meta.ino(),
            meta.size(),
            meta.mtime(),
            meta.mtime_nsec()
        )
    );
}

/* how many waiters the hub's change signal has: a connection a lease holds back is one */
async fn watchers_reach(state: &App, count: usize, failure: &str) {
    tokio::time::timeout(STUCK, async {
        while state.inner.lock().await.changes.receiver_count() != count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect(failure);
}

async fn notify_socket_worker(app: &Router, message: &str) {
    let (status, body) = json_req(
        app.clone(),
        "POST",
        "/notify",
        json!({"from_peer": "boss", "to_peer": "worker", "message": message}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn settle_worker(app: &Router, lease: &str) {
    let (status, body) = json_req(
        app.clone(),
        "POST",
        "/asks/pending/settle",
        json!({"peer_id": "worker", "lease": lease}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/* worker's one record, "held", went out to a pending read under the returned lease */
async fn leased_socket_hub() -> (App, TempState, String, Router, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (state, path, url) = socket_hub_on(listener).await;
    let app = router(state.clone());
    notify_socket_worker(&app, "held").await;
    let (status, read) = json_req(
        app.clone(),
        "GET",
        "/asks/pending?peer_id=worker",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{read}");
    let lease = read["lease"]
        .as_str()
        .expect("the read leases what it hands out")
        .to_string();
    /* it outlives the test, so only what the test does ends it */
    let id = read["inbox"][0]["id"].as_str().unwrap().to_string();
    let end = Instant::now() + STUCK * 2;
    let mut hub = state.inner.lock().await;
    hub.inbox.lease("worker", &lease, vec![id], end);
    drop(hub);
    (state, path, url, app, lease)
}

/* a hook reads the backlog over HTTP and settles once it has shown it; a drainer that connects
in between must not get the same records replayed, so its connection waits out the lease */
#[tokio::test]
async fn a_connection_waits_out_a_pending_read_lease_instead_of_replaying_it() {
    let (state, _path, url, app, lease) = leased_socket_hub().await;
    let watchers = state.inner.lock().await.changes.receiver_count();
    let mut socket = connect_worker(&url, true).await;
    watchers_reach(
        &state,
        watchers + 1,
        "the connection attached while a pending read held the backlog",
    )
    .await;
    settle_worker(&app, &lease).await;
    notify_socket_worker(&app, "after").await;
    assert_eq!(socket_frame(&mut socket).await["type"], "connected");
    assert_eq!(
        socket_frame(&mut socket).await["message"],
        "after",
        "the record the hook showed and settled is not replayed"
    );
}

/* a reader that never settles sends the hub nothing more, so the lease running out is what
lets the connection attach, and the connection gets the record again. Pi pings every 10 s,
also before it is greeted, and a ping read while the connection waits keeps it waiting */
#[tokio::test]
async fn a_connection_held_by_an_unsettled_lease_attaches_when_it_runs_out() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (state, _path, url) = socket_hub_on(listener).await;
    notify_socket_worker(&router(state.clone()), "held").await;
    let (watchers, ids) = {
        let mut hub = state.inner.lock().await;
        hub.inbox.ensure_ids("worker");
        let id = hub.inbox.records("worker")[0].event()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let end = Instant::now() + STUCK * 2;
        hub.inbox
            .lease("worker", "unsettled", vec![id.clone()], end);
        (hub.changes.receiver_count(), vec![id])
    };
    let mut socket = connect_worker(&url, true).await;
    watchers_reach(
        &state,
        watchers + 1,
        "the connection attached while the lease was live",
    )
    .await;
    /* the connection is seen waiting, so the end may come near; the ping makes it read that */
    let left = Duration::from_secs(1);
    let end = Instant::now() + left;
    let mut hub = state.inner.lock().await;
    hub.inbox.lease("worker", "unsettled", ids, end);
    drop(hub);
    socket
        .send(WsMsg::Text(json!({"type": "ping"}).to_string().into()))
        .await
        .unwrap();
    assert_eq!(socket_frame(&mut socket).await["type"], "connected");
    assert!(
        Instant::now() >= end,
        "the connection attached while the lease was live"
    );
    assert_eq!(
        socket_frame(&mut socket).await["message"],
        "held",
        "the record comes back once the lease runs out"
    );
}

/* a client that gives up while its connection waits must not take the name later from one
that is still there */
#[tokio::test]
async fn a_connection_closed_while_it_waits_leaves_the_name_to_the_one_still_waiting() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    let (state, _path, url, app, lease) = leased_socket_hub().await;
    let watchers = state.inner.lock().await.changes.receiver_count();
    let mut kept = connect_worker(&url, true).await;
    watchers_reach(&state, watchers + 1, "the first connection attached early").await;
    let mut gone = connect_worker(&url, true).await;
    watchers_reach(&state, watchers + 2, "the second connection attached early").await;
    gone.send(WsMsg::Close(None)).await.unwrap();
    drop(gone);
    watchers_reach(
        &state,
        watchers + 1,
        "the hub kept waiting for a connection that closed",
    )
    .await;
    settle_worker(&app, &lease).await;
    notify_socket_worker(&app, "after").await;
    assert_eq!(socket_frame(&mut kept).await["type"], "connected");
    assert_eq!(
        socket_frame(&mut kept).await["message"],
        "after",
        "the connection still there keeps the name"
    );
}

#[tokio::test]
async fn standalone_notify_and_recv_can_commit_with_unrelated_writes_blocked() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    let (state, path, url) = socket_hub().await;
    let mut socket = connect_worker(&url, true).await;
    assert_eq!(socket_frame(&mut socket).await["type"], "connected");
    state
        .inner
        .lock()
        .await
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER block_full_write BEFORE INSERT ON recv_peers
         BEGIN SELECT RAISE(ABORT, 'unrelated full write'); END;",
        )
        .unwrap();

    let (status, notice) = json_req(
        router(state.clone()),
        "POST",
        "/notify",
        json!({"to_peer":"worker","message":"delta"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{notice}");
    let copy = socket_frame(&mut socket).await;
    assert_eq!(copy["id"], notice["id"]);
    assert_eq!(
        Hub::open(&path).unwrap().inbox.records("worker")[0].event()["id"],
        copy["id"]
    );
    socket
        .send(WsMsg::Text(
            json!({"type":"recv","id":copy["id"]}).to_string().into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(
        STUCK,
        until(
            &state,
            |hub| hub.inbox.count("worker") == 0,
            "receipt is persisted",
        ),
    )
    .await
    .unwrap();
    assert_eq!(Hub::open(&path).unwrap().inbox.count("worker"), 0);
}

#[tokio::test]
async fn a_failed_incremental_recv_preserves_the_record_and_replays_after_restart() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    let (state, path, url) = socket_hub().await;
    let mut socket = connect_worker(&url, true).await;
    assert_eq!(socket_frame(&mut socket).await["type"], "connected");
    let (_, reply) = json_req(
        router(state.clone()),
        "POST",
        "/notify",
        json!({"to_peer":"worker","message":"hold"}),
    )
    .await;
    let id = reply["id"].as_str().unwrap();
    assert_eq!(socket_frame(&mut socket).await["id"], id);
    state
        .inner
        .lock()
        .await
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER block_recv BEFORE DELETE ON inbox
         BEGIN SELECT RAISE(ABORT, 'receipt write failed'); END;",
        )
        .unwrap();
    socket
        .send(WsMsg::Text(
            json!({"type":"recv","id":id}).to_string().into(),
        ))
        .await
        .unwrap();
    socket.send(WsMsg::Ping(vec![42].into())).await.unwrap();
    assert_eq!(
        tokio::time::timeout(STUCK, socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        WsMsg::Pong(vec![42].into())
    );
    {
        let hub = state.inner.lock().await;
        assert!(hub.last_write_failed);
        assert_eq!(hub.inbox.records("worker")[0].event()["id"], id);
    }
    assert_eq!(
        Hub::open(&path).unwrap().inbox.records("worker")[0].event()["id"],
        id
    );
    drop(socket);
    tokio::time::timeout(
        STUCK,
        until(
            &state,
            |hub| !hub.sockets.contains_key("worker"),
            "the original connection closes before reopening the store",
        ),
    )
    .await
    .unwrap();

    let restarted = App {
        inner: Arc::new(Shared::new(Hub::open(&path).unwrap())),
        token: None,
        state_path: path.to_path_buf(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    let app = router(restarted.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut socket = connect_worker(&url, true).await;
    assert_eq!(socket_frame(&mut socket).await["type"], "connected");
    assert_eq!(socket_frame(&mut socket).await["id"], id);
    server.abort();
}

#[test]
fn a_recv_count_mismatch_falls_back_to_the_snapshot() {
    let path = temp_state("recv-count-mismatch");
    let mut hub = Hub::open(&path).unwrap();
    let _socket = recv_peer(&mut hub, "worker");
    queue_inbox(
        &mut hub,
        "worker",
        [
            json!({"id":"evt-matching","type":"notify"}),
            json!({"id":"evt-matching","type":"notify","message":"second"}),
        ],
        17,
    );
    persist(&mut hub).unwrap();
    hub.db
        .execute(
            "UPDATE inbox SET payload=json_set(payload,'$.id','evt-on-disk') WHERE seq=1",
            [],
        )
        .unwrap();
    persist_received(&mut hub, "worker", "evt-matching").unwrap();
    assert_eq!(hub.inbox.count("worker"), 0);
    assert_eq!(Hub::open(&path).unwrap().inbox.count("worker"), 0);
}

#[tokio::test]
async fn a_failed_notify_append_leaves_nothing_to_deliver() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    let (state, path, url) = socket_hub().await;
    let mut socket = connect_worker(&url, true).await;
    assert_eq!(socket_frame(&mut socket).await["type"], "connected");
    state
        .inner
        .lock()
        .await
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER block_notify BEFORE INSERT ON inbox
         BEGIN SELECT RAISE(ABORT, 'notify write failed'); END;",
        )
        .unwrap();
    let (status, body) = json_req(
        router(state.clone()),
        "POST",
        "/notify",
        json!({"to_peer":"worker","message":"uncommitted"}),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(state.inner.lock().await.inbox.count("worker"), 0);
    assert_eq!(Hub::open(&path).unwrap().inbox.count("worker"), 0);
    socket.send(WsMsg::Ping(vec![42].into())).await.unwrap();
    assert_eq!(
        tokio::time::timeout(STUCK, socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        WsMsg::Pong(vec![42].into())
    );
}

async fn inbox_after_a_failed_disconnect() -> (App, TempState) {
    let path = temp_state("inbox-unwritten");
    let mut hub = Hub::open(&path).unwrap();
    let rx = recv_peer(&mut hub, "worker");
    let generation = hub.conn_gen;
    queue_inbox(
        &mut hub,
        "worker",
        [json!({"type":"notify","id":"evt-original"})],
        17,
    );
    persist(&mut hub).unwrap();
    hub.db.execute_batch("PRAGMA query_only = ON").unwrap();
    let app = App {
        inner: Arc::new(Shared::new(hub)),
        token: None,
        state_path: path.to_path_buf(),
    };
    close_connection(&app, "worker", generation, true, rx, vec![]).await;
    {
        let hub = app.inner.lock().await;
        assert!(hub.unwritten.is_some());
        hub.db.execute_batch("PRAGMA query_only = OFF").unwrap();
    }
    (app, path)
}

fn fail_and_restore_inbox(hub: &mut Hub) {
    hub.db.execute_batch("PRAGMA query_only = ON").unwrap();
    assert!(persist_ok(hub).is_err());
    hub.db.execute_batch("PRAGMA query_only = OFF").unwrap();
}

#[tokio::test]
async fn later_rollback_does_not_restore_an_acknowledged_inbox_record() {
    let (app, path) = inbox_after_a_failed_disconnect().await;
    let mut hub = app.inner.lock().await;
    persist_received(&mut hub, "worker", "evt-original").unwrap();
    assert_eq!(Hub::open(&path).unwrap().inbox.count("worker"), 0);
    fail_and_restore_inbox(&mut hub);
    assert_eq!(
        hub.inbox.count("worker"),
        0,
        "the old rollback image must not restore the receipt"
    );
}

#[tokio::test]
async fn later_rollback_keeps_an_inbox_notification_that_was_committed() {
    let (app, path) = inbox_after_a_failed_disconnect().await;
    let (status, reply) = json_req(
        router(app.clone()),
        "POST",
        "/notify",
        json!({"to_peer":"worker","message":"retained"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let mut hub = app.inner.lock().await;
    let expected = hub.inbox.records("worker").to_vec();
    assert_eq!(expected[1].event()["id"], reply["id"]);
    assert_eq!(Hub::open(&path).unwrap().inbox.records("worker"), expected);
    fail_and_restore_inbox(&mut hub);
    assert_eq!(
        hub.inbox.records("worker"),
        expected,
        "the old rollback image must not discard the notification"
    );
}

/* an ack closes the ask for good, so the copy still owed to the recipient, on an attached
acknowledger or in a queue the hook reads, goes with it: it would be new work for the model
again, and it would count against the queue forever where no receipt can be found */
#[tokio::test]
async fn an_acked_ask_leaves_the_recipients_queue() {
    let (app, inner, _state) = test_app_with_hub();
    register(app.clone(), "boss", "pi", "default").await;
    let _rx = recv_peer(&mut *inner.lock().await, "worker");
    let (_, ask) = json_req(
        app.clone(),
        "POST",
        "/ask",
        json!({"from_peer": "boss", "to_peer": "worker", "text": "question"}),
    )
    .await;
    let cid = ask["correlation_id"].as_str().unwrap().to_string();
    let (_, notify) = json_req(
        app.clone(),
        "POST",
        "/notify",
        json!({"from_peer": "boss", "to_peer": "worker", "message": "unrelated"}),
    )
    .await;
    assert_eq!(notify["ok"], true, "{notify}");
    let owed = |hub: &Hub| {
        hub.inbox
            .records("worker")
            .iter()
            .map(|record| record.event()["type"].as_str().unwrap_or("").to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(owed(&*inner.lock().await), ["ask", "notify"]);
    let (status, body) = json_req(
        app.clone(),
        "POST",
        "/ack",
        json!({"correlation_id": cid, "message": "answer", "from_peer": "worker"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let hub = inner.lock().await;
    assert_eq!(
        owed(&hub),
        ["notify"],
        "the closed ask's copy goes, the rest stays"
    );
    assert!(
        hub.inbox
            .records("boss")
            .iter()
            .any(|record| record.event()["type"] == "ack"
                && record.event()["correlation_id"] == cid.as_str()),
        "the ack still travels to the asker"
    );
}

/* Claude Code holds what its inbox takes during a turn and starts a turn with it after the
turn ends, so an ask on its way there, on the drainer's socket or written into the inbox, is
in transit until a UserPromptSubmit carries it; a hook leaves it out of its list meanwhile.
Other runtimes take what arrives into the running turn, so nothing of theirs is held */
#[tokio::test]
async fn an_ask_on_its_way_through_a_claude_inbox_is_in_transit_until_a_prompt_carries_it() {
    let (app, inner, _state) = test_app_with_hub();
    register(app.clone(), "boss", "pi", "default").await;
    let _claude = recv_peer(&mut *inner.lock().await, "worker");
    let _codex = recv_peer(&mut *inner.lock().await, "other");
    {
        let mut hub = inner.lock().await;
        let worker = hub.peers.get_mut("worker").unwrap();
        worker.backend = "claude-code".into();
        worker.session_id = "s1".into();
        hub.peers.get_mut("other").unwrap().backend = "codex".into();
    }
    let ask = |to: &'static str| {
        let app = app.clone();
        async move {
            json_req(
                app,
                "POST",
                "/ask",
                json!({"from_peer": "boss", "to_peer": to, "text": "q"}),
            )
            .await
            .1["correlation_id"]
                .as_str()
                .unwrap()
                .to_string()
        }
    };
    let cid = ask("worker").await;
    let other = ask("other").await;
    let in_transit = |peer: &'static str, cid: String, query: &'static str| {
        let app = app.clone();
        async move {
            let (_, read) = json_req(
                app,
                "GET",
                &format!("/asks/pending?peer_id={peer}{query}"),
                json!({}),
            )
            .await;
            read["asks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|ask| ask["correlation_id"] == cid.as_str())
                .map(|ask| ask["in_transit"] == true)
        }
    };
    assert_eq!(
        in_transit("worker", cid.clone(), "").await,
        Some(true),
        "on the drainer's socket"
    );
    assert_eq!(
        in_transit("other", other.clone(), "").await,
        Some(false),
        "Codex takes it into the running turn"
    );
    {
        let mut hub = inner.lock().await;
        let id = hub.inbox.records("worker")[0].event()["id"]
            .as_str()
            .unwrap()
            .to_string();
        persist_received(&mut hub, "worker", &id).unwrap();
    }
    assert_eq!(
        in_transit("worker", cid.clone(), "").await,
        Some(true),
        "written into the host's inbox, which holds it for the turn's end"
    );
    json_req(
        app.clone(),
        "POST",
        "/asks/shown",
        json!({"peer_id": "worker", "session_id": "s1", "correlation_ids": [cid.clone()]}),
    )
    .await;
    assert_eq!(
        in_transit("worker", cid.clone(), "").await,
        Some(false),
        "a prompt carried it: the host has handed it on"
    );
    assert_eq!(
        in_transit("worker", cid, "").await,
        Some(false),
        "and it stays handed on"
    );
}

/* Only the peer's current session may report one of its own open asks. */
#[tokio::test]
async fn a_prompt_report_takes_only_the_current_sessions_own_open_asks() {
    let (app, inner, _state) = test_app_with_hub();
    register(app.clone(), "boss", "pi", "default").await;
    let _claude = recv_peer(&mut *inner.lock().await, "worker");
    let _other = recv_peer(&mut *inner.lock().await, "other");
    let _pi = recv_peer(&mut *inner.lock().await, "pi-worker");
    {
        let mut hub = inner.lock().await;
        let pi = hub.peers.get_mut("pi-worker").unwrap();
        pi.backend = "pi".into();
        pi.session_id = "s3".into();
        let worker = hub.peers.get_mut("worker").unwrap();
        worker.backend = "claude-code".into();
        worker.session_id = "s1".into();
        let other = hub.peers.get_mut("other").unwrap();
        other.backend = "codex".into();
        other.session_id = "s2".into();
    }
    let ask = |to: &'static str| {
        let app = app.clone();
        async move {
            json_req(
                app,
                "POST",
                "/ask",
                json!({"from_peer": "boss", "to_peer": to, "text": "q"}),
            )
            .await
            .1["correlation_id"]
                .as_str()
                .unwrap()
                .to_string()
        }
    };
    let open = ask("worker").await;
    let closed = ask("worker").await;
    let foreign = ask("other").await;
    let pi_ask = ask("pi-worker").await;
    json_req(
        app.clone(),
        "POST",
        "/ack",
        json!({"correlation_id": closed, "message": "done", "from_peer": "worker"}),
    )
    .await;
    let report = |peer: &str, session: &str, ids: Vec<String>| {
        let app = app.clone();
        let body = json!({"peer_id": peer, "session_id": session, "correlation_ids": ids});
        async move { json_req(app, "POST", "/asks/shown", body).await.1["accepted"].clone() }
    };
    let all = vec![
        open.clone(),
        closed.clone(),
        foreign.clone(),
        "ask-unknown".into(),
    ];
    assert_eq!(
        report("worker", "old", all.clone()).await,
        json!([]),
        "another session"
    );
    assert_eq!(
        report("other", "s2", vec![foreign.clone()]).await,
        json!([foreign.clone()]),
        "Codex current session"
    );
    assert_eq!(
        report("pi-worker", "old", vec![pi_ask.clone()]).await,
        json!([]),
        "Pi old session"
    );
    assert_eq!(
        report("pi-worker", "s3", vec![pi_ask.clone()]).await,
        json!([pi_ask.clone()]),
        "Pi current session"
    );
    assert_eq!(
        report("worker", "s1", all).await,
        json!([open.clone()]),
        "only its own open ask"
    );
    for (peer, cid) in [
        ("worker", &open),
        ("other", &foreign),
        ("pi-worker", &pi_ask),
    ] {
        let (_, rows) = json_req(
            app.clone(),
            "GET",
            &format!("/asks/pending?peer_id={peer}"),
            json!({}),
        )
        .await;
        let row = rows["asks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["correlation_id"] == cid.as_str())
            .unwrap();
        assert_eq!(row["shown"], true, "shown for {peer}");
        assert_eq!(row["in_transit"], false, "shown is not in transit");
    }
    let hub = inner.lock().await;
    assert_eq!(hub.shown.len(), 3);
    assert_eq!(hub.shown.get(&open).map(String::as_str), Some("s1"));
    assert_eq!(hub.shown.get(&foreign).map(String::as_str), Some("s2"));
    assert_eq!(hub.shown.get(&pi_ask).map(String::as_str), Some("s3"));
}

/* a prompt can carry an ask before its drainer's recv reaches the hub, and an ask queued while
the session was away goes out when its drainer attaches: either way the ask is in transit
exactly while the host still holds it */
#[tokio::test]
async fn an_ask_is_in_transit_from_the_attachment_whatever_comes_first() {
    let (app, inner, _state) = test_app_with_hub();
    register(app.clone(), "boss", "pi", "default").await;
    let _claude = recv_peer(&mut *inner.lock().await, "worker");
    {
        let mut hub = inner.lock().await;
        let worker = hub.peers.get_mut("worker").unwrap();
        worker.backend = "claude-code".into();
        worker.session_id = "s1".into();
    }
    let (_, ask) = json_req(
        app.clone(),
        "POST",
        "/ask",
        json!({"from_peer": "boss", "to_peer": "worker", "text": "q"}),
    )
    .await;
    let cid = ask["correlation_id"].as_str().unwrap().to_string();
    let row = |app: Router, cid: String| async move {
        let (_, read) = json_req(app, "GET", "/asks/pending?peer_id=worker", json!({})).await;
        read["asks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|ask| ask["correlation_id"] == cid.as_str())
            .cloned()
            .unwrap()
    };
    {
        /* queued long before this attachment, as a backlog from while the session was away,
        and the drainer attaches again now */
        let mut hub = inner.lock().await;
        let mut records = hub.inbox.take("worker");
        records = records
            .into_iter()
            .map(|record| QueuedRecord::new(record.event().clone(), now_unix() - 7200))
            .collect();
        hub.inbox.put("worker", records);
        hub.live_since.remove("worker");
        note_attach(&mut hub, "worker");
    }
    assert_eq!(
        row(app.clone(), cid.clone()).await["in_transit"],
        true,
        "an old backlog counts from the attachment"
    );
    json_req(
        app.clone(),
        "POST",
        "/asks/shown",
        json!({"peer_id": "worker", "session_id": "s1", "correlation_ids": [cid.clone()]}),
    )
    .await;
    {
        let mut hub = inner.lock().await;
        let id = hub.inbox.records("worker")[0].event()["id"]
            .as_str()
            .unwrap()
            .to_string();
        persist_received(&mut hub, "worker", &id).unwrap();
        assert!(
            !hub.held_by_claude.contains_key("worker"),
            "a recv after the prompt holds nothing back"
        );
        assert!(
            !hub.live_since.contains_key("worker"),
            "nothing asked is owed any more"
        );
    }
    let row = row(app.clone(), cid.clone()).await;
    assert_eq!(row["in_transit"], false);
    assert_eq!(
        row["shown"], true,
        "lists name it without its text from now on"
    );
}

async fn shown_fixture() -> (Router, Arc<Shared>, TempState, String) {
    let (app, inner, state) = test_app_with_hub();
    register(app.clone(), "boss", "pi", "default").await;
    let (status, _) = json_req(
        app.clone(), "POST", "/peers",
        json!({"peer_id": "worker", "name": "worker", "backend": "codex", "circle": "default", "session_id": "s1"}),
    ).await;
    assert_eq!(status, StatusCode::OK);
    let (_, ask) = json_req(
        app.clone(),
        "POST",
        "/ask",
        json!({"from_peer": "boss", "to_peer": "worker", "text": "remember me"}),
    )
    .await;
    let cid = ask["correlation_id"].as_str().unwrap().to_string();
    /* the transport has settled; only the still-open ask needs to survive pruning */
    let (_, pending) = json_req(
        app.clone(),
        "GET",
        "/asks/pending?peer_id=worker",
        json!({}),
    )
    .await;
    let (_, settled) = json_req(
        app.clone(),
        "POST",
        "/asks/pending/settle",
        json!({"peer_id": "worker", "lease": pending["lease"]}),
    )
    .await;
    assert_eq!(settled["ok"], true);
    let (_, report) = json_req(
        app.clone(),
        "POST",
        "/asks/shown",
        json!({"peer_id": "worker", "session_id": "s1", "correlation_ids": [cid]}),
    )
    .await;
    assert_eq!(report["accepted"], json!([cid]));
    (app, inner, state, cid)
}

#[tokio::test]
async fn a_pi_presentation_read_only_names_open_shown_asks_of_the_current_session() {
    let (app, inner, _state, cid) = shown_fixture().await;
    {
        let mut hub = inner.lock().await;
        hub.peers.get_mut("worker").unwrap().backend = "pi".into();
    }
    json_req(
        app.clone(),
        "POST",
        "/ask",
        json!({"from_peer": "boss", "to_peer": "worker", "text": "not shown"}),
    )
    .await;
    let before = inner.lock().await.inbox.clone();
    let (status, view) = json_req(
        app.clone(),
        "GET",
        "/asks/pending?peer_id=worker&presentation_session=s1",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(view["asks"].as_array().unwrap().len(), 1);
    assert_eq!(view["asks"][0]["correlation_id"], cid);
    assert!(view.get("inbox").is_none() && view.get("lease").is_none());
    assert_eq!(inner.lock().await.inbox, before);
    for invalid in ["other", ""] {
        let (status, _) = json_req(
            app.clone(),
            "GET",
            &format!("/asks/pending?peer_id=worker&presentation_session={invalid}"),
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "invalid session {invalid:?}");
        assert_eq!(inner.lock().await.inbox, before);
    }
    {
        let mut hub = inner.lock().await;
        hub.peers.get_mut("worker").unwrap().backend = "codex".into();
    }
    let (status, _) = json_req(
        app.clone(),
        "GET",
        "/asks/pending?peer_id=worker&presentation_session=s1",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "non-Pi presentation read");
    assert_eq!(inner.lock().await.inbox, before);
    let (status, ordinary) = json_req(app, "GET", "/asks/pending?peer_id=worker", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ordinary["inbox"].as_array().unwrap().len(), 1);
    assert!(
        ordinary["lease"].as_str().is_some(),
        "ordinary pending takes a lease"
    );
    assert_ne!(inner.lock().await.inbox, before);
}

async fn shown_row(app: Router, peer: &str, cid: &str) -> Value {
    let (_, rows) = json_req(
        app,
        "GET",
        &format!("/asks/pending?peer_id={peer}"),
        json!({}),
    )
    .await;
    rows["asks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["correlation_id"] == cid)
        .unwrap()
        .clone()
}

async fn prune_shown_worker(inner: &Arc<Shared>) {
    let mut hub = inner.lock().await;
    hub.peers.get_mut("worker").unwrap().last_seen = 1;
    assert!(refresh_peers(&mut hub).0);
    assert!(!hub.peers.contains_key("worker"));
    assert_eq!(hub.owed["worker"].owner, "s1");
    assert_eq!(hub.inbox.count("worker"), 0);
}

#[tokio::test]
async fn a_shown_ask_survives_the_same_session_returning_after_prune() {
    let (app, inner, _state, cid) = shown_fixture().await;
    prune_shown_worker(&inner).await;
    let (status, _) = json_req(app.clone(), "POST", "/peers",
        json!({"peer_id":"worker", "name":"worker", "backend":"codex", "circle":"default", "session_id":"s1"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(shown_row(app, "worker", &cid).await["shown"], true);
}

#[tokio::test]
async fn a_shown_ask_survives_a_pruned_row_and_a_sessionless_registration() {
    let (app, inner, _state, cid) = shown_fixture().await;
    assert_eq!(shown_row(app.clone(), "worker", &cid).await["shown"], true);
    prune_shown_worker(&inner).await;
    let (status, _) = json_req(
        app.clone(),
        "POST",
        "/peers",
        json!({"peer_id":"worker", "name":"worker", "backend":"codex", "circle":"default"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        shown_row(app.clone(), "worker", &cid).await["shown"],
        false,
        "a sessionless row cannot borrow presentation evidence from the owed session"
    );
    let (status, _) = json_req(app.clone(), "POST", "/peers",
        json!({"peer_id":"worker", "name":"worker", "backend":"codex", "circle":"default", "session_id":"s1"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(shown_row(app.clone(), "worker", &cid).await["shown"], true);
    assert!(inner.lock().await.asks.get(&cid).unwrap().open);
    json_req(
        app,
        "POST",
        "/ack",
        json!({"from_peer":"worker", "correlation_id":cid,"message":"got it"}),
    )
    .await;
    assert!(inner.lock().await.shown.is_empty());
}

#[tokio::test]
async fn a_shown_ask_follows_its_pruned_session_to_a_new_name() {
    let (app, inner, _state, cid) = shown_fixture().await;
    prune_shown_worker(&inner).await;
    let (status, _) = json_req(app.clone(), "POST", "/peers",
        json!({"peer_id":"renamed", "name":"renamed", "backend":"codex", "circle":"default", "session_id":"s1"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(shown_row(app, "renamed", &cid).await["shown"], true);
    assert_eq!(
        inner.lock().await.asks.get(&cid).unwrap().to_peer_id,
        "renamed"
    );
}

#[tokio::test]
async fn a_new_session_cannot_use_stale_shown_evidence_even_without_replacement_cleanup() {
    let (app, inner, _state, cid) = shown_fixture().await;
    {
        /* isolate the read guard from the existing replacement path that normally closes
        an old ask: even if the row changed without cleanup, the old session's evidence
        cannot justify a short reminder in the new session */
        let mut hub = inner.lock().await;
        let mut row = hub.peers.remove("worker").unwrap();
        row.session_id = "s2".into();
        hub.peers.insert("worker".into(), row);
    }
    let row = shown_row(app, "worker", &cid).await;
    assert_eq!(row["shown"], false);
    assert_eq!(row["text"], "remember me");
}

#[tokio::test]
async fn replacing_a_pruned_session_closes_its_shown_ask() {
    let (app, inner, _state, cid) = shown_fixture().await;
    prune_shown_worker(&inner).await;
    let (status, _) = json_req(app.clone(), "POST", "/peers",
        json!({"peer_id":"worker", "name":"worker", "backend":"codex", "circle":"default", "session_id":"s2"})).await;
    assert_eq!(status, StatusCode::OK);
    {
        let hub = inner.lock().await;
        let ask = hub.asks.get(&cid).unwrap();
        assert!(!ask.open && ask.failed);
        assert!(hub.shown.is_empty());
    }
    let (_, fresh) = json_req(
        app.clone(),
        "POST",
        "/ask",
        json!({"from_peer":"boss", "to_peer":"worker", "text":"new"}),
    )
    .await;
    assert_eq!(
        shown_row(app, "worker", fresh["correlation_id"].as_str().unwrap()).await["shown"],
        false
    );
}

#[tokio::test]
async fn a_hand_ack_forgets_presentation_evidence() {
    let (app, inner, _state, cid) = shown_fixture().await;
    let (status, _) = json_req(
        app,
        "POST",
        "/ack",
        json!({"correlation_id": cid, "message": "done by hand"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let hub = inner.lock().await;
    assert_eq!(
        hub.asks.get(&cid).unwrap().closed_by.as_deref(),
        Some("hand")
    );
    assert!(!hub.shown.contains_key(&cid));
}

#[tokio::test]
async fn expiration_closes_and_forgets_a_shown_ask() {
    let (_app, inner, _state, cid) = shown_fixture().await;
    prune_shown_worker(&inner).await;
    let mut hub = inner.lock().await;
    hub.owed.get_mut("worker").unwrap().since = 1;
    assert!(refresh_peers(&mut hub).0);
    assert!(!hub.asks.get(&cid).unwrap().open);
    assert!(hub.shown.is_empty());
}

#[tokio::test]
async fn a_hub_restart_forgets_shown_but_keeps_the_open_ask() {
    let (_app, _inner, state, cid) = shown_fixture().await;
    let reopened = Hub::open(&state).unwrap();
    assert!(reopened.shown.is_empty());
    assert!(reopened.asks.get(&cid).unwrap().open);
    assert_eq!(reopened.peers.get("worker").unwrap().session_id, "s1");
}

/* a name that moves to another session starts with nothing held, carried or timed */
#[tokio::test]
async fn a_name_moved_to_another_session_holds_nothing() {
    let (app, inner, _state) = test_app_with_hub();
    register(app.clone(), "boss", "pi", "default").await;
    json_req(
        app.clone(),
        "POST",
        "/peers",
        json!({"name": "worker", "peer_id": "worker", "backend": "claude-code", "circle": "default", "session_id": "s1"}),
    )
    .await;
    let (_, ask) = json_req(
        app.clone(),
        "POST",
        "/ask",
        json!({"from_peer":"boss","to_peer":"worker","text":"q"}),
    )
    .await;
    let cid = ask["correlation_id"].as_str().unwrap().to_string();
    json_req(
        app.clone(),
        "POST",
        "/asks/shown",
        json!({"peer_id":"worker", "session_id":"s1", "correlation_ids":[cid]}),
    )
    .await;
    {
        let mut hub = inner.lock().await;
        hub.held_by_claude
            .entry("worker".into())
            .or_default()
            .insert("ask-x".into(), Instant::now());
        hub.live_since.insert("worker".into(), now_unix());
    }
    json_req(
        app.clone(),
        "POST",
        "/peers",
        json!({"name": "worker", "peer_id": "worker", "backend": "claude-code", "circle": "default", "session_id": "s2"}),
    )
    .await;
    let hub = inner.lock().await;
    assert!(!hub.held_by_claude.contains_key("worker"));
    assert!(!hub.shown.contains_key(&cid));
    assert!(!hub.asks.get(&cid).unwrap().open);
    assert!(!hub.live_since.contains_key("worker"));
}

/* the time an ask spends in transit starts at an attachment that finds asks owed: an empty
attachment starts nothing, a reconnect while asks are owed does not start it again, and it
goes once nothing asked is owed, whether the last ask went by a recv, a close or a detach */
#[tokio::test]
async fn transit_time_runs_only_while_asks_are_owed() {
    let (app, inner, _state) = test_app_with_hub();
    register(app.clone(), "boss", "pi", "default").await;
    {
        let mut hub = inner.lock().await;
        let _rx = recv_peer(&mut hub, "worker");
        hub.peers.get_mut("worker").unwrap().backend = "claude-code".into();
        hub.peers.get_mut("worker").unwrap().session_id = "s1".into();
        note_attach(&mut hub, "worker");
        assert!(
            !hub.live_since.contains_key("worker"),
            "an empty attachment starts nothing"
        );
    }
    let (_, ask) = json_req(
        app.clone(),
        "POST",
        "/ask",
        json!({"from_peer": "boss", "to_peer": "worker", "text": "q"}),
    )
    .await;
    let cid = ask["correlation_id"].as_str().unwrap().to_string();
    {
        let mut hub = inner.lock().await;
        note_attach(&mut hub, "worker");
        let first = hub.live_since["worker"];
        hub.live_since.insert("worker".into(), first - 100);
        note_attach(&mut hub, "worker");
        assert_eq!(
            hub.live_since["worker"],
            first - 100,
            "a reconnect while owing does not start it again"
        );
    }
    json_req(
        app.clone(),
        "POST",
        "/ack",
        json!({"correlation_id": cid, "message": "a", "from_peer": "worker"}),
    )
    .await;
    assert!(
        !inner.lock().await.live_since.contains_key("worker"),
        "the last ask closed by its ack"
    );
}

/* a reminder names an ask the session was already shown; the recipient brings its text back
with a look that does not wait, while an asker's look is what it always was. The look is a
read of the hub and nothing more: the ask stays open, its shown evidence, what a Claude Code
hook holds of it, the inbox record under a lease and the asker's watch are all exactly as they
were once it answered, while the peer's last_seen is the one thing that moved */
#[tokio::test]
async fn the_recipients_look_without_waiting_brings_the_asks_text_back() {
    let (app, inner, _state) = test_app_with_hub();
    register(app.clone(), "boss", "pi", "default").await;
    let (status, _) = json_req(
        app.clone(), "POST", "/peers",
        json!({"peer_id": "worker", "name": "worker", "backend": "pi", "circle": "default", "session_id": "s1"}),
    ).await;
    assert_eq!(status, StatusCode::OK);
    let (_, ask) = json_req(
        app.clone(),
        "POST",
        "/ask",
        json!({"from_peer": "boss", "to_peer": "worker", "text": "the question"}),
    )
    .await;
    let cid = ask["correlation_id"].as_str().unwrap().to_string();
    /* the ask is shown the way a reminder's recipient's is: the session reports it, and the
    product's own view agrees before any of the look is judged */
    let (_, told) = json_req(
        app.clone(),
        "POST",
        "/asks/shown",
        json!({"peer_id": "worker", "session_id": "s1", "correlation_ids": [cid.clone()]}),
    )
    .await;
    assert_eq!(
        told["accepted"],
        json!([cid.clone()]),
        "the look's ask is shown to the session: {told}"
    );
    let (_, pending) = json_req(
        app.clone(),
        "GET",
        "/asks/pending?peer_id=worker",
        json!({}),
    )
    .await;
    assert_eq!(pending["inbox"].as_array().unwrap().len(), 1);
    assert_eq!(pending["inbox"][0]["correlation_id"], cid);
    let lease = pending["lease"]
        .as_str()
        .expect("the hook takes the owed record");
    let (_, settled) = json_req(
        app.clone(),
        "POST",
        "/asks/pending/settle",
        json!({"peer_id": "worker", "lease": lease}),
    )
    .await;
    assert_eq!(settled["ok"], true);
    {
        let hub = inner.lock().await;
        assert!(
            ask_was_shown(&hub, "worker", &cid),
            "the product's own view says the ask is shown"
        );
        assert_eq!(
            hub.inbox.count("worker"),
            0,
            "the look starts with no records owed"
        );
    }
    let look = |caller: &str, timeout: u64| {
        let app = app.clone();
        let args = json!({"correlation_id": cid, "timeout_seconds": timeout, "from_peer": caller});
        async move { tool_json(&mcp_tool(app, "amesh_wait", args).await.1) }
    };
    let state = || async {
        let mut hub = inner.lock().await;
        (
            hub.asks.get(&cid).map(|a| (a.open, a.watch.clone())),
            hub.shown.get(&cid).cloned(),
            hub.held_by_claude.get("worker").cloned(),
            (
                hub.inbox.leased("worker", std::time::Instant::now()),
                hub.inbox.lease_end("worker", std::time::Instant::now()),
            ),
            hub.inbox
                .records("worker")
                .iter()
                .map(|record| record.event().clone())
                .collect::<Vec<Value>>(),
        )
    };
    /* shown and owed nothing: the look must add nothing to an empty queue, which is exactly
    where a requeue that happens to dedupe against what is already there would hide */
    let empty = state().await;
    let mine = look("worker", 0).await;
    assert_eq!(mine["text"], "the question", "{mine}");
    assert_eq!(mine["open"], true, "looking does not close it");
    assert_eq!(
        state().await,
        empty,
        "the look leaves the shown, empty-handed session exactly as it was"
    );
    /* the same ask unsettled in the inbox under a lease, held by a hook, and watched for its
    ack: none of that moves either */
    let record_id = "rec-look".to_string();
    let lease_id = "lease-look".to_string();
    {
        let mut hub = inner.lock().await;
        hub.inbox.enqueue("worker", [QueuedRecord::new(
            json!({"type": "ask", "id": record_id, "correlation_id": cid, "text": "the question"}), 1)]);
        let held_at = std::time::Instant::now();
        let lease_end = held_at + std::time::Duration::from_secs(600);
        hub.inbox
            .lease("worker", &lease_id, vec![record_id.clone()], lease_end);
        hub.held_by_claude
            .entry("worker".into())
            .or_default()
            .insert(cid.clone(), held_at);
        let watch = Watch {
            until: now_unix() + 60,
            sent: String::new(),
        };
        hub.asks.get_mut(&cid).unwrap().watch = Some(watch.clone());
        assert_eq!(hub.inbox.count("worker"), 1);
        assert_eq!(
            hub.inbox.leased("worker", held_at),
            HashSet::from([record_id])
        );
        assert_eq!(hub.inbox.lease_end("worker", held_at), Some(lease_end));
        assert_eq!(hub.held_by_claude["worker"].get(&cid), Some(&held_at));
        assert_eq!(hub.asks.get(&cid).unwrap().watch.as_ref(), Some(&watch));
        assert!(ask_was_shown(&hub, "worker", &cid));
    }
    let owed = state().await;
    let again = look("worker", 0).await;
    assert_eq!(again["text"], "the question", "{again}");
    assert_eq!(state().await, owed, "the look leaves the ask, its shown evidence, its held copy, its inbox record under lease and its watch untouched");
    assert!(
        look("boss", 0).await.get("text").is_none(),
        "the asker's look is unchanged"
    );
}

/* a hook that hands the last owed ask over and settles it stops the transit clock too, as a
recv, a close or a detach does */
#[tokio::test]
async fn a_hooks_settle_of_the_last_owed_ask_stops_the_transit_clock() {
    let (app, inner, _state) = test_app_with_hub();
    register(app.clone(), "boss", "pi", "default").await;
    let _rx = recv_peer(&mut *inner.lock().await, "worker");
    inner.lock().await.peers.get_mut("worker").unwrap().backend = "claude-code".into();
    json_req(
        app.clone(),
        "POST",
        "/ask",
        json!({"from_peer": "boss", "to_peer": "worker", "text": "q"}),
    )
    .await;
    {
        let mut hub = inner.lock().await;
        note_attach(&mut hub, "worker");
        assert!(
            hub.live_since.contains_key("worker"),
            "an attachment that finds the ask owed"
        );
        /* the connection goes while the ask is still owed, so the clock stays */
        hub.sockets.remove("worker");
        hub.recv_live.remove("worker");
    }
    let (_, read) = json_req(
        app.clone(),
        "GET",
        "/asks/pending?peer_id=worker",
        json!({}),
    )
    .await;
    let lease = read["lease"]
        .as_str()
        .expect("the hook takes the owed ask")
        .to_string();
    json_req(
        app.clone(),
        "POST",
        "/asks/pending/settle",
        json!({"peer_id": "worker", "lease": lease}),
    )
    .await;
    assert!(
        !inner.lock().await.live_since.contains_key("worker"),
        "nothing asked is owed any more"
    );
}

#[tokio::test]
async fn a_claude_pending_read_matches_any_unexpired_copy_but_not_shown_asks() {
    let (app, inner, _state) = test_app_with_hub();
    register(app.clone(), "boss", "pi", "default").await;
    let _claude = recv_peer(&mut *inner.lock().await, "worker");
    {
        let mut hub = inner.lock().await;
        let worker = hub.peers.get_mut("worker").unwrap();
        worker.backend = "claude-code".into();
        worker.session_id = "s1".into();
    }
    let mut ids = HashMap::new();
    for label in ["duplicate", "expired", "shown", "notify", "held"] {
        let (status, ask) = json_req(
            app.clone(),
            "POST",
            "/ask",
            json!({"from_peer":"boss","to_peer":"worker","text":label,"watch":false}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        ids.insert(label, ask["correlation_id"].as_str().unwrap().to_string());
    }
    {
        let mut hub = inner.lock().await;
        let now = now_unix();
        let old = now.saturating_sub(HELD_SECS + 60);
        hub.live_since.insert("worker".into(), old);
        let record = |kind, label, at| {
            QueuedRecord::new(json!({"type":kind,"correlation_id":ids[label]}), at)
        };
        hub.inbox.put(
            "worker",
            vec![
                record("ask", "duplicate", old),
                record("ask", "duplicate", now),
                record("ask", "expired", old),
                record("ask", "shown", now),
                record("notify", "notify", now),
            ],
        );
        hub.shown.insert(ids["shown"].clone(), "s1".into());
        hub.held_by_claude
            .entry("worker".into())
            .or_default()
            .insert(ids["held"].clone(), Instant::now());
        persist(&mut hub).unwrap();
    }
    let (status, body) = json_req(app, "GET", "/asks/pending?peer_id=worker", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    for (label, expected) in [
        ("duplicate", true),
        ("expired", false),
        ("shown", false),
        ("notify", false),
        ("held", true),
    ] {
        let row = body["asks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["correlation_id"] == ids[label])
            .unwrap();
        assert_eq!(row["in_transit"], expected, "{label}");
    }
    assert_eq!(body["inbox"], json!([]));
}
