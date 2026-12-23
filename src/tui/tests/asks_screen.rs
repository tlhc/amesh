use super::*;

#[test]
fn the_asks_of_jobs_stay_on_their_cards() {
    let mut snap = s1();
    snap.jobs
        .iter_mut()
        .find(|j| j.job_id == "perf")
        .unwrap()
        .ask_id = Some("ask-job".into());
    snap.asks.push(lone("ask-job", "cc", "cc", Some(900)));
    snap.asks.push(lone("ask-lone", "cc", "cc", Some(900)));
    let ids: Vec<&str> = snap
        .asks_outside_jobs()
        .iter()
        .map(|a| a.correlation_id.as_str())
        .collect();
    assert_eq!(ids, ["ask-lone"]);
}

#[test]
fn the_asks_are_listed_by_what_they_need_then_by_age() {
    use crate::wire::{AskOutcome, AskState, IdleWhy, Progress};
    let open = |cid, opened, progress| {
        stamp(
            lone(cid, CC, PI, opened),
            AskState::Open { progress },
            vec![],
            None,
        )
    };
    let wait = |since| Progress::Wait {
        since,
        reason: None,
    };
    let idle = |since| Progress::Idle {
        since,
        why: IdleWhy::TurnEnded,
    };
    let shut = |cid, at| {
        let mut ask = closed(lone(cid, CC, PI, Some(10)), 0, "recipient", false, "r");
        ask.closed_at = at;
        ask.state = Some(AskState::Closed {
            outcome: AskOutcome::AckedOk,
            failed_effective: false,
        });
        ask
    };
    let snap = with_asks(
        Snapshot::default(),
        vec![
            lone("ask-b", CC, PI, Some(900)),
            closed(
                lone("ask-c1", CC, PI, Some(10)),
                950,
                "recipient",
                false,
                "r",
            ),
            lone("ask-legacy", CC, PI, None),
            lone("ask-a", CC, PI, Some(800)),
            closed(
                lone("ask-c2", CC, PI, Some(10)),
                990,
                "recipient",
                false,
                "r",
            ),
            shut("ask-c0", None),
            shut("ask-c3", Some(970)),
            open("ask-work", Some(850), Progress::Work { since: 990 }),
            open("ask-pending", Some(820), Progress::Pending { since: None }),
            open("ask-unknown", None, Progress::Unknown),
            open("ask-left-x", None, Progress::Gone),
            open("ask-offline", Some(500), Progress::Offline),
            open("ask-left", Some(400), Progress::Gone),
            open("ask-idle-new", Some(100), idle(980)),
            open("ask-idle-old", Some(900), idle(950)),
            open("ask-wait-y", Some(900), wait(960)),
            open("ask-wait-new", Some(100), wait(990)),
            open("ask-wait-x", Some(950), wait(960)),
        ],
        vec![],
    );
    let ids: Vec<&str> = super::asks::order(&snap)
        .iter()
        .map(|a| a.correlation_id.as_str())
        .collect();
    assert_eq!(
        ids,
        [
            "ask-wait-x",
            "ask-wait-y",
            "ask-wait-new",
            "ask-idle-old",
            "ask-idle-new",
            "ask-left",
            "ask-offline",
            "ask-left-x",
            "ask-a",
            "ask-pending",
            "ask-work",
            "ask-b",
            "ask-legacy",
            "ask-unknown",
            "ask-c2",
            "ask-c3",
            "ask-c1",
            "ask-c0",
        ]
    );
}

