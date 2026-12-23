use super::super::{home::Kind, Pick};
use super::*;
use crate::wire::{AskAction, AskOutcome, AskState};
use KeyCode::{Char, Enter, Esc};

fn text(a: &mut App) -> String {
    screen_text(a, 46, 33).join("\n")
}
pub(super) fn scene(key: char, empty: bool) -> App {
    let mut snap = Snapshot {
        captured_at: 5000,
        ..Default::default()
    };
    snap.capabilities.ask_list = true;
    if !empty && key == 'a' {
        let mut first = lone("ask-00000001", "builder", "reader", Some(4700));
        first.from_peer_id = Some("builder".into());
        first.text = "Check input.\nCheck output.\nCheck results.\nKeep both logs.".into();
        first.state = Some(AskState::Open {
            progress: Progress::Idle {
                since: 4760,
                why: IdleWhy::TurnEnded,
            },
        });
        let mut other = lone("open", "lead", "tester", Some(4820));
        other.text = "Check build".into();
        let mut bad = closed(
            lone("bad", "lead", "build", Some(4500)),
            4900,
            "build",
            true,
            "FAILED: Check failed",
        );
        bad.state = Some(AskState::Closed {
            outcome: AskOutcome::AckedFailed,
            failed_effective: true,
        });
        snap.asks = vec![
            first,
            other,
            bad,
            closed(
                lone("old", "lead", "reader", Some(4400)),
                4800,
                "reader",
                false,
                "",
            ),
        ];
    }
    let mut app = app_with(snap);
    app.key(Char(key));
    if key == 'e' {
        let mut rows = vec![
            ev(1, "ask", "builder", "reader", "Check input"),
            ev(2, "chat", "lead", "", "Check progress"),
            ev(3, "broadcast", "build", "", "Check schedule"),
            ev(4, "notify", "build", "tester", "Check code"),
            ev(5, "ask", "lead", "build", "job job-1234: Check logs"),
            ev(6, "ack", "build", "lead", "[failed] FAILED: Check failed"),
            ev(7, "ack", "reader", "lead", "Check complete\nReady to run"),
        ];
        for e in &mut rows[1..] {
            *e.at.as_mut().unwrap() += 3900;
        }
        if empty {
            rows.clear()
        }
        app.take_events(Ok(rows));
    }
    if key == 'i' {
        let items = if empty {
            vec![]
        } else {
            [
                ("short", 1, "active"),
                ("full", 30, "active"),
                ("soon", 5, "active"),
                ("removed", 1, "revoked"),
                ("old", 0, "expired"),
            ]
            .into_iter()
            .map(|(id, d, status)| knowledge::Item {
                id: id.into(),
                title: format!("Check {id}; rerun once after a clean build"),
                circle: "sample".into(),
                status: status.into(),
                created_at: 900,
                expires_at: 5000 + d * 86400,
                ..Default::default()
            })
            .collect()
        };
        app.take_knowledge(Ok(knowledge::Page {
            captured_at: 5000,
            total: if empty { 0 } else { 75 },
            items,
        }));
        if !empty {
            app.take_knowledge_detail("full", Ok(Some(knowledge_page::record("full"))));
        }
    }
    text(&mut app);
    app
}

