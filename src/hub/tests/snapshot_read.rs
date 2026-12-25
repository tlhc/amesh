use super::*;
use crate::wire;

fn app() -> (App, TempState) {
    let path = temp_state("read");
    let app = App {
        inner: Arc::new(Shared::new(Hub::open(&path).unwrap())),
        token: None,
        state_path: path.to_path_buf(),
    };
    (app, path)
}

/* a read that waits for the lock its own test holds never ends, so the limit only has to
outlast a slow machine */
const STUCK: Duration = Duration::from_secs(30);

/* what a reader gets right now; a snapshot that waits for the hub lock fails here */
async fn view(app: &App, circle: Option<&str>) -> wire::SnapshotView {
    let query = SnapshotQuery {
        circle: circle.map(str::to_owned),
        detail: None,
        ask: None,
    };
    let read = snapshot(State(app.clone()), HeaderMap::new(), Query(query));
    let response = tokio::time::timeout(STUCK, read)
        .await
        .expect("the snapshot waited for the hub lock")
        .unwrap();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&body).unwrap()
}

fn ask(id: &str, text: &str) -> Ask {
    serde_json::from_value(json!({
        "correlation_id": id, "from_peer": "p", "to_peer": "p", "to_peer_id": "p",
        "from_circle": "c", "to_circle": "c", "text": text, "open": true, "reply": null,
        "opened_at": 1000
    }))
    .unwrap()
}

fn job(id: &str, ask: &str) -> Job {
    serde_json::from_value(json!({
        "job_id": id, "title": id, "prompt": "", "path": "", "backend": "",
        "assigned_peer": "p", "state": "running", "result_summary": null, "circle": "c",
        "ask_id": ask, "from_peer": "p", "dispatch": true
    }))
    .unwrap()
}

/* a hub with one codex peer, p, online in circle c */
async fn online() -> (App, TempState) {
    let (app, state) = app();
    app.inner.lock().await.peers.insert(
        "p".into(),
        serde_json::from_value(json!({
            "peer_id": "p", "name": "p", "path": "", "backend": "codex", "circle": "c",
            "status": "online", "description": "", "session_id": "s1", "last_seen": 99
        }))
        .unwrap(),
    );
    (app, state)
}

/* p's row as a reader sees it once the change has run under the lock and the lock is let go */
async fn after(app: &App, change: impl FnOnce(&mut Hub)) -> wire::PeerView {
    change(&mut *app.inner.lock().await);
    let seen = view(app, None).await;
    seen.roster
        .into_iter()
        .find(|peer| peer.peer_id == "p")
        .unwrap()
}

fn texts(view: &wire::SnapshotView) -> Vec<(&str, &str)> {
    view.asks
        .iter()
        .map(|ask| (ask.correlation_id.as_str(), ask.text.as_str()))
        .collect()
}

#[tokio::test]
async fn a_snapshot_does_not_wait_for_the_hub_lock() {
    let (app, _state) = app();
    let hub = app.inner.lock().await;
    let request = Request::builder()
        .uri("/snapshot")
        .body(Body::empty())
        .unwrap();
    let response = tokio::time::timeout(STUCK, router(app.clone()).oneshot(request)).await;
    assert!(
        response.is_ok_and(|response| response.unwrap().status() == StatusCode::OK),
        "the snapshot waited for the hub lock"
    );
    drop(hub);
}

#[tokio::test]
async fn a_snapshot_during_a_write_shows_the_state_before_it() {
    let (app, _state) = app();
    {
        let mut hub = app.inner.lock().await;
        hub.asks.insert("first".into(), ask("first", "as asked"));
        hub.asks.insert("last".into(), ask("last", "to go"));
    }
    let mut hub = app.inner.lock().await;
    hub.asks.insert("second".into(), ask("second", "new"));
    hub.asks.get_mut("first").unwrap().text = "rewritten".into();
    hub.asks.remove("last");
    assert_eq!(
        texts(&view(&app, None).await),
        [("first", "as asked"), ("last", "to go")],
        "a reader saw a write that is still under the lock"
    );
    drop(hub);
    assert_eq!(
        texts(&view(&app, None).await),
        [("first", "rewritten"), ("second", "new")],
        "a write is not in the snapshot that follows it"
    );
}

