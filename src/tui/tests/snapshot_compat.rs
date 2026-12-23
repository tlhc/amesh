use super::*;

fn row(condition: crate::wire::DeliveryCondition, stuck: Option<(usize, u64)>) -> String {
    let mut peer = peer("pi", "online", None);
    peer.delivery = Some(crate::wire::Delivery {
        awaiting_confirmation: 0,
        condition,
        stuck: stuck.map(|(count, since)| crate::wire::Stuck { count, since }),
    });
    let frame = Snapshot {
        captured_at: 1000,
        ..Default::default()
    };
    layout::delivery(&frame, &peer)
}

#[test]
fn delivery_no_push() {
    assert_eq!(row(crate::wire::DeliveryCondition::NoPush, None), "no push");
}

#[test]
fn an_unsupported_hub_shows_one_state_and_no_panel() {
    let value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/wire/job_relations.json"
    )))
    .unwrap();
    let mut app = app_with(Snapshot::default());
    app.receive(super::decoded(value));
    assert!(app.snap.as_ref().unwrap().job("j-busy").is_some());
    app.receive(super::decoded(serde_json::json!({"schema_version": 3})));
    let text = screen_text(&mut app, 140, 30).join("\n");
    assert!(
        text.contains("unsupported hub") && !text.contains("j-busy") && !text.contains("online"),
        "no panel from the last frame: {text}"
    );
    app.asks = true;
    let text = screen_text(&mut app, 140, 30).join("\n");
    assert!(text.contains("unsupported hub"), "{text}");
    app.asks = false;
    app.events = true;
    let text = screen_text(&mut app, 140, 30).join("\n");
    assert!(
        text.contains("unsupported hub") && !text.contains("showing the snapshot"),
        "nothing from a snapshot is shown: {text}"
    );
}

#[test]
fn an_error_from_the_fetch_keeps_the_last_frame() {
    let mut app = app_with(s1());
    let before = app.snap.as_ref().unwrap().jobs[0].job_id.clone();
    app.apply(Err("schema_version is not a number: \"no\"".into()));
    assert_eq!(app.snap.as_ref().unwrap().jobs[0].job_id, before);
    assert!(app.error.as_deref().unwrap().contains("schema_version"));
}

#[test]
fn delivery_queued() {
    assert_eq!(
        row(crate::wire::DeliveryCondition::Push, Some((2, 940))),
        "2 queued for 1m"
    );
}

#[test]
fn delivery_both() {
    assert_eq!(
        row(crate::wire::DeliveryCondition::NoPush, Some((2, 940))),
        "no push · 2 queued for 1m"
    );
}

#[test]
fn delivery_offline_is_empty() {
    assert!(row(crate::wire::DeliveryCondition::Offline, Some((2, 940))).is_empty());
}

#[test]
fn delivery_unknown_is_empty() {
    assert!(row(crate::wire::DeliveryCondition::Unknown, Some((2, 940))).is_empty());
}

#[test]
fn a_malformed_v2_snapshot_keeps_the_last_frame_end_to_end() {
    let mut app = app_with(s1());
    let before = app.snap.as_ref().unwrap().jobs[0].job_id.clone();
    let mut value: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/wire/job_relations.json"
    )))
    .unwrap();
    value["asks"][0].as_object_mut().unwrap().remove("state");
    app.receive(super::decoded(value));
    assert_eq!(app.snap.as_ref().unwrap().jobs[0].job_id, before);
    assert!(
        app.error.as_deref().unwrap().contains("lacks state"),
        "{:?}",
        app.error
    );
}

#[test]
fn delivery_labels_an_unloaded_codex_thread() {
    let peer: Peer = serde_json::from_value(serde_json::json!({
        "backend":"codex", "status":"online", "delivery":{"condition":"push"},
        "delivery_issue":"codex_thread_not_loaded"
    }))
    .unwrap();
    let frame = Snapshot::default();
    assert_eq!(layout::delivery(&frame, &peer), "thread-not-loaded");
}

#[test]
fn delivery_labels_pending_confirmation_separately() {
    let mut peer = marked("codex", crate::wire::DeliveryCondition::Push, None);
    peer.delivery.as_mut().unwrap().awaiting_confirmation = 2;
    let row = layout::delivery(&Snapshot::default(), &peer);
    assert_eq!(row, "2 awaiting confirmation");
}