#[test]
fn lists_match_frames() {
    let mut frames = String::new();
    for (w, h) in [(46, 33), (30, 20), (80, 24), (120, 40)] {
        for key in ['a', 'e', 'i'] {
            for state in if w == 46 {
                &["list", "empty", "reading"][..]
            } else {
                &["list"][..]
            } {
                let mut a = scene(key, *state == "empty");
                if *state == "reading" {
                    a.key(Enter);
                    a.key(Enter);
                    assert!(a.reading.is_some());
                }
                frames.push_str(&format!("--- {key} {state} {w}x{h}\n"));
                frames.push_str(&screen_text(&mut a, w, h).join("\n"));
                frames.push('\n');
            }
        }
    }
    assert_eq!(frames, include_str!("lists.txt"));
}
#[test]
fn cables_distinguish_stalled_live_failed_and_closed() {
    let mut a = scene('a', false);
    let body = text(&mut a);
    for word in [
        "╸  ╺",
        "idle for 4 min, no answer yet",
        "someone ━━",
        "3 min so far",
        "× someone ─",
        "closed without an answer",
    ] {
        assert!(body.contains(word), "{word}: {body}");
    }
    let mut s = a.snap.clone().unwrap();
    s.asks.truncate(1);
    s.asks[0].state = None;
    a.apply(Ok(s.clone()));
    assert!(!text(&mut a).contains("nobody is waiting"));
    s.asks[0].open = false;
    a.apply(Ok(s.clone()));
    assert!(a.list[0].flash.is_some());
    assert!(text(&mut a).contains("nobody is waiting"));
    a.home_view.seconds = 2.;
    a.apply(Ok(s));
    text(&mut a);
    assert!(!a.moving_now);
}
#[test]
fn event_sentences_and_gaps_follow_merged_messages() {
    let mut app = scene('e', false);
    let body = text(&mut app);
    for part in [
        "reader answered lead",
        "build could not finish",
        "lead gave build a job",
        "build told tester",
        "build told everyone",
        "lead said",
        "builder asked reader",
        "quiet for 1 h",
        "6 in the last hour",
    ] {
        assert!(body.contains(part), "{part}: {body}");
    }
    for part in ["FAILED:", "[failed]", "job job-", "Check input"] {
        assert!(!body.contains(part));
    }
    let mut q = ev(1, "ask", "builder", "reader", "example");
    let mut items = vec![q.clone()];
    for name in ["one", "two"] {
        q.to_peer = name.into();
        items.push(q.clone());
    }
    let mut b = ev(4, "broadcast", "team", "", "notes");
    b.id = "one".into();
    items.extend([b.clone(), b]);
    app.take_events(Ok(items));
    assert_eq!(app.list.len(), 2);
    assert!(text(&mut app).contains("builder asked reader and 2 more"));
    let s = scene('a', false).snap.unwrap();
    app.apply(Ok(s));
    app.key(Char('j'));
    app.key(Char('a'));
    assert_eq!(app.ask_sel.as_deref(), Some("ask-00000001"));
}
#[test]
fn notes_use_thirty_days_and_expiry_colours() {
    let mut a = scene('i', false);
    a.opts.color = true;
    let lines = a.screen(46, 33);
    for (word, len, color) in [
        ("30 days", 26, a.opts.theme.run),
        ("5 days", 4, a.opts.theme.wait),
        ("24 h", 1, a.opts.theme.fail),
    ] {
        let line = lines.iter().find(|l| l.to_string().contains(word)).unwrap();
        assert_eq!(
            line.to_string()
                .chars()
                .skip(5)
                .filter(|&ch| ch == '━')
                .count(),
            len
        );
        assert_eq!(
            line.spans
                .iter()
                .find(|s| s.content.contains('╸'))
                .unwrap()
                .style
                .fg,
            Some(color)
        );
    }
    assert!(text(&mut a).contains("70 more are not listed"));
    let mut page = a.kn.clone().unwrap();
    page.items.truncate(1);
    page.total = 1;
    a.take_knowledge(Ok(page));
    a.opts.ascii = true;
    assert!(text(&mut a).contains("1 note\n"));
}
#[test]
fn detail_follows_selection_and_closes_on_removal() {
    for key in ['a', 'e', 'i'] {
        let mut a = scene(key, false);
        a.key(Enter);
        assert!(a.preview);
        a.key(Enter);
        assert!(a.reading.is_some());
        let body = text(&mut a);
        assert!(
            body.contains(match key {
                'a' => "Check output",
                'e' => "Ready to run",
                _ => "The author reports this.",
            }),
            "{key}: {body}"
        );
        match key {
            'a' => a.apply(Ok(Snapshot::default())),
            'e' => a.take_events(Ok(vec![])),
            _ => a.take_knowledge_detail("full", Ok(None)),
        }
        assert!(a.reading.is_none(), "{key}");
    }
}
#[test]
fn lists_search_wrap_and_show_a_miss() {
    for k in ['a', 'e', 'i'] {
        let mut a = scene(k, false);
        for c in "/CHECK".chars() {
            a.key(Char(c));
        }
        a.key(Enter);
        a.key(Char('n'));
        assert_eq!(a.list_pos(), 1, "{k}");
        a.key(Char('N'));
        assert_eq!(a.list_pos(), 0);
        a.key(Char('N'));
        assert!(a.list_pos() > 0);
        for c in "/missing".chars() {
            a.key(Char(c));
        }
        a.key(Enter);
        assert!(text(&mut a).contains("no match"));
        a.key(Esc);
        assert!(a.home)
    }
}
#[test]
fn missing_pages_and_errors_do_not_claim_empty() {
    let mut a = app_with(Snapshot::default());
    a.key(Char('a'));
    assert!(text(&mut a).contains("this hub lists only"));
    a.key(Char('e'));
    assert!(text(&mut a).contains("reading the hub"));
    a.take_events(Err("timeout".into()));
    assert!(text(&mut a).contains("! events: timeout"));
    a.take_events(Ok(vec![unnumbered("message")]));
    assert!(text(&mut a).contains("this hub numbers no events"));
    a.key(Char('i'));
    assert!(text(&mut a).contains("reading the hub"));
    a.take_knowledge(Err("timeout".into()));
    assert!(text(&mut a).contains("! knowledge: timeout"));
    let mut a = scene('i', false);
    a.take_knowledge_detail("full", Err("timeout".into()));
    assert!(text(&mut a).contains("last detail read failed"));
}
#[test]
fn a_future_job_state_keeps_its_row_and_detail() {
    let mut j = job("future", "paused", &[], 10);
    j.worker = Some("pi".into());
    let mut app = app_with(Snapshot {
        jobs: vec![j],
        ..Default::default()
    });
    assert!(text(&mut app).contains("pi, paused"));
    assert!(app.home_view.job("future").unwrap().kind == Kind::Done);
    app.key(Enter);
    app.key(Enter);
    assert_eq!(app.reading, Some(Pick::Job("future".into())));
    assert!(text(&mut app).contains("pi, paused"));
}

