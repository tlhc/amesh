use super::*;

#[tokio::test]
async fn schedule_queue_timestamp_starts_after_lock_wait() {
    use std::future::Future;
    use std::task::{Context, Waker};

    let path = temp_state("schedule-queue-time");
    let mut hub = Hub::open(&path).unwrap();
    let _rx = recv_peer(&mut hub, "worker");
    hub.schedules.insert(
        "s1".into(),
        Schedule {
            schedule_id: "s1".into(),
            from_peer: "boss".into(),
            to_peer: "worker".into(),
            text: "wake".into(),
            kind: "notify".into(),
            fire_at: 0,
            every_seconds: Some(60),
            circle: "default".into(),
        },
    );
    let app = App {
        inner: Arc::new(Shared::new(hub)),
        token: None,
        state_path: path.to_path_buf(),
    };
    let held = app.inner.lock().await;
    let mut tick = Box::pin(tick_schedules(&app));
    let mut contender = Box::pin(app.inner.lock());
    let mut context = Context::from_waker(Waker::noop());
    assert!(tick.as_mut().poll(&mut context).is_pending());
    assert!(contender.as_mut().poll(&mut context).is_pending());
    drop(held);
    let cutoff_start = now_unix();
    assert!(tick.as_mut().poll(&mut context).is_pending());
    let held = contender.await;
    let cutoff_end = now_unix();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let released_at = now_unix();
    assert!(released_at.saturating_sub(cutoff_end) >= 2);
    drop(held);
    tick.await;

    let hub = app.inner.lock().await;
    let queued = hub.inbox.records("worker");
    assert_eq!(queued.len(), 1);
    assert!(queued[0].queued_at() >= released_at);
    assert_eq!(hub.inbox.stuck("worker", released_at), None);
    assert!((cutoff_start + 60..=cutoff_end + 60).contains(&hub.schedules["s1"].fire_at));
}

#[test]
fn reopen_preserves_queue_time() {
    let path = temp_state("a2-reopen");
    let mut hub = Hub::open_at(&path, 100).unwrap();
    let _rx = recv_peer(&mut hub, "w");
    queue_inbox(&mut hub, "w", [json!({"type": "notify", "id": "one"})], 100);
    persist(&mut hub).unwrap();
    let expected = hub.inbox.clone();
    drop(hub);
    let hub = Hub::open_at(&path, 500).unwrap();
    assert_eq!(hub.inbox, expected);
    assert_eq!(hub.inbox.stuck("w", 500), Some((1, 100)));
}

#[test]
fn negative_stamp_reads_as_zero() {
    let path = temp_state("a2-negative");
    let mut hub = Hub::open_at(&path, 100).unwrap();
    let _rx = recv_peer(&mut hub, "w");
    queue_inbox(&mut hub, "w", [json!({"type": "notify", "id": "one"})], 100);
    persist(&mut hub).unwrap();
    hub.db
        .execute("UPDATE inbox SET queued_at = -1", [])
        .unwrap();
    drop(hub);
    let hub = Hub::open_at(&path, 200).unwrap();
    assert_eq!(hub.inbox.stuck("w", 200), Some((1, 0)));
}

fn sched_row(id: &str, fire_at: u64, every_seconds: Option<u64>) -> Schedule {
    Schedule {
        schedule_id: id.into(),
        from_peer: "boss".into(),
        to_peer: "w".into(),
        text: "wake".into(),
        kind: "notify".into(),
        fire_at,
        every_seconds,
        circle: "default".into(),
    }
}

#[test]
fn negative_schedule_fire_at_reads_as_zero() {
    let path = temp_state("sched-neg-fire");
    let mut hub = Hub::open_at(&path, 100).unwrap();
    hub.schedules
        .insert("s-past".into(), sched_row("s-past", 50, None));
    persist(&mut hub).unwrap();
    hub.db
        .execute(
            "UPDATE schedules SET fire_at = -1 WHERE schedule_id = 's-past'",
            [],
        )
        .unwrap();
    drop(hub);
    let hub = Hub::open_at(&path, 200).unwrap();
    assert_eq!(hub.schedules["s-past"].fire_at, 0);
}

#[test]
fn negative_schedule_every_seconds_drops_the_row() {
    let path = temp_state("sched-neg-every");
    let mut hub = Hub::open_at(&path, 100).unwrap();
    hub.schedules
        .insert("s-loop".into(), sched_row("s-loop", 100, Some(60)));
    persist(&mut hub).unwrap();
    hub.db
        .execute(
            "UPDATE schedules SET every_seconds = -5 WHERE schedule_id = 's-loop'",
            [],
        )
        .unwrap();
    drop(hub);
    let hub = Hub::open_at(&path, 200).unwrap();
    assert!(
        !hub.schedules.contains_key("s-loop"),
        "negative every_seconds must drop the row, got {:?}",
        hub.schedules.get("s-loop").map(|s| s.every_seconds)
    );
}