#[tokio::test]
async fn a_request_is_in_the_snapshot_that_follows_its_response() {
    let (app, _state) = app();
    for id in ["a", "b"] {
        register(router(app.clone()), id, "pi", "c").await;
    }
    let (status, opened) = json_req(
        router(app.clone()),
        "POST",
        "/ask",
        json!({"from_peer": "a", "to_peer": "b", "text": "hello", "watch": false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    let seen = view(&app, None).await;
    assert_eq!(
        texts(&seen),
        [(opened["correlation_id"].as_str().unwrap(), "hello")]
    );
    assert_eq!(seen.roster.len(), 2);
}

#[tokio::test]
async fn a_write_that_fails_leaves_the_snapshot_without_it() {
    let (app, _state) = app();
    for id in ["a", "b"] {
        register(router(app.clone()), id, "pi", "c").await;
    }
    app.inner.lock().await.db.execute_batch(
        "CREATE TEMP TRIGGER fail_write BEFORE INSERT ON asks BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;",
    ).unwrap();
    let (status, _) = json_req(
        router(app.clone()),
        "POST",
        "/ask",
        json!({"from_peer": "a", "to_peer": "b", "text": "lost", "watch": false}),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let seen = view(&app, None).await;
    assert!(
        seen.asks.is_empty(),
        "a write that failed is in the snapshot"
    );
    assert_eq!(seen.event_count, 0);
}

#[tokio::test]
async fn a_lock_that_changed_nothing_leaves_readers_the_facts_they_had() {
    let (app, _state) = app();
    let before = app.inner.facts();
    assert!(app.inner.lock().await.asks.is_empty());
    assert!(
        Arc::ptr_eq(&before, &app.inner.facts()),
        "a read under the lock replaced the facts"
    );
    app.inner
        .lock()
        .await
        .asks
        .insert("a".into(), ask("a", "text"));
    assert!(!Arc::ptr_eq(&before, &app.inner.facts()));
    assert!(before.asks.is_empty(), "facts a reader holds changed");
}

#[tokio::test]
async fn a_snapshot_reads_the_clock_when_it_is_asked() {
    let (app, _state) = online().await;
    app.inner
        .lock()
        .await
        .asks
        .insert("a".into(), ask("a", "text"));
    let facts = app.inner.facts();
    let query = SnapshotQuery {
        circle: None,
        detail: None,
        ask: None,
    };
    let at = |now| {
        let seen = derive::ReadModel::new(&*facts, now).snapshot(&query);
        (seen.captured_at, seen.asks[0].opened_just_now)
    };
    assert_eq!(at(1001), (1001, Some(true)));
    assert_eq!(at(1100), (1100, Some(false)), "the facts hold a clock");
    let asked = now_unix();
    assert!(view(&app, None).await.captured_at >= asked);
}

#[tokio::test]
async fn a_socket_is_in_the_snapshot_that_follows_it() {
    let (app, _state) = online().await;
    assert!(!after(&app, |_| ()).await.push);
    let link = |hub: &mut Hub| {
        hub.sockets
            .insert("p".into(), (7, mpsc::unbounded_channel().0));
    };
    assert!(after(&app, link).await.push);
    let unlink = |hub: &mut Hub| {
        hub.sockets.remove("p");
    };
    assert!(!after(&app, unlink).await.push);
}

#[tokio::test]
async fn an_acknowledging_link_is_in_the_snapshot_that_follows_it() {
    let (app, _state) = online().await;
    let live = |hub: &mut Hub| {
        hub.recv_live.insert("p".into());
    };
    assert!(after(&app, live).await.acks);
    let gone = |hub: &mut Hub| {
        hub.recv_live.remove("p");
    };
    assert!(!after(&app, gone).await.acks);
}

#[tokio::test]
async fn a_build_is_in_the_snapshot_that_follows_it() {
    let (app, _state) = online().await;
    let named = |hub: &mut Hub| {
        hub.sockets
            .insert("p".into(), (7, mpsc::unbounded_channel().0));
        hub.builds.insert("p".into(), "build-1".into());
    };
    assert_eq!(after(&app, named).await.build.as_deref(), Some("build-1"));
    let renamed = |hub: &mut Hub| {
        hub.builds.insert("p".into(), "build-2".into());
    };
    assert_eq!(after(&app, renamed).await.build.as_deref(), Some("build-2"));
}

#[tokio::test]
async fn an_unloaded_thread_is_in_the_snapshot_that_follows_it() {
    let (app, _state) = online().await;
    let unloaded = |hub: &mut Hub| {
        hub.sockets
            .insert("p".into(), (7, mpsc::unbounded_channel().0));
        hub.unloaded_threads.insert("p".into());
    };
    assert_eq!(
        after(&app, unloaded).await.delivery_issue,
        Some(wire::DeliveryIssue::CodexThreadNotLoaded)
    );
    let loaded = |hub: &mut Hub| {
        hub.unloaded_threads.remove("p");
    };
    assert_eq!(after(&app, loaded).await.delivery_issue, None);
}

#[tokio::test]
async fn an_activity_is_in_the_snapshot_that_follows_it() {
    let (app, _state) = online().await;
    let report = |state: &'static str| {
        move |hub: &mut Hub| {
            hub.activity.insert(
                "p".into(),
                Activity {
                    state: state.into(),
                    since: 80,
                    observed_at: 80,
                    source: "test".into(),
                    reason: None,
                },
            );
        }
    };
    let state = |row: wire::PeerView| row.activity.map(|activity| activity.state);
    assert_eq!(state(after(&app, |_| ()).await), None);
    assert_eq!(
        state(after(&app, report("work")).await).as_deref(),
        Some("work")
    );
    assert_eq!(
        state(after(&app, report("idle")).await).as_deref(),
        Some("idle")
    );
}

#[tokio::test]
async fn a_queue_and_what_awaits_confirmation_are_in_the_snapshot_that_follows_them() {
    let (app, _state) = online().await;
    let delivery = |row: wire::PeerView| {
        let delivery = row.delivery.unwrap();
        let stuck = delivery.stuck.map(|stuck| (stuck.count, stuck.since));
        (row.queued, delivery.awaiting_confirmation, stuck)
    };
    let queued = |hub: &mut Hub| {
        hub.sockets
            .insert("p".into(), (7, mpsc::unbounded_channel().0));
        let records =
            [("m1", 50), ("m2", 60)].map(|(id, at)| QueuedRecord::new(json!({"id": id}), at));
        hub.inbox.enqueue("p", records);
    };
    assert_eq!(delivery(after(&app, queued).await), (2, 0, Some((2, 50))));
    let awaiting = |hub: &mut Hub| {
        hub.awaiting_confirmation.insert(
            "p".into(),
            AwaitingConfirmation {
                generation: 7,
                session: "s1".into(),
                ids: Arc::new(HashSet::from(["m1".to_string()])),
            },
        );
    };
    assert_eq!(delivery(after(&app, awaiting).await), (2, 1, Some((1, 60))));
    /* a report belongs to the link it came over: a newer link does not carry it */
    let relinked = |hub: &mut Hub| {
        hub.sockets
            .insert("p".into(), (8, mpsc::unbounded_channel().0));
    };
    assert_eq!(delivery(after(&app, relinked).await), (2, 0, Some((2, 50))));
    let acknowledged = |hub: &mut Hub| {
        hub.inbox.acknowledge("p", "m1");
    };
    assert_eq!(
        delivery(after(&app, acknowledged).await),
        (1, 0, Some((1, 60)))
    );
}

#[tokio::test]
async fn the_event_count_follows_the_ring_when_it_is_pruned_too() {
    let (app, _state) = online().await;
    let counts = |app: App| async move {
        (
            view(&app, None).await.event_count,
            view(&app, Some("c")).await.event_count,
            view(&app, Some("elsewhere")).await.event_count,
        )
    };
    assert_eq!(counts(app.clone()).await, (0, 0, 0));
    push_event(
        &mut *app.inner.lock().await,
        json!({"type": "notify", "from_peer": "p", "to_peer": "p", "topic": "an ask that is gone"}),
    );
    assert_eq!(counts(app.clone()).await, (1, 1, 0));
    prune_events(&mut *app.inner.lock().await);
    assert_eq!(
        counts(app).await,
        (0, 0, 0),
        "an event the ring dropped is still counted"
    );
}

#[tokio::test]
async fn the_epoch_and_the_rows_are_in_the_snapshot_that_follows_them() {
    let (app, _state) = online().await;
    {
        let mut hub = app.inner.lock().await;
        hub.epoch = "an epoch".into();
        hub.asks.insert("a".into(), ask("a", "text"));
        hub.jobs.insert("j".into(), job("j", "a"));
    }
    let seen = view(&app, Some("c")).await;
    assert_eq!(seen.hub_epoch, "an epoch");
    assert_eq!(texts(&seen), [("a", "text")]);
    assert_eq!(seen.jobs[0].job_id, "j");
    assert_eq!(seen.jobs[0].worker.as_deref(), Some("p"));
    assert_eq!(seen.peers[0].running, Some(1));
    assert!(view(&app, Some("elsewhere")).await.jobs.is_empty());
}

/* a job and its ask go in under one lock, with a pause between them: a reader that saw the
hub between the two would list the ask as missing */
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readers_beside_a_writer_never_see_half_a_write() {
    let (app, _state) = online().await;
    let writes = 200;
    let writer = tokio::spawn({
        let app = app.clone();
        async move {
            for n in 0..writes {
                let mut hub = app.inner.lock().await;
                hub.jobs
                    .insert(format!("j{n}"), job(&format!("j{n}"), &format!("a{n}")));
                tokio::task::yield_now().await;
                hub.asks.insert(format!("a{n}"), ask(&format!("a{n}"), ""));
            }
        }
    });
    let readers: Vec<_> = (0..3)
        .map(|_| {
            let app = app.clone();
            tokio::spawn(async move {
                let mut seen = 0;
                while seen < writes {
                    let view = view(&app, None).await;
                    assert_eq!(view.missing.asks, Vec::<String>::new());
                    assert_eq!(view.jobs.len(), view.asks.len());
                    assert!(view.jobs.len() >= seen, "a reader went back in time");
                    seen = view.jobs.len();
                    tokio::task::yield_now().await;
                }
            })
        })
        .collect();
    writer.await.unwrap();
    for reader in readers {
        tokio::time::timeout(Duration::from_secs(30), reader)
            .await
            .expect("a reader never saw the last write")
            .unwrap();
    }
}

/* a runtime with one thread: a snapshot derived on that thread gives no other task a turn
until it is done */
#[tokio::test(flavor = "current_thread")]
async fn a_snapshot_being_derived_leaves_the_runtime_to_other_tasks() {
    let (app, _state) = online().await;
    {
        let mut hub = app.inner.lock().await;
        for n in 0..3000 {
            let id = format!("a{n}");
            hub.asks.insert(id.clone(), ask(&id, &"x".repeat(400)));
        }
    }
    let turns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let other = tokio::spawn({
        let turns = turns.clone();
        async move {
            loop {
                tokio::task::yield_now().await;
                turns.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
    });
    tokio::task::yield_now().await;
    let before = turns.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(view(&app, None).await.asks.len(), 3000);
    let during = turns.load(std::sync::atomic::Ordering::Relaxed) - before;
    other.abort();
    assert!(
        during > 0,
        "the snapshot was derived on the runtime's own thread"
    );
}

async fn read_http(app: &App, uri: &str) -> (StatusCode, Value) {
    tokio::time::timeout(
        STUCK,
        json_req(router(app.clone()), "GET", uri, Value::Null),
    )
    .await
    .unwrap_or_else(|_| panic!("{uri} waited for the hub lock"))
}

#[tokio::test]
async fn a_job_list_during_a_write_shows_the_state_before_it() {
    let (app, _state) = app();
    let first = job("first", "a");
    app.inner
        .lock()
        .await
        .jobs
        .insert("first".into(), first.clone());
    let mut hub = app.inner.lock().await;
    hub.jobs.get_mut("first").unwrap().title = "changed".into();
    hub.jobs.insert("second".into(), job("second", "b"));
    assert_eq!(
        read_http(&app, "/jobs").await,
        (StatusCode::OK, json!([first]))
    );
    let expected = json!(hub.jobs.values().cloned().collect::<Vec<_>>());
    drop(hub);
    assert_eq!(read_http(&app, "/jobs").await, (StatusCode::OK, expected));
}

#[tokio::test]
async fn a_job_detail_during_a_write_shows_the_state_before_it() {
    let (app, _state) = app();
    let first = job("first", "a");
    app.inner
        .lock()
        .await
        .jobs
        .insert("first".into(), first.clone());
    let mut hub = app.inner.lock().await;
    hub.jobs.get_mut("first").unwrap().prompt = "changed prompt".into();
    hub.jobs.insert("second".into(), job("second", "b"));
    assert_eq!(
        read_http(&app, "/jobs/first").await,
        (StatusCode::OK, json!(first))
    );
    assert_eq!(
        read_http(&app, "/jobs/second").await,
        (
            StatusCode::NOT_FOUND,
            json!({"error": "unknown job \"second\""})
        )
    );
    let expected = json!(hub.jobs["first"]);
    drop(hub);
    assert_eq!(
        read_http(&app, "/jobs/first").await,
        (StatusCode::OK, expected)
    );
    assert_eq!(
        read_http(&app, "/jobs/second").await,
        (StatusCode::OK, json!(job("second", "b")))
    );
}

#[tokio::test]
async fn events_during_a_write_show_the_state_before_it() {
    let (app, _state) = online().await;
    push_event(
        &mut *app.inner.lock().await,
        json!({"id": "first", "from_peer": "p"}),
    );
    let mut hub = app.inner.lock().await;
    let first = Value::clone(&hub.events[0]);
    push_event(&mut hub, json!({"id": "second", "from_peer": "p"}));
    let since = hub.event_seq;
    let uri = format!("/events?circle=c&since={since}");
    assert_eq!(
        read_http(&app, "/events?circle=c").await,
        (StatusCode::OK, json!([first]))
    );
    assert_eq!(
        read_http(&app, &uri).await,
        (StatusCode::OK, json!([first])),
        "a cursor from an unpublished write is outside the reader's range"
    );
    let expected = json!(hub
        .events
        .iter()
        .map(|event| Value::clone(event))
        .collect::<Vec<_>>());
    drop(hub);
    assert_eq!(
        read_http(&app, "/events?circle=c").await,
        (StatusCode::OK, expected)
    );
    assert_eq!(read_http(&app, &uri).await, (StatusCode::OK, json!([])));
}

#[tokio::test]
async fn a_peer_timeline_during_a_write_shows_the_state_before_it() {
    let (app, _state) = online().await;
    let first = ask("first", "old");
    {
        let mut hub = app.inner.lock().await;
        hub.asks.insert("first".into(), first.clone());
        push_event(&mut hub, json!({"id": "old", "type": "chat", "peer": "p"}));
    }
    let mut hub = app.inner.lock().await;
    let old = Value::clone(&hub.events[0]);
    hub.asks.get_mut("first").unwrap().text = "changed".into();
    push_event(&mut hub, json!({"id": "new", "type": "chat", "peer": "p"}));
    for uri in ["/peers/p/timeline", "/peers/p/transcript"] {
        assert_eq!(
            read_http(&app, uri).await,
            (
                StatusCode::OK,
                json!({"peer": "p", "events": [old], "asks": [first]})
            )
        );
    }
    let expected = json!({
        "peer": "p",
        "events": hub.events.iter().map(|event| Value::clone(event)).collect::<Vec<_>>(),
        "asks": [hub.asks["first"]]
    });
    drop(hub);
    for uri in ["/peers/p/timeline", "/peers/p/transcript"] {
        assert_eq!(
            read_http(&app, uri).await,
            (StatusCode::OK, expected.clone())
        );
    }
}

#[tokio::test]
async fn job_reads_follow_successful_responses_and_not_failed_writes() {
    let (app, _state) = app();
    let (status, opened) = json_req(
        router(app.clone()),
        "POST",
        "/jobs",
        json!({"title": "kept"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    let uri = format!("/jobs/{}", opened["job_id"].as_str().unwrap());
    assert_eq!(
        read_http(&app, "/jobs").await,
        (StatusCode::OK, json!([opened]))
    );
    assert_eq!(
        read_http(&app, &uri).await,
        (StatusCode::OK, opened.clone())
    );
    app.inner.lock().await.db.execute_batch(
        "CREATE TEMP TRIGGER fail_insert BEFORE INSERT ON jobs BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;
         CREATE TEMP TRIGGER fail_update BEFORE UPDATE ON jobs BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;",
    ).unwrap();
    let (status, _) = json_req(
        router(app.clone()),
        "POST",
        "/jobs",
        json!({"title": "lost"}),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        read_http(&app, "/jobs").await,
        (StatusCode::OK, json!([opened]))
    );
    assert_eq!(
        read_http(&app, &uri).await,
        (StatusCode::OK, opened.clone())
    );
    let (status, _) = json_req(
        router(app.clone()),
        "PATCH",
        &uri,
        json!({"state": "done", "result_summary": "lost"}),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        read_http(&app, "/jobs").await,
        (StatusCode::OK, json!([opened]))
    );
    assert_eq!(read_http(&app, &uri).await, (StatusCode::OK, opened));
}

#[tokio::test]
async fn event_and_timeline_reads_follow_successful_responses_and_not_failed_writes() {
    let (app, _state) = app();
    for id in ["a", "b"] {
        register(router(app.clone()), id, "pi", "c").await;
    }
    let (status, opened) = json_req(
        router(app.clone()),
        "POST",
        "/ask",
        json!({"from_peer": "a", "to_peer": "b", "text": "hello", "watch": false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    let (status, ask_events) = read_http(&app, "/events").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ask_events.as_array().unwrap().len(), 1);
    assert_eq!(ask_events[0]["correlation_id"], opened["correlation_id"]);
    let (status, before_chat) = read_http(&app, "/peers/a/timeline").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(before_chat["events"], json!([]));
    assert_eq!(before_chat["asks"].as_array().unwrap().len(), 1);
    assert_eq!(
        before_chat["asks"][0]["correlation_id"],
        opened["correlation_id"]
    );
    let (status, chat) = json_req(
        router(app.clone()),
        "POST",
        "/events/chat_delta",
        json!({"peer": "a", "role": "assistant", "text": "message"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{chat}");
    let (status, events) = read_http(&app, "/events").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(events.as_array().unwrap().len(), 2);
    assert_eq!(events[0], ask_events[0]);
    assert_eq!(events[1]["id"], chat["id"]);
    let (status, timeline) = read_http(&app, "/peers/a/timeline").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(timeline["events"], json!([events[1]]));
    assert_eq!(timeline["asks"], before_chat["asks"]);
    app.inner.lock().await.db.execute_batch(
        "CREATE TEMP TRIGGER fail_write BEFORE INSERT ON asks BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;",
    ).unwrap();
    let (status, _) = json_req(
        router(app.clone()),
        "POST",
        "/ask",
        json!({"from_peer": "a", "to_peer": "b", "text": "lost", "watch": false}),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(read_http(&app, "/events").await, (StatusCode::OK, events));
    assert_eq!(
        read_http(&app, "/peers/a/timeline").await,
        (StatusCode::OK, timeline)
    );
}