#[test]
fn newest_follows_until_open_and_restores_list() {
    let mut a = scene('e', false);
    let id = a.list[0].id.clone();
    a.key(Enter);
    let mut feed: Vec<_> = a.feed.iter().map(|h| (*h.1).clone()).collect();
    feed.push(ev(8, "ask", "a", "b", "latest"));
    a.take_events(Ok(feed));
    assert_eq!(a.list[a.list_pos()].id, id);
    a.key(Enter);
    assert!(text(&mut a).contains("Ready to run"));
    a.key(Esc);
    assert!(a.events && !a.preview && a.reading.is_none());
    a.key(Char('k'));
    assert_eq!(a.ev_sel, None);
    text(&mut a);
    a.key(Enter);
    assert!(a.reading.is_some(), "one line already visible");
    a.key(Char('e'));
    a.key(Char('e'));
    assert!(a.home);
}

#[test]
fn notes_keep_the_selected_id_and_withdrawal_details() {
    let mut a = scene('i', false);
    a.key(Char('j'));
    let mut page = a.kn.clone().unwrap();
    page.items.remove(0);
    a.take_knowledge(Ok(page));
    assert_eq!(a.kn_sel.as_deref(), Some("soon"));
    a.key(Char('j'));
    a.key(Char('j'));
    let mut d = knowledge_page::record("removed");
    d.revoked_at = Some(5000);
    d.revoked_by_peer = Some("reviewer".into());
    d.revoke_reason = Some("superseded".into());
    a.take_knowledge_detail("removed", Ok(Some(d)));
    text(&mut a);
    a.key(Enter);
    a.key(Enter);
    let body = text(&mut a);
    for part in [
        "withdrawn",
        "reviewer",
        "superseded",
        "session-a",
        "holds for",
        "evidence",
        "circle sample",
    ] {
        assert!(body.contains(part), "{part}: {body}");
    }
}

