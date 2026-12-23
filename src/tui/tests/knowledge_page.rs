use super::*;

/* the knowledge page's rows, as the hub sends them */
fn note(
    id: &str,
    title: &str,
    status: &str,
    expires_at: i64,
    revoked_at: Option<i64>,
) -> knowledge::Item {
    knowledge::Item {
        id: id.into(),
        circle: "project-1".into(),
        title: title.into(),
        status: status.into(),
        created_at: 900,
        expires_at,
        revoked_at,
    }
}

fn page(items: Vec<knowledge::Item>, total: u64) -> knowledge::Page {
    knowledge::Page {
        captured_at: 1000,
        total,
        items,
    }
}

pub(super) fn record(id: &str) -> knowledge::Detail {
    knowledge::Detail {
        id: id.into(),
        circle: "project-1".into(),
        title: format!("title {id}"),
        body: "first line\n    indented line".into(),
        applies_to: "src/hub".into(),
        evidence: "cargo test".into(),
        publisher_peer: "peer-a".into(),
        publisher_session: "session-a".into(),
        created_at: 900,
        expires_at: 7900,
        revoked_at: None,
        revoke_reason: None,
        revoked_by_peer: None,
        revoked_by_session: None,
        status: "active".into(),
    }
}

#[test]
fn knowledge_key_opens_the_page_and_wants_its_rows() {
    let mut app = app_with(mixed());
    app.sel = Some("lint".into());
    assert_eq!(app.wanted().detail.as_deref(), Some("detail=lint"));
    assert!(!app.wanted().knowledge);
    app.key(KeyCode::Char('i'));
    assert!(app.knowledge && !app.home);
    assert!(app.wanted().knowledge);
    /* the page shows its own rows; it must not keep asking for the hidden job's body */
    assert!(
        app.wanted().detail.is_none(),
        "knowledge asked for the hidden job's body"
    );
    /* and there is no row to open before the first page arrives */
    app.key(KeyCode::Enter);
    assert!(
        app.reading.is_none(),
        "enter before the first page opened a blank card"
    );
    app.take_knowledge(Ok(page(
        vec![note("kn-a", "alpha", "active", 7900, None)],
        1,
    )));
    assert_eq!(app.wanted().kdetail.as_deref(), Some("kn-a"));
    app.key(KeyCode::Char('i'));
    assert!(!app.knowledge && app.home, "i again goes home");
}

#[test]
fn knowledge_detail_ignores_an_answer_for_another_id() {
    let mut app = app_with(mixed());
    app.key(KeyCode::Char('i'));
    app.take_knowledge(Ok(page(
        vec![
            note("kn-a", "alpha", "active", 7900, None),
            note("kn-b", "beta", "active", 7900, None),
        ],
        2,
    )));
    app.take_knowledge_detail("kn-b", Ok(Some(record("kn-b"))));
    assert!(
        app.kn_detail.is_none(),
        "an answer for a row the screen left is dropped"
    );
    app.take_knowledge_detail("kn-a", Ok(Some(record("kn-a"))));
    assert_eq!(app.kn_detail.as_ref().unwrap().id, "kn-a");
    /* a knowledge answer that arrives after the screen closed belongs to a card that is gone */
    app.key(KeyCode::Char('i'));
    app.key(KeyCode::Char('c'));
    app.screen(100, 30);
    app.key(KeyCode::Enter);
    if app.reading.is_none() {
        app.key(KeyCode::Enter);
    }
    assert!(app.reading.is_some() && !app.knowledge);
    app.take_knowledge_detail("kn-a", Ok(None));
    assert!(
        app.reading.is_some(),
        "a knowledge 404 closed a card the jobs screen opened"
    );
}
#[test]
fn knowledge_detail_failure_keeps_the_last_row_and_marks_it_stale() {
    let mut app = app_with(mixed());
    app.key(KeyCode::Char('i'));
    app.take_knowledge(Ok(page(
        vec![note("kn-a", "alpha", "active", 7900, None)],
        1,
    )));
    app.take_knowledge_detail("kn-a", Ok(Some(record("kn-a"))));
    app.take_knowledge_detail("kn-a", Err("hub unreachable".into()));
    assert!(app.kn_detail.is_some(), "a failed read keeps what it had");
    assert!(app.kn_detail_stale);
    app.take_knowledge_detail("kn-a", Ok(None));
    assert!(!app.kn_detail_stale, "404 left the stale warning up");
}