#[test]
fn zero_schedule_every_seconds_still_loads() {
    let path = temp_state("sched-zero-every");
    let mut hub = Hub::open_at(&path, 100).unwrap();
    hub.schedules
        .insert("s-zero".into(), sched_row("s-zero", 100, Some(0)));
    persist(&mut hub).unwrap();
    drop(hub);
    let hub = Hub::open_at(&path, 200).unwrap();
    assert_eq!(hub.schedules["s-zero"].every_seconds, Some(0));
}

#[test]
fn legacy_schema_backfills_once() {
    let path = temp_state("a2-legacy");
    let db = Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE inbox(peer_id TEXT, seq INTEGER, payload TEXT); INSERT INTO inbox VALUES ('w', 0, '{}');").unwrap();
    drop(db);
    let hub = Hub::open_at(&path, 777).unwrap();
    let stamp: i64 = hub
        .db
        .query_row("SELECT queued_at FROM inbox", [], |r| r.get(0))
        .unwrap();
    assert_eq!(stamp, 777);
    drop(hub);
    let hub = Hub::open_at(&path, 900).unwrap();
    let stamp: i64 = hub
        .db
        .query_row("SELECT queued_at FROM inbox", [], |r| r.get(0))
        .unwrap();
    assert_eq!(stamp, 777);
    hub.db
        .execute_batch("INSERT INTO inbox VALUES ('w', 1, '{}', NULL), ('w', 2, '{}', 0);")
        .unwrap();
    drop(hub);
    let hub = Hub::open_at(&path, 1000).unwrap();
    let mut stmt = hub
        .db
        .prepare("SELECT queued_at FROM inbox ORDER BY seq")
        .unwrap();
    let stamps = stmt
        .query_map([], |r| r.get::<_, i64>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(stamps, vec![777, 1000, 0]);
}

#[test]
fn payload_stays_raw_with_independent_time() {
    let path = temp_state("a2-payload");
    let mut hub = Hub::open_at(&path, 100).unwrap();
    let _rx = recv_peer(&mut hub, "w");
    let event = json!({"event": 1, "queued_at": 5, "type": "notify"});
    hub.inbox
        .put("w", vec![QueuedRecord::new(event.clone(), 100)]);
    persist(&mut hub).unwrap();
    let (payload, stamp): (String, i64) = hub
        .db
        .query_row("SELECT payload, queued_at FROM inbox", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(payload, event.to_string());
    assert_eq!(serde_json::from_str::<Value>(&payload).unwrap(), event);
    assert_eq!(stamp, 100);
    drop(hub);
    let hub = Hub::open_at(&path, 500).unwrap();
    assert_eq!(hub.inbox.records("w"), &[QueuedRecord::new(event, 100)]);
}

#[test]
fn json_import_stamps_import_instant() {
    let path = temp_state("a2-json");
    let event = json!({"event": 1, "queued_at": 5, "type": "notify"});
    fs::write(path.with_extension("json"), json!({
        "peers": {"w": {"peer_id": "w", "name": "w", "path": "/tmp", "backend": "pi", "circle": "default", "status": "online", "description": "", "session_id": "", "last_seen": 0}},
        "asks": {}, "jobs": {}, "schedules": {}, "inbox": {"w": [event.clone()]}
    }).to_string()).unwrap();
    let hub = Hub::open_at(&path, 333).unwrap();
    assert_eq!(
        hub.inbox.records("w"),
        &[QueuedRecord::new(event.clone(), 333)]
    );
    drop(hub);
    let hub = Hub::open_at(&path, 900).unwrap();
    assert_eq!(hub.inbox.records("w"), &[QueuedRecord::new(event, 333)]);
}

#[test]
fn failed_persist_restores_exact_queue_times() {
    let path = temp_state("a2-rollback");
    let mut hub = Hub::open_at(&path, 100).unwrap();
    let _rx = recv_peer(&mut hub, "w");
    hub.inbox.put(
        "w",
        vec![
            QueuedRecord::new(json!({"id": "first"}), 100),
            QueuedRecord::new(json!({"id": "second"}), 70),
        ],
    );
    persist(&mut hub).unwrap();
    let expected = hub.inbox.clone();
    hub.inbox.take("w");
    hub.inbox
        .put("w", vec![QueuedRecord::new(json!({"id": "new"}), 500)]);
    hub.db.execute_batch("PRAGMA query_only = ON").unwrap();
    assert!(persist_ok(&mut hub).is_err());
    assert_eq!(hub.inbox, expected);
}

#[test]
fn migration_failure_rolls_back_column_and_rows() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE inbox(peer_id TEXT, seq INTEGER, payload TEXT); INSERT INTO inbox VALUES ('w', 0, '{}'); CREATE TRIGGER fail_backfill BEFORE UPDATE ON inbox BEGIN SELECT RAISE(ABORT, 'a2 backfill failure'); END;").unwrap();
    let error = migrate_inbox_queued_at(&db, 777).unwrap_err();
    assert!(error.contains("a2 backfill failure"), "{error}");
    let columns: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('inbox') WHERE name = 'queued_at'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(columns, 0);
    let row: (String, i64, String) = db
        .query_row("SELECT peer_id, seq, payload FROM inbox", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!(row, ("w".into(), 0, "{}".into()));
    db.execute_batch("DROP TRIGGER fail_backfill").unwrap();
    migrate_inbox_queued_at(&db, 777).unwrap();
    let stamp: i64 = db
        .query_row("SELECT queued_at FROM inbox", [], |r| r.get(0))
        .unwrap();
    assert_eq!(stamp, 777);
}

#[test]
fn legacy_send_failure_first_time() {
    let (mut hub, _path) = undelivered_hub();
    let (tx, rx) = mpsc::unbounded_channel();
    hub.sockets.insert("worker".into(), (1, tx));
    drop(rx);
    persist_then_deliver(&mut hub, "worker", json!({"type":"notify"}), 17).unwrap();
    let held = &hub.inbox.records("worker")[0];
    assert_eq!(held.queued_at(), 17);
    assert!(held.event().get("id").is_none());
}

#[test]
fn dropped_link_return_time() {
    let (mut hub, _path) = undelivered_hub();
    let record = QueuedRecord::new(json!({"type":"notify"}), 17);
    assert!(return_undelivered(
        &mut hub,
        "worker",
        vec![Outbound::Record(record.clone())]
    ));
    assert_eq!(hub.inbox.records("worker"), &[record]);
}

#[test]
fn successor_second_failure_time() {
    let (mut hub, _path) = undelivered_hub();
    let (tx, mut rx) = mpsc::unbounded_channel();
    hub.sockets.insert("worker".into(), (2, tx));
    let record = QueuedRecord::new(json!({"type":"notify"}), 17);
    assert!(!return_undelivered(
        &mut hub,
        "worker",
        vec![Outbound::Record(record.clone())]
    ));
    let forwarded = rx.try_recv().unwrap();
    drop(rx);
    assert!(return_undelivered(&mut hub, "worker", vec![forwarded]));
    assert_eq!(hub.inbox.records("worker"), &[record]);
}

#[test]
fn recv_copy_time_equals_original() {
    let (mut hub, _path) = undelivered_hub();
    let (tx, mut rx) = mpsc::unbounded_channel();
    hub.sockets.insert("worker".into(), (1, tx));
    hub.recv_live.insert("worker".into());
    hub.recv_known.insert("worker".into());
    persist_then_deliver(&mut hub, "worker", json!({"type":"notify"}), 17).unwrap();
    let Outbound::Copy(copy) = rx.try_recv().unwrap() else {
        panic!("record expected")
    };
    assert_eq!(&copy, &hub.inbox.records("worker")[0]);
    assert_eq!(copy.queued_at(), 17);
    assert!(copy.event()["id"].as_str().is_some());
}

#[tokio::test]
async fn pending_failure_restores_exact_image() {
    let (mut hub, path) = undelivered_hub();
    hub.inbox.put(
        "worker",
        vec![
            QueuedRecord::new(json!({"type":"ask", "correlation_id":"stale"}), 11),
            QueuedRecord::new(json!({"type":"notify", "id":"valid"}), 17),
        ],
    );
    persist(&mut hub).unwrap();
    let expected = hub.inbox.clone();
    hub.db.execute_batch("PRAGMA query_only = ON").unwrap();
    let app = App {
        inner: Arc::new(Shared::new(hub)),
        token: None,
        state_path: path.to_path_buf(),
    };
    assert!(pending_asks(
        State(app.clone()),
        HeaderMap::new(),
        Query(PendingQuery {
            peer_id: Some("worker".into()),
            presentation_session: None,
        })
    )
    .await
    .is_err());
    assert_eq!(app.inner.lock().await.inbox, expected);
}

#[tokio::test]
async fn recovery_write_failure_keeps_inflight_memory() {
    let (mut hub, path) = undelivered_hub();
    persist(&mut hub).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    hub.sockets.insert("worker".into(), (1, tx));
    hub.db.execute_batch("PRAGMA query_only = ON").unwrap();
    let record = QueuedRecord::new(json!({"type":"notify"}), 17);
    let app = App {
        inner: Arc::new(Shared::new(hub)),
        token: None,
        state_path: path.to_path_buf(),
    };
    close_connection(
        &app,
        "worker",
        1,
        false,
        rx,
        vec![Outbound::Record(record.clone())],
    )
    .await;
    assert_eq!(app.inner.lock().await.inbox.records("worker"), &[record]);
}

#[test]
fn transfer_duplicate_keeps_earliest_time() {
    let mut inbox = Inbox::default();
    let payload = json!({"id":"same", "message":"target"});
    inbox.put(
        "target",
        vec![
            QueuedRecord::new(payload.clone(), 90),
            QueuedRecord::new(payload.clone(), 100),
        ],
    );
    inbox.put(
        "old",
        vec![QueuedRecord::new(json!({"id":"same", "message":"old"}), 17)],
    );
    inbox.transfer_owed("old", "target");
    assert_eq!(
        inbox.records("target"),
        &[
            QueuedRecord::new(payload.clone(), 17),
            QueuedRecord::new(payload, 17)
        ]
    );
}

#[tokio::test]
async fn register_copy_uses_merged_time() {
    let (mut hub, path) = undelivered_hub();
    let (tx, mut rx) = mpsc::unbounded_channel();
    hub.sockets.insert("worker".into(), (1, tx));
    hub.recv_live.insert("worker".into());
    for id in ["worker", "old"] {
        hub.owed.insert(
            id.into(),
            Owed {
                owner: "session".into(),
                since: now_unix(),
            },
        );
    }
    let event = json!({"id":"same", "type":"notify"});
    hub.inbox
        .put("worker", vec![QueuedRecord::new(event.clone(), 90)]);
    hub.inbox.put("old", vec![QueuedRecord::new(event, 17)]);
    persist(&mut hub).unwrap();
    let app = App {
        inner: Arc::new(Shared::new(hub)),
        token: None,
        state_path: path.to_path_buf(),
    };
    let (status, _) = json_req(router(app.clone()), "POST", "/peers", json!({"peer_id":"worker", "name":"worker", "backend":"pi", "path":"/tmp", "session_id":"session"})).await;
    assert_eq!(status, StatusCode::OK);
    let copy = loop {
        if let Outbound::Replay(record) = rx.try_recv().unwrap() {
            break record;
        }
    };
    assert_eq!(copy.queued_at(), 17);
    assert_eq!(app.inner.lock().await.inbox.records("worker"), &[copy]);
}

fn write_legacy_job(path: &Path, id: &str) {
    let job = json!({"job_id":id,"title":"old","prompt":"","path":"","backend":"",
                     "assigned_peer":null,"state":"queued","result_summary":null});
    let disk = json!({"peers":{},"asks":{},"jobs":{(id):job},"schedules":{},"inbox":{}});
    fs::write(path.with_extension("json"), disk.to_string()).unwrap();
}

#[test]
fn legacy_json_is_imported_once_even_after_all_live_rows_are_gone() {
    let path = temp_state("legacy-once");
    write_legacy_job(&path, "old");
    let mut hub = Hub::open_at(&path, 100).unwrap();
    assert!(hub.jobs.contains_key("old"), "first-time import");
    hub.jobs.clear();
    persist(&mut hub).unwrap();
    hub.db.execute("DELETE FROM job_history", []).unwrap();
    drop(hub);
    let hub = Hub::open_at(&path, 200).unwrap();
    assert!(hub.jobs.is_empty(), "the old JSON must not reappear");
    assert!(
        path.with_extension("json").is_file(),
        "keep the migration source"
    );
}

#[test]
fn legacy_json_beside_an_existing_database_keeps_its_jobs_without_peers() {
    let path = temp_state("legacy-existing");
    let db = open_db(&path, 100).unwrap();
    db.execute(
        "INSERT INTO jobs(job_id,title,prompt,path,backend,state)
                VALUES ('live','New task','','','','queued')",
        [],
    )
    .unwrap();
    drop(db);
    write_legacy_job(&path, "old");
    let hub = Hub::open_at(&path, 200).unwrap();
    assert!(hub.peers.is_empty());
    assert!(
        hub.jobs.contains_key("live"),
        "existing SQLite job survives"
    );
    assert!(!hub.jobs.contains_key("old"), "ignore the old JSON");
}

fn recv_rows(hub: &Hub, id: &str) -> i64 {
    hub.db
        .query_row(
            "SELECT COUNT(*) FROM recv_peers WHERE peer_id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn a_proven_live_readers_pending_read_writes_nothing() {
    let (app, hub, _path) = test_app_with_hub();
    let _rx = recv_peer(&mut *hub.lock().await, "w");
    let (status, _) = json_req(
        app.clone(),
        "POST",
        "/peers",
        json!({"name": "boss", "peer_id": "boss", "backend": "pi", "circle": "default"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, ask) = json_req(
        app.clone(),
        "POST",
        "/ask",
        json!({"from_peer": "boss", "to_peer": "w", "text": "q"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ask}");
    let held = hub.lock().await;
    held.db.execute_batch("PRAGMA query_only = ON").unwrap();
    let before = *held.changes.borrow();
    drop(held);
    let (status, read) = json_req(app, "GET", "/asks/pending?peer_id=w", json!({})).await;
    assert_eq!(status, StatusCode::OK, "the read needs no write: {read}");
    assert_eq!(read["asks"][0]["correlation_id"], ask["correlation_id"]);
    assert_eq!(read["inbox"], json!([]));
    assert_eq!(read["lease"], Value::Null);
    let hub = hub.lock().await;
    assert_eq!(
        *hub.changes.borrow(),
        before,
        "a read that changes nothing wakes no waiter"
    );
    assert_eq!(hub.inbox.count("w"), 1, "the socket copy stays owed");
}

#[tokio::test]
async fn a_live_reader_with_an_unproven_backlog_still_writes_its_read() {
    let (app, hub, _path) = test_app_with_hub();
    let _rx = {
        let mut hub = hub.lock().await;
        let rx = recv_peer(&mut hub, "w");
        hub.owed.insert(
            "w".into(),
            Owed {
                since: now_unix(),
                owner: "A".into(),
            },
        );
        persist(&mut hub).unwrap();
        hub.db.execute_batch("PRAGMA query_only = ON").unwrap();
        rx
    };
    let (status, _) = json_req(app, "GET", "/asks/pending?peer_id=w", json!({})).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn a_failed_write_makes_a_live_readers_pending_read_repair_the_disk() {
    let (app, hub, path) = test_app_with_hub();
    let _rx = {
        let mut hub = hub.lock().await;
        let rx = recv_peer(&mut hub, "w");
        /* the row predates this connection's promise to acknowledge; a rollback puts the live
        receiver back into memory only */
        hub.recv_known.remove("w");
        persist(&mut hub).unwrap();
        hub.recv_known.insert("w".into());
        hub.db.execute_batch("PRAGMA query_only = ON").unwrap();
        assert!(persist_ok(&mut hub).is_err());
        assert!(hub.recv_known.contains("w"));
        assert_eq!(recv_rows(&hub, "w"), 0);
        rx
    };
    for attempt in 1..=2 {
        let (status, _) = json_req(app.clone(), "GET", "/asks/pending?peer_id=w", json!({})).await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "read {attempt} retries the write"
        );
    }
    let held = hub.lock().await;
    held.db.execute_batch("PRAGMA query_only = OFF").unwrap();
    let before = *held.changes.borrow();
    drop(held);
    let (status, _) = json_req(app.clone(), "GET", "/asks/pending?peer_id=w", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(*hub.lock().await.changes.borrow(), before + 1);
    assert_eq!(recv_rows(&*hub.lock().await, "w"), 1);
    let (status, _) = json_req(app, "GET", "/asks/pending?peer_id=w", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        *hub.lock().await.changes.borrow(),
        before + 1,
        "once the disk is repaired the read needs no write"
    );
    assert!(Hub::open(&path).unwrap().recv_known.contains("w"));
}

#[tokio::test]
async fn a_failed_close_keeps_its_record_until_a_live_readers_read_writes_it() {
    let (mut hub, path) = undelivered_hub();
    let _rx = recv_peer(&mut hub, "w");
    persist(&mut hub).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    hub.sockets.insert("worker".into(), (1, tx));
    hub.db.execute_batch("PRAGMA query_only = ON").unwrap();
    let record = QueuedRecord::new(json!({"type":"notify"}), 17);
    let state = App {
        inner: Arc::new(Shared::new(hub)),
        token: None,
        state_path: path.to_path_buf(),
    };
    close_connection(
        &state,
        "worker",
        1,
        false,
        rx,
        vec![Outbound::Record(record.clone())],
    )
    .await;
    assert!(state.inner.lock().await.unwritten.is_some());
    let app = router(state.clone());
    for attempt in 1..=2 {
        let (status, _) = json_req(app.clone(), "GET", "/asks/pending?peer_id=w", json!({})).await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "read {attempt} retries the unwritten change"
        );
        assert_eq!(
            state.inner.lock().await.inbox.records("worker"),
            std::slice::from_ref(&record)
        );
    }
    state
        .inner
        .lock()
        .await
        .db
        .execute_batch("PRAGMA query_only = OFF")
        .unwrap();
    let (status, _) = json_req(app, "GET", "/asks/pending?peer_id=w", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(state.inner.lock().await.unwritten.is_none());
    assert_eq!(Hub::open(&path).unwrap().inbox.records("worker"), &[record]);
}

#[test]
fn failed_snapshot_write_preserves_observed_liveness_for_the_same_session() {
    let path = temp_state("rollback-liveness");
    let mut hub = Hub::open(&path).unwrap();
    let _w = recv_peer(&mut hub, "same");
    let _old = recv_peer(&mut hub, "rebound");
    for peer in hub.peers.values_mut() {
        peer.session_id = "old".into();
        peer.last_seen = 100;
    }
    persist(&mut hub).unwrap();
    hub.peers.get_mut("same").unwrap().last_seen = 120;
    let rebound = hub.peers.get_mut("rebound").unwrap();
    rebound.session_id = "new".into();
    rebound.last_seen = 130;
    hub.db.execute_batch("PRAGMA query_only = ON").unwrap();
    assert!(persist_ok(&mut hub).is_err());
    assert_eq!(hub.peers["same"].last_seen, 120);
    assert_eq!(hub.peers["rebound"].session_id, "old");
    assert_eq!(hub.peers["rebound"].last_seen, 100);
}

#[tokio::test]
async fn a_failed_session_bind_keeps_the_previous_heartbeat_and_backlog() {
    for session in ["", "session-before"] {
        let (app, state, _path) = test_app_with_hub();
        register(app.clone(), "worker", "pi", "default").await;
        let fresh = now_unix();
        {
            let mut hub = state.lock().await;
            let peer = hub.peers.get_mut("worker").unwrap();
            peer.session_id = session.into();
            peer.last_seen = fresh - 600;
            queue_inbox(
                &mut hub,
                "worker",
                [json!({"id":"evt-owed","type":"notify"})],
                17,
            );
            persist(&mut hub).unwrap();
            hub.peers.get_mut("worker").unwrap().last_seen = fresh;
            set_activity(
                &mut hub,
                "worker",
                &ActivityReport {
                    state: "work".into(),
                    source: None,
                    reason: None,
                    check: false,
                    ends_wait: false,
                },
                fresh,
            );
            hub.db.execute_batch("PRAGMA query_only = ON").unwrap();
        }
        let (status, body) = json_req(
            app,
            "POST",
            "/peers",
            json!({
                "peer_id":"worker", "name":"worker", "backend":"pi",
                "circle":"default", "session_id":"session-after"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        let mut hub = state.lock().await;
        assert_eq!(hub.peers["worker"].session_id, session);
        assert_eq!(hub.activity["worker"].state, "work");
        assert!(
            hub.peers["worker"].last_seen >= fresh,
            "the rollback lost a prior heartbeat"
        );
        refresh_peers(&mut hub);
        assert_eq!(hub.inbox.records("worker")[0].event()["id"], "evt-owed");
    }
}

/* The writer waits in SQLite on the only async worker. A separate caller releases the
write lock, so SQLite and health can finish even when this regression is present. */
fn check_waiting_write_leaves_the_runtime_free(route: &'static str) {
    use std::sync::{mpsc as gate, Mutex as GateLock};

    type BusyGate = (gate::SyncSender<()>, gate::Receiver<()>);
    static BUSY_GATE: GateLock<Option<BusyGate>> = GateLock::new(None);
    static SERIAL: GateLock<()> = GateLock::new(());

    fn wait_once(_count: i32) -> bool {
        let Some((arrived, resume)) = BUSY_GATE.lock().unwrap().take() else {
            return false;
        };
        arrived.send(()).is_ok() && resume.recv_timeout(Duration::from_secs(5)).is_ok()
    }

    let serial = SERIAL.lock().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (app, state, path) = test_app_with_hub();
    let _worker = runtime.block_on(async {
        let mut hub = state.lock().await;
        let rx = recv_peer(&mut hub, "worker");
        persist(&mut hub).unwrap();
        hub.db.busy_handler(Some(wait_once)).unwrap();
        rx
    });
    let other = Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();

    let (at_tx, at_rx) = gate::sync_channel(1);
    let (resume_tx, resume_rx) = gate::channel();
    *BUSY_GATE.lock().unwrap() = Some((at_tx, resume_rx));
    let body = if route == "/peers" {
        json!({"peer_id": "second", "name": "second", "backend": "pi"})
    } else {
        json!({"to_peer": "worker", "message": "wait in sqlite"})
    };
    let writer = runtime.spawn(json_req(app.clone(), "POST", route, body));
    let waiting = at_rx.recv_timeout(Duration::from_secs(2));
    let (health_tx, health_rx) = gate::sync_channel(1);
    let reader = runtime.spawn(async move {
        let (status, _) = json_req(app, "GET", "/health", Value::Null).await;
        let _ = health_tx.send(status);
    });
    let before_release = health_rx.recv_timeout(Duration::from_secs(2));
    other.execute_batch("ROLLBACK").unwrap();
    let _ = resume_tx.send(());
    let (status, body) = runtime.block_on(writer).unwrap();
    runtime.block_on(reader).unwrap();
    drop(serial);

    assert!(
        waiting.is_ok(),
        "{route} never reached SQLite's busy handler"
    );
    assert_eq!(status, StatusCode::OK, "{route}: {body}");
    assert_eq!(
        before_release,
        Ok(StatusCode::OK),
        "/health must be served while {route} waits in SQLite"
    );
}

#[test]
fn waiting_to_register_leaves_the_runtime_free_to_serve_health() {
    check_waiting_write_leaves_the_runtime_free("/peers");
}

#[test]
fn waiting_to_notify_leaves_the_runtime_free_to_serve_health() {
    check_waiting_write_leaves_the_runtime_free("/notify");
}

#[test]
fn legacy_schema_rows_and_queue_times_are_migrated() {
    let path = temp_state("legacy-all-columns");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE peers (peer_id TEXT PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL,
         backend TEXT NOT NULL, circle TEXT NOT NULL, status TEXT NOT NULL, description TEXT NOT NULL);
         CREATE TABLE asks (correlation_id TEXT PRIMARY KEY, from_peer TEXT NOT NULL, to_peer TEXT NOT NULL,
         to_peer_id TEXT NOT NULL, text TEXT NOT NULL, open INTEGER NOT NULL, reply TEXT);
         CREATE TABLE jobs (job_id TEXT PRIMARY KEY, title TEXT NOT NULL, prompt TEXT NOT NULL,
         path TEXT NOT NULL, backend TEXT NOT NULL, assigned_peer TEXT, state TEXT NOT NULL, result_summary TEXT);
         CREATE TABLE schedules (schedule_id TEXT PRIMARY KEY, from_peer TEXT NOT NULL, to_peer TEXT NOT NULL,
         text TEXT NOT NULL, kind TEXT NOT NULL, fire_at INTEGER NOT NULL, every_seconds INTEGER);
         CREATE TABLE inbox (peer_id TEXT NOT NULL, seq INTEGER NOT NULL, payload TEXT NOT NULL,
         queued_at INTEGER, PRIMARY KEY(peer_id, seq));
         CREATE TABLE recv_peers (peer_id TEXT PRIMARY KEY);
         CREATE TABLE mcp_servers (peer_id TEXT PRIMARY KEY, payload TEXT NOT NULL);
         INSERT INTO peers VALUES ('worker','worker','/tmp','pi','circle','online','description');
         INSERT INTO asks VALUES ('ask-old','sender','worker','worker','old ask',1,NULL);
         INSERT INTO jobs VALUES ('job-old','old job','prompt','/tmp','pi',NULL,'queued',NULL);
         INSERT INTO schedules VALUES ('sched-old','sender','worker','old schedule','notify',900,NULL);
         INSERT INTO inbox VALUES ('worker',0,'{\"id\":\"one\",\"type\":\"notify\"}',NULL);
         INSERT INTO inbox VALUES ('worker',1,'{\"id\":\"two\",\"type\":\"notify\"}',NULL);
         INSERT INTO recv_peers VALUES ('worker');
         INSERT INTO mcp_servers VALUES ('worker','[]');",
    ).unwrap();
    db.execute_batch(knowledge::SCHEMA).unwrap();
    db.execute_batch(job_history::SCHEMA).unwrap();
    db.execute_batch(
        "INSERT INTO knowledge VALUES ('kn-old','circle','title','body','scope','evidence',
         'worker','session',100,1000,NULL,NULL,NULL,NULL);
         INSERT INTO job_history(job_id,circle,title,created_at,state) VALUES ('job-old','circle','old job',100,'queued');
         INSERT INTO job_attempts(ask_id,job_id,peer_id,opened_at) VALUES ('ask-old','job-old','worker',100);",
    ).unwrap();
    let tables = [
        "peers",
        "asks",
        "jobs",
        "schedules",
        "inbox",
        "recv_peers",
        "mcp_servers",
        "knowledge",
        "job_history",
        "job_attempts",
    ];
    let columns = |db: &Connection, table: &str| {
        let mut statement = db.prepare(&format!("PRAGMA table_info({table})")).unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let rows = |db: &Connection, table: &str, names: &[String]| {
        let mut statement = db
            .prepare(&format!(
                "SELECT {} FROM {table} ORDER BY rowid",
                names.join(",")
            ))
            .unwrap();
        statement
            .query_map([], |row| {
                (0..names.len())
                    .map(|i| row.get::<_, rusqlite::types::Value>(i))
                    .collect::<Result<Vec<_>, _>>()
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let before: Vec<_> = tables
        .iter()
        .map(|table| {
            let mut names = columns(&db, table);
            if *table == "inbox" {
                names.retain(|name| name != "queued_at");
            }
            let values = rows(&db, table, &names);
            (names, values)
        })
        .collect();
    drop(db);

    let fresh_path = temp_state("legacy-fresh-columns");
    let fresh = open_db(&fresh_path, 777).unwrap();
    let migrated = open_db(&path, 777).unwrap();
    for (table, (names, values)) in tables.iter().zip(&before) {
        let mut migrated_columns = columns(&migrated, table);
        let mut fresh_columns = columns(&fresh, table);
        migrated_columns.sort();
        fresh_columns.sort();
        assert_eq!(migrated_columns, fresh_columns, "{table} columns");
        assert_eq!(
            rows(&migrated, table, names),
            *values,
            "{table} original values"
        );
        let count: i64 = migrated
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, if *table == "inbox" { 2 } else { 1 }, "{table} rows");
    }
    let peer_defaults: (String, i64) = migrated
        .query_row("SELECT session_id,last_seen FROM peers", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(peer_defaults, (String::new(), 0));
    let job_defaults: (String, String, String, i64, i64, Option<String>) = migrated
        .query_row(
            "SELECT circle,depends_on,from_peer,dispatch,watch,remote_assignee FROM jobs",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        job_defaults,
        (String::new(), "[]".into(), String::new(), 0, 0, None)
    );
    let ask_defaults: (i64, String, String, Option<i64>) = migrated
        .query_row(
            "SELECT failed,from_circle,to_circle,watch_until FROM asks",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(ask_defaults, (0, String::new(), String::new(), None));
    use rusqlite::types::Value as SqlValue;
    for (sql, expected) in [
        (
            "SELECT pruned_at,owner FROM recv_peers",
            vec![SqlValue::Integer(0), SqlValue::Text(String::new())],
        ),
        (
            "SELECT circle FROM schedules",
            vec![SqlValue::Text(String::new())],
        ),
        (
            "SELECT ask_id,nudge_at,finished_at,created_at,handoff,watch_deadline FROM jobs",
            vec![SqlValue::Null; 6],
        ),
        (
            "SELECT closed_at,opened_at,closed_by,watch_sent FROM asks",
            vec![SqlValue::Null; 4],
        ),
    ] {
        let actual: Vec<SqlValue> = migrated
            .query_row(sql, [], |row| {
                (0..expected.len()).map(|i| row.get(i)).collect()
            })
            .unwrap();
        assert_eq!(actual, expected, "{sql}");
    }
    let times: Vec<(i64, String, Option<i64>)> = {
        let mut statement = migrated
            .prepare("SELECT seq,payload,queued_at FROM inbox ORDER BY seq")
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(
        times,
        vec![
            (0, "{\"id\":\"one\",\"type\":\"notify\"}".into(), Some(777)),
            (1, "{\"id\":\"two\",\"type\":\"notify\"}".into(), Some(777))
        ]
    );
    drop(migrated);
    drop(fresh);
    let hub = Hub::open_at(&path, 777).unwrap();
    assert_eq!(hub.jobs["job-old"].title, "old job");
    assert_eq!(hub.asks["ask-old"].text, "old ask");
    assert_eq!(hub.inbox.records("worker").len(), 2);
}