#[test]
fn page_notice_only_after_the_last_loaded_note() {
    let mut a = scene('i', false);
    let short = screen_text(&mut a, 46, 14).join("\n");
    assert!(
        short.contains("more below") && !short.contains("not listed"),
        "{short}"
    );
    for _ in 0..5 {
        a.key(Char('j'));
    }
    let last = screen_text(&mut a, 46, 14).join("\n");
    assert!(last.contains("3 more above"), "{last}");
    assert!(
        last.contains("70 more are not listed") && !last.contains("more below"),
        "{last}"
    );
}

#[test]
fn ended_total_needs_an_ended_note_on_the_page() {
    let mut a = scene('i', false);
    assert!(text(&mut a).contains("72 ended"));
    let mut page = a.kn.clone().unwrap();
    page.items.truncate(3);
    a.take_knowledge(Ok(page));
    assert!(!text(&mut a).contains(" ended"));
}

#[test]
fn long_question_repeats_in_full_below_a_short_title() {
    for open in [false, true] {
        let mut a = scene('a', false);
        let mut s = a.snap.clone().unwrap();
        s.asks.truncate(1);
        let ask = &mut s.asks[0];
        ask.text = format!("Start {}finish", "review ".repeat(45));
        ask.open = open;
        if !open {
            ask.reply = Some("Complete".into());
            ask.state = None;
        }
        a.apply(Ok(s));
        text(&mut a);
        a.key(Enter);
        a.key(Enter);
        let rows = screen_text(&mut a, 46, 33);
        assert!(rows[8].ends_with('…'), "{rows:?}");
        let full = rows[9..].join("\n");
        assert!(full.contains("Start") && full.contains("finish"), "{full}");
        if !open {
            assert!(full.find("Complete").unwrap() < full.find("the question").unwrap());
        }
    }
}

#[test]
fn an_opened_question_names_its_command_below_its_state() {
    let mut a = scene('a', false);
    let mut s = a.snap.clone().unwrap();
    s.asks[0].actions = Some(vec![AskAction::CloseLeft]);
    a.apply(Ok(s));
    text(&mut a);
    a.key(Enter);
    let body = text(&mut a);
    let (_, below) = body.split_once("no answer yet").expect(&body);
    assert!(below.contains("y copies the command to close it"), "{body}");
}

#[test]
fn active_fuses_join_coloured_branches() {
    let mut a = scene('i', false);
    a.opts.color = true;
    let t = a.opts.theme.clone();
    let rows = a.screen(46, 33);
    for (label, color) in [
        ("30 days", t.near),
        ("5 days", t.wait),
        ("24 h", t.fail),
        ("withdrawn", t.dim),
    ] {
        let row = rows.iter().find(|r| r.to_string().contains(label)).unwrap();
        let arm = row
            .spans
            .iter()
            .find(|s| s.content.contains(['┣', '┗', '├', '└']))
            .unwrap();
        assert_eq!(arm.style.fg, Some(color), "{label}");
        if label != "withdrawn" {
            assert!(!row.to_string().chars().skip(2).take(4).any(|c| c == ' '));
        }
    }
}

#[test]
fn open_recipients_use_the_cable_state() {
    let mut a = scene('a', false);
    a.opts.color = true;
    let rows = a.screen(46, 33);
    for (name, color) in [("reader", a.opts.theme.wait), ("tester", a.opts.theme.run)] {
        let recipient = rows
            .iter()
            .flat_map(|r| &r.spans)
            .find(|s| s.content.contains(name))
            .unwrap();
        assert_eq!(recipient.style.fg, Some(color));
    }
}

#[test]
fn event_trace_has_a_halo_only_when_fresh() {
    let mut a = scene('e', false);
    a.opts.color = true;
    a.home_view.rgb = true;
    let halo = |a: &mut App| {
        a.screen(46, 33)[0]
            .spans
            .iter()
            .any(|s| s.style.bg.is_some())
    };
    assert!(halo(&mut a));
    a.apply(Err("offline".into()));
    assert!(!halo(&mut a));
}

