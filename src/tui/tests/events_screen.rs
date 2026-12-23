use super::*;

#[test]
fn event_sync_removes_deleted_rows_and_keeps_the_selection() {
    let mut app = events_app((1..=3).map(|s| ev(s, "notify", "cc", "pi", "n")).collect());
    app.key(KeyCode::Char('j'));
    app.take_events(Ok(vec![
        ev(2, "notify", "cc", "pi", "n"),
        ev(4, "notify", "cc", "pi", "new"),
    ]));
    assert_eq!(held_seqs(&app), [Some(2), Some(4)]);
    assert_eq!(app.ev_sel, Some((0, 2)));
}

#[test]
fn event_sync_follows_newest_when_the_selected_row_is_deleted() {
    let mut app = events_app((1..=3).map(|s| ev(s, "notify", "cc", "pi", "n")).collect());
    app.key(KeyCode::Char('j'));
    app.take_events(Ok(vec![ev(3, "notify", "cc", "pi", "n")]));
    assert_eq!(app.ev_sel, None);
    assert_eq!(held_seqs(&app), [Some(3)]);
}

#[test]
fn event_sync_clears_an_empty_ring_after_a_failed_read() {
    let mut app = events_app(vec![ev(1, "notify", "cc", "pi", "old")]);
    app.take_events(Err("hub unreachable".into()));
    assert_eq!(held_seqs(&app), [Some(1)]);
    app.take_events(Ok(Vec::new()));
    assert!(app.feed.is_empty());
    assert!(app.ev_error.is_none());
    assert!(screen_text(&mut app, 100, 40)
        .iter()
        .any(|line| line.contains("What your agents tell")));
}

#[test]
fn event_sync_drops_previous_hub_history() {
    let mut app = events_app(vec![ev(1, "notify", "cc", "pi", "old")]);
    let mut snap = app.snap.clone().unwrap();
    snap.hub_epoch = "e2".into();
    app.apply(Ok(snap));
    app.take_events(Ok(vec![ev(1, "notify", "cc", "pi", "new")]));
    assert_eq!(app.feed.len(), 1);
    assert!(matches!(&app.feed[0], super::feed::Held(1, e) if e.message.as_deref() == Some("new")));
}

#[test]
fn event_sync_drops_the_old_ring_as_soon_as_the_hub_restarts() {
    let mut app = events_app(vec![
        ev(5, "notify", "cc", "pi", "old five"),
        ev(6, "notify", "cc", "pi", "old six"),
    ]);
    app.key(KeyCode::Char('j'));
    assert_eq!(app.ev_sel, Some((0, 5)));
    let mut snap = app.snap.clone().unwrap();
    snap.hub_epoch = "e2".into();
    app.apply(Ok(snap));
    assert!(app.feed.is_empty());
    assert_eq!(app.ev_sel, None);
    let screen = screen_text(&mut app, 100, 40).join("\n");
    assert!(
        !screen.contains("old") && !screen.contains("hub restarted"),
        "{screen}"
    );
}

/* the events screen of a view with two peers of one folder online, after `events` came in */
fn events_app(events: Vec<model::Event>) -> App {
    let snap = Snapshot {
        captured_at: 1100,
        hub_epoch: "e1".into(),
        ..Default::default()
    };
    let roster = vec![
        peer(CC, "online", Some("idle")),
        peer(PI, "online", Some("idle")),
    ];
    let mut app = app_with(with_roster(snap, roster));
    app.key(KeyCode::Char('e'));
    app.take_events(Ok(events));
    app
}

fn held_seqs(app: &App) -> Vec<Option<u64>> {
    app.feed.iter().map(|h| h.1.seq).collect()
}

#[test]
fn the_feed_replaces_the_ring_and_keeps_at_most_500() {
    let mut app = events_app(vec![
        ev(1, "ask", "cc", "pi", "q1"),
        ev(2, "ack", "pi", "cc", "a1"),
    ]);
    app.take_events(Ok(vec![
        ev(2, "ack", "pi", "cc", "a1"),
        ev(3, "notify", "cc", "pi", "n"),
    ]));
    assert_eq!(
        held_seqs(&app),
        vec![Some(2), Some(3)],
        "the response replaces the previous ring"
    );
    app.take_events(Ok(vec![ev(4, "chat_turn_delta", "", "", "partial")]));
    assert!(held_seqs(&app).is_empty(), "streaming deltas stay out");
    app.take_events(Ok((10..610)
        .map(|s| ev(s, "notify", "cc", "pi", "n"))
        .collect()));
    let held = held_seqs(&app);
    assert_eq!(held.len(), 500);
    assert_eq!(held.first(), Some(&Some(110)), "the oldest went first");
}

#[test]
fn a_hub_that_numbers_no_events_is_read_whole() {
    let bare = |text: &str| model::Event {
        kind: "notify".into(),
        from_peer: "cc".into(),
        to_peer: "pi".into(),
        message: Some(text.into()),
        ..Default::default()
    };
    let mut app = events_app(vec![bare("one"), bare("two")]);
    app.take_events(Ok(vec![bare("two"), bare("three")]));
    let texts: Vec<_> = app
        .feed
        .iter()
        .filter_map(|h| h.1.message.as_deref())
        .collect();
    assert_eq!(texts, ["two", "three"]);
}