#[test]
fn the_view_prefix_comes_off_every_name_that_starts_with_it() {
    let snap = fan_out();
    let prefix = layout::prefix(&snap);
    assert_eq!(prefix, "openhitls-sm2-opt-");
    for (name, short) in [
        (CC, "claude-code"),
        ("openhitls-sm2-opt-pi-3", "pi-3"),
        ("crypto-software-agile-pi-2", "crypto-software-agile-pi-2"),
        ("anonymous", "anonymous"),
        (prefix, prefix),
    ] {
        assert_eq!(layout::brief(name, prefix), short, "{name}");
    }
    let alone = with_roster(Snapshot::default(), vec![peer(CC, "online", None)]);
    assert_eq!(layout::prefix(&alone), "", "one peer shares nothing");
    let mixed = with_roster(
        Snapshot::default(),
        vec![
            peer(CC, "online", None),
            peer("crypto-software-agile-pi-2", "online", None),
        ],
    );
    assert_eq!(layout::prefix(&mixed), "", "two folders share no prefix");
    let mut anon = fan_out();
    anon.roster.push(doing("anonymous", "work", 900, None));
    assert_eq!(
        layout::prefix(&anon),
        prefix,
        "anonymous is no folder's peer"
    );
    let all = with_roster(
        Snapshot::default(),
        vec![
            peer("folder-", "online", None),
            peer("folder-two", "online", None),
        ],
    );
    assert_eq!(layout::prefix(&all), "", "no name gives all of itself away");
}

#[test]
fn y_and_shift_y_copy_the_selected_asks_commands() {
    let mut snap = fan_out();
    snap.asks[1]
        .actions
        .as_mut()
        .unwrap()
        .push(crate::wire::AskAction::CloseLeft);
    let mut app = app_with(snap);
    app.key(KeyCode::Char('a'));
    screen_text(&mut app, 100, 30);
    let mut bytes = Vec::new();
    assert_eq!(app.key(KeyCode::Char('y')), Act::Copy(0));
    app.copy_command(0, false, &mut bytes);
    assert_eq!(
        bytes,
        b"\x1b]52;c;YW1lc2ggcGVlciBub3RpZnkgb3BlbmhpdGxzLXNtMi1vcHQtcGkgJ2FzayBhM2EwIHdhaXRzIGZvciB5b3VyIGFjayc=\x07"
    );
    assert_eq!(
        screen_text(&mut app, 100, 30).last().unwrap(),
        "sent to clipboard (OSC 52): amesh peer notify openhitls-sm2-opt-pi 'ask a3a0 waits for your ack'"
    );
    bytes.clear();
    assert_eq!(app.key(KeyCode::Char('Y')), Act::Copy(1));
    app.copy_command(1, false, &mut bytes);
    assert_eq!(
        bytes,
        b"\x1b]52;c;YW1lc2ggcGVlciBhY2sgYXNrLWEzYTA3YjUxIC0tZmFpbGVkIHRydWUgLS1tZXNzYWdlICdyZWNpcGllbnQgbGVmdCc=\x07"
    );
    bytes.clear();
    app.key(KeyCode::Char('e'));
    app.copy_command(0, false, &mut bytes);
    assert!(bytes.is_empty(), "the events screen copies nothing");
    app.key(KeyCode::Char('a'));
    app.key(KeyCode::Char('j'));
    app.copy_command(0, false, &mut bytes);
    assert!(bytes.is_empty(), "a recipient at work needs no command");
    let mut prompt = app_with(fan_out());
    prompt.key(KeyCode::Char('a'));
    prompt.copy_command(0, true, &mut Vec::new());
    prompt.key(KeyCode::Char('/'));
    assert_eq!(
        screen_text(&mut prompt, 100, 30).last().map(String::as_str),
        Some("/_"),
        "a search prompt keeps the footer from the copy notice"
    );
    let mut odd = fan_out();
    odd.asks[1].actions = Some(vec![crate::wire::AskAction::Nudge {
        to: "p\u{1}i\n".into(),
    }]);
    let mut app = app_with(odd);
    app.key(KeyCode::Char('a'));
    app.copy_command(0, false, &mut bytes);
    assert_eq!(
        bytes,
        b"\x1b]52;c;YW1lc2ggcGVlciBub3RpZnkgJ3BpJyAnYXNrIGEzYTAgd2FpdHMgZm9yIHlvdXIgYWNrJw==\x07"
    );
}