#[test]
fn event_reader_uses_the_event_colour() {
    let mut a = scene('e', false);
    a.opts.color = true;
    a.opts.ascii = true;
    let t = a.opts.theme.clone();
    for (word, ink) in [
        ("answered", t.done),
        ("failed", t.fail),
        ("asked", t.run),
        ("told", t.near),
    ] {
        text(&mut a);
        a.key(Enter);
        if a.reading.is_none() {
            a.key(Enter);
        }
        let rows = a.screen(46, 33);
        let header = rows[3]
            .spans
            .iter()
            .find(|s| !s.content.trim().is_empty())
            .unwrap();
        assert!(rows[3].to_string().contains(word));
        assert_eq!(header.style.fg, Some(ink), "{word}");
        a.key(Esc);
        a.key(Char('j'));
    }
}

#[test]
fn prompt_and_offline_labels_stand_alone() {
    let mut a = scene('a', false);
    let mut s = a.snap.clone().unwrap();
    s.asks[0].state = Some(AskState::Open {
        progress: Progress::Wait {
            since: 4998,
            reason: None,
        },
    });
    s.asks[1].state = Some(AskState::Open {
        progress: Progress::Offline,
    });
    a.apply(Ok(s));
    let rows = screen_text(&mut a, 46, 33);
    for word in ["at a prompt for 2 s", "offline"] {
        assert!(
            rows.iter().any(|l| l.ends_with(&format!("   {word}"))),
            "{rows:?}"
        );
    }
}

#[test]
fn facts_and_fuse_share_a_right_margin() {
    let mut a = scene('i', false);
    for w in [30, 46, 80] {
        let rows = screen_text(&mut a, w, 33);
        for suffix in [" ended", "30 days left"] {
            assert_eq!(
                width(rows.iter().find(|r| r.ends_with(suffix)).unwrap()),
                w - 1
            );
        }
    }
}

#[test]
fn ask_search_includes_both_visible_names() {
    let mut a = scene('a', false);
    for (query, id) in [("TESTER", "open"), ("builder", "ask-00000001")] {
        a.key(Char('/'));
        for c in query.chars() {
            a.key(Char(c));
        }
        a.key(Enter);
        assert_eq!(a.ask_sel.as_deref(), Some(id));
    }
}

#[test]
fn peer_tabs_separate_words_but_other_controls_stay_hidden() {
    let mut a = scene('e', false);
    a.take_events(Ok(vec![ev(1, "chat", "lead", "", "ok\tmain\u{1}.rs")]));
    assert!(text(&mut a).contains("ok main.rs"));
    assert_eq!(width("ok\tmain.rs"), 10);
}

#[test]
fn ask_selection_follows_the_id_across_reordering() {
    let mut a = scene('a', false);
    a.key(Char('j'));
    let mut s = a.snap.clone().unwrap();
    let mut before = lone("extra", "lead", "remote", Some(4700));
    before.state = Some(AskState::Open {
        progress: Progress::Offline,
    });
    s.asks.push(before);
    a.apply(Ok(s));
    assert_eq!(a.ask_sel.as_deref(), Some("open"));
    assert_eq!(a.list_pos(), 2);
}

#[test]
fn a_late_detail_does_not_replace_another_question() {
    let mut a = scene('a', false);
    a.key(Char('j'));
    let mut s = a.snap.clone().unwrap();
    s.ask_detail = Some(crate::wire::AskDetail {
        correlation_id: "bad".into(),
        text: "late question".into(),
        reply: Some("late answer".into()),
    });
    a.apply(Ok(s));
    let row = &a.list[a.list_pos()];
    assert_eq!(row.title, "Check build");
    assert!(row.note.is_empty());
    text(&mut a);
    a.key(Enter);
    if a.reading.is_none() {
        a.key(Enter);
    }
    let page = text(&mut a);
    assert!(
        page.contains("Check build") && !page.contains("late"),
        "{page}"
    );
}