#[test]
fn the_fetch_reads_events_only_while_their_screen_is_up() {
    let mut app = app_with(with_lone_asks(s1()));
    screen_text(&mut app, 100, 40);
    assert!(!app.wanted().events);
    app.key(KeyCode::Char('e'));
    assert_eq!(
        app.wanted(),
        super::Want {
            detail: None,
            events: true,
            ..Default::default()
        },
        "the events screen wants no card text"
    );
    app.key(KeyCode::Char('a'));
    assert!(!app.wanted().events, "the asks screen reads no events");
}

#[test]
fn an_empty_ring_from_a_hub_that_numbers_no_events_clears_the_list() {
    let mut app = events_app(vec![unnumbered("old")]);
    app.take_events(Ok(Vec::new()));
    assert!(
        app.feed.is_empty(),
        "a hub that sends its whole ring each time sent an empty one"
    );
}

#[test]
fn a_hub_that_numbers_no_events_replaces_previous_hub_history() {
    let mut app = events_app(vec![unnumbered("before")]);
    let mut snap = app.snap.clone().unwrap();
    snap.hub_epoch = "e2".into();
    snap.captured_at = 1200;
    app.apply(Ok(snap));
    app.take_events(Ok(vec![unnumbered("after")]));
    assert_eq!(app.feed.len(), 1);
    let lines = screen_text(&mut app, 100, 40).join("\n");
    assert!(lines.contains("after"));
    assert!(!lines.contains("before"));
}

#[test]
fn a_hub_upgraded_to_number_its_events_still_replaces_the_ring() {
    let mut app = events_app(vec![unnumbered("old")]);
    let mut snap = app.snap.clone().unwrap();
    snap.hub_epoch = "e2".into();
    snap.captured_at = 1200;
    app.apply(Ok(snap));
    app.take_events(Ok(vec![ev(10, "notify", "cc", "pi", "fresh-ring")]));
    app.take_events(Ok(Vec::new()));
    let lines = screen_text(&mut app, 100, 40);
    assert!(
        app.feed.is_empty(),
        "an empty ring removes the previous response: {lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.contains("numbers no events")),
        "the unnumbered events of an earlier ring say nothing about this one: {lines:?}"
    );
}

#[test]
fn a_silent_ack_keeps_the_ring_readable() {
    let rows=super::super::decode_events(serde_json::json!([
 {"type":"ask","seq":1,"from_peer":"lead","to_peer":"worker","correlation_id":"q","text":"question"},
 {"type":"ack","seq":2,"from_peer":"worker","to_peer":"lead","correlation_id":"q","message":null,"failed":false},
 {"type":"ack","seq":3,"from_peer":"worker","to_peer":"lead","correlation_id":"b","message":"answer","failed":false},
 {"type":"notify","seq":4,"from_peer":"lead","to_peer":"worker","message":"notice"},
 {"type":"broadcast","seq":5,"id":"b","from_peer":"worker","to_peer":"lead","message":"news"},
 {"type":"chat","seq":6,"id":"c","peer":"lead","role":"user","text":"hello"},
 {"type":"ack","message":"[failed] legacy"}
 ])).unwrap();
    let a = events_app(rows);
    assert_eq!(
        a.list.iter().map(|i| i.note.as_str()).collect::<Vec<_>>(),
        ["legacy", "hello", "news", "notice", "answer", "", "question"]
    );
    assert_eq!(a.list[1].title, "lead said");
    assert_eq!(a.list[5].title, "worker answered lead");
    assert_eq!(a.list[5].mark, '✓');
}

#[test]
fn an_invalid_record_does_not_hide_its_neighbours() {
    use super::super::decode_events;
    use serde_json::json;
    let rows = decode_events(
        json!([{"type":"chat","seq":1},{"type":"ask","seq":"bad"},{"type":"notify","seq":3}]),
    )
    .unwrap();
    assert_eq!(held_seqs(&events_app(rows)), [Some(1), Some(3)]);
    assert!(decode_events(json!({"error":"invalid ring"})).is_err());
}

#[test]
fn repeated_sequences_do_not_move_the_reader_across_rings() {
    let mut a = events_app(vec![
        ev(1, "ask", "a", "b", "one"),
        ev(2, "ack", "b", "a", "two"),
    ]);
    a.key(KeyCode::Down);
    a.screen(46, 33);
    a.key(KeyCode::Enter);
    let id = a.reading.clone().unwrap();
    let mut s = a.snap.clone().unwrap();
    s.hub_epoch = "new".into();
    a.apply(Ok(s));
    a.take_events(Ok(vec![
        ev(1, "ask", "c", "d", "three"),
        ev(2, "ack", "d", "c", "four"),
    ]));
    assert!(a.reading.is_none() && a.ev_sel.is_none());
    assert_ne!(id, a.list[1].id);
}
