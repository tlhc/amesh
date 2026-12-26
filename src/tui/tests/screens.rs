use super::super::{jobs, Pick};
use super::*;
use KeyCode::{BackTab, Char, Down, Enter, Esc, Tab};

fn fixture(kind: &str) -> Snapshot {
    let mut s = Snapshot {
        captured_at: 6400,
        ..Default::default()
    };
    if kind == "empty" {
        return s;
    }
    let mut a = job("Prepare", "done", &[], 2800);
    a.finished_at = Some(3400);
    let mut b = job("Compile", "running", &["Prepare"], 3500);
    b.worker = Some("builder".into());
    let mut c = job("Verify", "failed", &["Prepare"], 3600);
    c.finished_at = Some(5000);
    c.result=Some("FAILED: two checks need attention\nReview the sample input.\n\n## Checks\n- first test\n- second test".into());
    c.prompt = "Inspect the sample build and report any differences. ".repeat(16);
    c.actions = Some(vec![
        JobAction::Retry {
            needs_assignee: false,
        },
        JobAction::Send,
    ]);
    let mut d = job("Publish", "queued", &["Compile", "Verify"], 5200);
    d.dispatch_state = Some(DispatchState::Blocked {
        dependencies: vec!["Verify".into()],
        dependency: "Verify".into(),
        reason: BlockReason::Failed,
    });
    if kind == "irregular" {
        d.depends_on = vec!["Prepare".into(), "Verify".into()];
    }
    s.jobs = vec![a, b, c, d];
    for j in &mut s.jobs {
        j.from_peer = "lead".into();
        j.circle = "sample".into();
    }
    if kind == "single" {
        for j in &mut s.jobs {
            j.depends_on.clear();
        }
    }
    s
}
fn page(kind: &str) -> App {
    let mut app = app_with(fixture(kind));
    app.screen(46, 33);
    app
}
fn body(a: &mut App) -> String {
    screen_text(a, 46, 33).join("\n")
}
fn turn(a: &mut App, k: KeyCode) {
    a.key(k);
    a.screen(46, 33);
}
fn reader() -> App {
    let mut app = page("regular");
    turn(&mut app, Enter);
    turn(&mut app, Enter);
    app
}

#[test]
fn screens_match_frames() {
    let mut frames = String::new();
    for (w, h) in [(46, 33), (30, 20), (80, 24), (120, 40)] {
        for kind in [
            "regular",
            "irregular",
            "single",
            "time",
            "single-time",
            "reading",
            "scrolled",
            "empty",
        ] {
            if w != 46 && !matches!(kind, "irregular" | "time" | "reading") {
                continue;
            }
            let mut a = match kind {
                "reading" | "scrolled" => reader(),
                "time" => page("regular"),
                "single-time" => page("single"),
                _ => page(kind),
            };
            if kind.contains("time") {
                turn(&mut a, Char('t'));
            }
            if kind == "scrolled" {
                turn(&mut a, Char('G'));
            }
            frames.push_str(&format!("--- {kind} {w}x{h}\n"));
            frames.push_str(&screen_text(&mut a, w, h).join("\n"));
            frames.push('\n');
        }
    }
    assert_eq!(frames, include_str!("screens.txt"));
}

#[test]
fn groups_keep_chain_order_and_search_across_groups() {
    let mut s = fixture("regular");
    s.jobs.extend([
        job("Note", "failed", &[], 8000),
        job("Other", "running", &[], 5500),
        job("Other review", "queued", &["Other"], 5600),
    ]);
    let mut a = app_with(s.clone());
    let first = body(&mut a);
    assert!(
        first.contains("more jobs, tab opens") && first.contains("▶ Verify"),
        "{first}"
    );
    assert!(!first.contains("after 1"));
    turn(&mut a, Tab);
    assert_eq!(a.sel.as_deref(), Some("Other"));
    turn(&mut a, Tab);
    assert_eq!(a.sel.as_deref(), Some("Note"));
    turn(&mut a, BackTab);
    assert_eq!(a.sel.as_deref(), Some("Other"));
    for ch in "/verify".chars() {
        a.key(Char(ch));
    }
    turn(&mut a, Enter);
    assert_eq!(a.sel.as_deref(), Some("Verify"));
    for ch in "/missing".chars() {
        a.key(Char(ch));
    }
    turn(&mut a, Enter);
    assert!(body(&mut a).contains("no match"));
    s.jobs[2].state = "done".into();
    a.apply(Ok(s));
    assert_eq!(a.sel.as_deref(), Some("Verify"));
    let mut odd = page("irregular");
    let view = body(&mut odd);
    assert!(
        view.contains("4 Publish") && view.contains("after 1") && view.contains("and 3"),
        "{view}"
    );
}

#[test]
fn dispatch_explains_each_wait() {
    use DispatchState::*;
    let blocked = |reason| Blocked {
        reason,
        dependencies: vec![],
        dependency: "a".into(),
    };
    for (state, expected) in [
        (
            Waiting {
                dependencies: vec![],
            },
            "pi, queued",
        ),
        (
            Ready {
                peer_id: "pi".into(),
            },
            "pi, starts now",
        ),
        (blocked(BlockReason::Failed), "pi, blocked"),
        (
            blocked(BlockReason::Deleted),
            "waits for a job that was deleted",
        ),
        (
            blocked(BlockReason::Cancelled),
            "waits for a job that was cancelled",
        ),
        (Held, "on hold, give it to an agent again"),
        (Unassigned, "no agent has it yet"),
        (
            NoPeer {
                name: "pi-3".into(),
            },
            "there is no agent named pi-3",
        ),
        (
            OtherCircle {
                peer_id: "pi".into(),
            },
            "pi is in another circle",
        ),
        (Unknown, "pi, queued"),
    ] {
        let mut j = job("Task", "queued", &[], 0);
        j.assigned_peer = Some("pi".into());
        j.dispatch_state = Some(state);
        let a = app_with(Snapshot {
            jobs: vec![j],
            ..Default::default()
        });
        assert_eq!(a.home_view.items[0].meta, expected);
    }
    let mut a = page("regular");
    a.home = true;
    assert!(body(&mut a).contains("cc, blocked"));
}

#[test]
fn reading_closes_on_removal_and_tracks_detail() {
    let mut a = page("regular");
    turn(&mut a, Enter);
    let p = body(&mut a);
    assert!(p.contains("y copies the command to retry it"), "{p}");
    turn(&mut a, Char('t'));
    assert!(a.timeline && body(&mut a).contains("y copies"));
    turn(&mut a, Enter);
    assert_eq!(a.reading, Some(Pick::Job("Verify".into())));
    turn(&mut a, Down);
    assert_eq!(a.scroll, 1);
    let mut s = fixture("regular");
    s.detail = Some(crate::wire::JobDetail {
        job_id: "Verify".into(),
        prompt: "Long task. ".repeat(200),
        result: Some("Detailed report".into()),
        ..Default::default()
    });
    a.apply(Ok(s.clone()));
    assert!(body(&mut a).contains("Detailed report"));
    assert_eq!(a.scroll, 1);
    turn(&mut a, Char('G'));
    let last = body(&mut a);
    assert!(
        last.contains("100%")
            && last.contains("y amesh jobs update")
            && last.contains("Y amesh jobs update")
            && last.contains("before Publish"),
        "{last}"
    );
    turn(&mut a, Char('g'));
    assert_eq!(a.scroll, 0);
    turn(&mut a, Esc);
    assert!(a.timeline && !a.preview && a.reading.is_none());
    turn(&mut a, Enter);
    turn(&mut a, Enter);
    s.jobs.remove(2);
    a.apply(Ok(s));
    assert!(a.reading.is_none());
}

#[test]
fn seen_failures_are_still_failures() {
    let mut a = page("regular");
    a.home = true;
    turn(&mut a, Char('x'));
    assert!(body(&mut a).contains("1 failed"));
    turn(&mut a, Char('c'));
    assert_ne!(a.sel.as_deref(), Some("Verify"));
    let lines = screen_text(&mut a, 30, 13);
    assert!(
        lines[0].contains("1 of 4") && lines[1].contains("1 failed"),
        "{lines:?}"
    );
    let mut s = fixture("regular");
    s.jobs[2].state = "cancelled".into();
    a.apply(Ok(s));
    let lines = screen_text(&mut a, 60, 13);
    assert!(
        lines[0].contains("2 of 4") && lines[1].contains("1 cancelled"),
        "{lines:?}"
    );
}

#[test]
fn time_bars_start_at_their_actual_offset() {
    for (name, offset) in [("regular", true), ("single", false)] {
        let mut a = page(name);
        turn(&mut a, Char('t'));
        let lines = screen_text(&mut a, 46, 33);
        let row = lines.iter().position(|l| l.contains("Compile")).unwrap() + 1;
        assert_eq!(lines[row].contains("╌"), offset, "{lines:?}");
        assert!(lines[row].contains("48 min"));
        assert!(lines.iter().any(|l| l.ends_with("blocked")));
    }
    assert_eq!(jobs::stamp(0, 86400), "Jan 1 00:00");
}

#[test]
fn tabs_and_sweep_follow_the_screen() {
    let mut a = page("regular");
    a.opts.color = true;
    a.home_view.rgb = true;
    let footer = a.footer(46);
    assert!(footer
        .spans
        .iter()
        .any(|s| s.content == "c jobs" && s.style.add_modifier.contains(Modifier::BOLD)));
    assert_eq!(a.footer(30).to_string(), " esc  c jobs  a  e  i");
    assert!(a.footer(120).to_string().contains("tab next  t time"));
    let mut term = Terminal::new(TestBackend::new(46, 33)).unwrap();
    a.key(Char('t'));
    term.draw(|f| draw(f, &mut a)).unwrap();
    let first = term.backend().buffer().clone();
    a.home_view.seconds = 0.5;
    term.draw(|f| draw(f, &mut a)).unwrap();
    assert_ne!(&first, term.backend().buffer());
}

#[test]
fn reading_an_ask_returns_home_and_keeps_an_answer() {
    let mut s = Snapshot {
        captured_at: 1600,
        asks: vec![Ask {
            text: "Ready?".into(),
            ..single_ask("lead", "worker", "worker")
        }],
        ..Default::default()
    };
    let mut a = app_with(s.clone());
    a.home = true;
    body(&mut a);
    turn(&mut a, Enter);
    assert!(a.reading.is_some());
    s.asks[0].open = false;
    s.asks[0].reply = Some("Yes, all checked".into());
    a.apply(Ok(s));
    let view = body(&mut a);
    assert!(
        view.contains("Yes, all checked")
            && view.contains("ask-1")
            && !view.contains("the question"),
        "{view}"
    );
    turn(&mut a, Esc);
    assert!(a.home && a.reading.is_none());
}

#[test]
fn jobs_home_and_reading_share_stale_and_flash_rules() {
    let mut a = page("regular");
    a.opts.color = true;
    a.home_view.rgb = true;
    let mut s = fixture("regular");
    assert!(!a.home_view.items.iter().any(|i| i.lit(0.)));
    s.jobs.push(job("Later", "queued", &[], 6400));
    a.apply(Ok(s.clone()));
    assert!(a.home_view.job("Later").unwrap().lit(0.3));
    turn(&mut a, Char('e'));
    s.jobs.push(job("Hidden", "queued", &[], 6400));
    a.apply(Ok(s));
    assert!(!a.home_view.job("Hidden").unwrap().lit(0.3));
    turn(&mut a, Char('c'));
    a.apply(Err("read failed".into()));
    for key in [Char('t'), Enter, Enter] {
        turn(&mut a, key);
        let first = a.screen(46, 33);
        a.home_view.seconds += 0.5;
        assert_eq!(first, a.screen(46, 33));
        assert!(first[4].to_string().contains("read failed"));
        assert!(first
            .iter()
            .flat_map(|l| &l.spans)
            .all(|p| p.style.bg.is_none()));
    }
}

#[test]
fn only_background_replies_are_consumed() {
    use ratatui::crossterm::event::{KeyEvent as K, KeyModifiers as M};
    use ratatui::style::Color;
    let mut app = page("regular");
    let alt = K::new(Char(']'), M::ALT);
    let send = |a: &mut App, pending: &mut super::super::Background, key: K| {
        if !a.background_key(pending, key, &Default::default()) {
            a.key(key.code);
        }
    };
    for (text, end, expected) in [
        (
            "11;rgb:CC/AA/EE",
            K::new(Char('g'), M::CONTROL),
            Color::Rgb(204, 170, 238),
        ),
        (
            "11;rgba:ff/ff/ff/ff",
            K::new(Esc, M::NONE),
            Color::Rgb(204, 170, 238),
        ),
        (
            "11;rgb:0011/1122/2233",
            K::new(Char('\\'), M::ALT),
            Color::Rgb(0, 17, 34),
        ),
    ] {
        let mut pending = Default::default();
        send(&mut app, &mut pending, alt);
        for ch in text.chars() {
            send(&mut app, &mut pending, K::new(Char(ch), M::NONE));
        }
        send(&mut app, &mut pending, end);
        assert_eq!(app.home_view.back, expected);
        assert_eq!(
            app.opts.theme.run,
            if expected == Color::Rgb(204, 170, 238) {
                Color::Rgb(0, 126, 178)
            } else {
                Color::Rgb(104, 224, 255)
            }
        );
        assert!(!app.home && !app.asks && !app.events && !app.knowledge);
    }
    let mut pending = Default::default();
    let before = app.sel.clone();
    send(&mut app, &mut pending, alt);
    send(&mut app, &mut pending, K::new(Char('j'), M::NONE));
    assert_ne!(app.sel, before);
    for ch in "/]".chars() {
        send(&mut app, &mut pending, K::new(Char(ch), M::NONE));
    }
    assert_eq!(app.input.mode, Mode::Search("]".into()));
}

#[test]
fn all_views_name_the_worker() {
    let mut s = fixture("regular");
    let mut p = peer("internal", "online", None);
    p.name = "mesh-operator".into();
    let mut lead = peer("lead-id", "online", None);
    lead.name = "mesh-lead".into();
    s.roster = vec![lead, p.clone()];
    s.peers.push(p);
    for j in &mut s.jobs {
        j.from_peer = "lead-id".into();
        j.worker = Some("internal".into());
    }
    s.jobs[2].actions = Some(vec![JobAction::Nudge {
        to: "internal".into(),
    }]);
    let mut a = app_with(s);
    a.home = true;
    assert!(body(&mut a).contains("operator failed"));
    turn(&mut a, Char('c'));
    assert!(body(&mut a).contains("operator took 10 min"));
    turn(&mut a, Char('t'));
    turn(&mut a, Enter);
    assert!(screen_text(&mut a, 80, 33)
        .join("\n")
        .contains("ask operator again"));
    turn(&mut a, Enter);
    assert!(body(&mut a).contains("operator failed"));
    turn(&mut a, Char('G'));
    assert!(body(&mut a).contains("lead to operator"));
}

#[test]
fn redraw_slows_at_rest() {
    let mut a = page("regular");
    a.opts.color = true;
    a.home_view.rgb = true;
    body(&mut a);
    assert_eq!(a.delay(), 66);
    a.opts.color = false;
    assert_eq!(a.delay(), 125);
    a.opts.color = true;
    a.opts.anim = false;
    assert_eq!(a.delay(), 125);
    a.opts.anim = true;
    a.apply(Ok(Snapshot::default()));
    body(&mut a);
    assert_eq!(a.delay(), 125);
}

#[test]
fn stale_queue_reports_why() {
    use crate::wire::{Delivery, DeliveryCondition, DeliveryIssue, Stuck};
    let mut p = peer("worker", "online", None);
    p.delivery_issue = Some(DeliveryIssue::CodexThreadNotLoaded);
    p.delivery = Some(Delivery {
        condition: DeliveryCondition::Push,
        awaiting_confirmation: 2,
        stuck: Some(Stuck {
            since: 200,
            count: 2,
        }),
    });
    let mut a = app_with(Snapshot {
        captured_at: 900,
        roster: vec![p],
        ..Default::default()
    });
    a.home = true;
    let view = body(&mut a);
    assert!(
        view.contains("its Codex thread is not loaded") && view.contains("not confirmed"),
        "{view}"
    );
}

#[test]
fn time_has_day_plural_and_stops_at_the_last_completion() {
    let mut s = fixture("regular");
    s.jobs.truncate(2);
    s.jobs[1].state = "done".into();
    for (days, label) in [(1, "1 day"), (2, "2 days"), (3, "3 days")] {
        s.jobs[1].finished_at = Some(2800 + days * 86400);
        s.captured_at = 2800 + days * 86400 + 100000;
        let mut a = app_with(s.clone());
        a.timeline = true;
        let rows = screen_text(&mut a, 80, 12);
        assert!(
            rows[0].trim().ends_with(label)
                && rows[1].contains("Jan 1")
                && !rows[1].contains("now"),
            "{rows:?}"
        );
    }
}

#[test]
fn job_details_keep_missing_asks_and_delivery() {
    let mut s = fixture("regular");
    s.jobs[2].ask_id = Some("ask-abc000".into());
    s.jobs[2].relation = Some(JobRelation::Missing { will_fail: false });
    let mut a = app_with(s.clone());
    body(&mut a);
    turn(&mut a, Enter);
    turn(&mut a, Enter);
    turn(&mut a, Char('G'));
    let last = body(&mut a);
    assert!(
        last.contains("automatic settlement")
            && last.contains("ask-abc000")
            && last.contains("circle sample"),
        "{last}"
    );
    s.jobs[2].relation = Some(JobRelation::CleanedUp);
    a.apply(Ok(s.clone()));
    assert!(body(&mut a).contains("was cleaned up"));
    let mut p = peer("fixed", "online", None);
    p.delivery = Some(crate::wire::Delivery {
        condition: crate::wire::DeliveryCondition::NoPush,
        awaiting_confirmation: 0,
        stuck: None,
    });
    s.peers.push(p);
    s.asks.push(Ask {
        correlation_id: "ask-abc000".into(),
        ..single_ask("lead", "fixed", "alias")
    });
    s.jobs[2].relation = Some(JobRelation::Open);
    s.jobs[2].state = "running".into();
    a.apply(Ok(s));
    assert!(body(&mut a).contains("no push"));
}

#[test]
fn new_screens_fit_all_sizes() {
    let mut apps = vec![
        page("empty"),
        page("regular"),
        page("irregular"),
        page("single"),
        page("time"),
        page("single"),
        reader(),
        reader(),
        page("regular"),
        page("time"),
        page("regular"),
    ];
    apps[4].timeline = true;
    apps[5].timeline = true;
    apps[7].scroll = usize::MAX;
    apps[8].preview = true;
    apps[9].timeline = true;
    apps[9].preview = true;
    apps[10].home = true;
    let mut ask = app_with(Snapshot {
        asks: vec![Ask {
            text: "Need a response".into(),
            ..single_ask("a", "b", "b")
        }],
        ..Default::default()
    });
    ask.home = true;
    body(&mut ask);
    turn(&mut ask, Enter);
    apps.push(ask);
    for key in ['a', 'e', 'i'] {
        for state in ["empty", "list", "preview", "reading"] {
            let mut a = super::lists::scene(key, state == "empty");
            body(&mut a);
            if matches!(state, "preview" | "reading") {
                turn(&mut a, Enter);
            }
            if state == "reading" && a.reading.is_none() {
                turn(&mut a, Enter);
            }
            apps.push(a);
        }
    }
    for (n, a) in apps.iter_mut().enumerate() {
        for plain in [true, false] {
            a.opts.ascii = plain;
            for w in 30..=200 {
                for h in 8..=60 {
                    if !(w <= 110 && matches!(h, 8 | 13 | 14 | 20 | 33 | 60)
                        || matches!(w, 30 | 46 | 80 | 120 | 200))
                    {
                        continue;
                    }
                    let lines = a.screen(w, h);
                    assert_eq!(lines.len(), h);
                    assert!(lines.iter().all(|l| l.width() <= w), "{n} at {w}x{h}");
                    if plain {
                        assert!(
                            lines
                                .iter()
                                .flat_map(|l| &l.spans)
                                .all(|s| s.content.is_ascii()),
                            "{n} at {w}x{h}"
                        );
                    }
                    let last = lines[h - 1].to_string();
                    assert!(last.contains("esc") || last.contains("c"), "{n} at {w}x{h}");
                }
            }
        }
    }
}

#[test]
fn a_snapshot_more_than_two_seconds_old_shows_its_age() {
    let mut a = app_with(fixture("regular"));
    let mut screen_at = |seconds, read: Option<Result<Snapshot, String>>| {
        a.home_view.seconds = seconds;
        if let Some(read) = read {
            a.apply(read);
        }
        screen_text(&mut a, 100, 30).join("\n")
    };
    let text = screen_at(2., None);
    assert!(!text.contains("○ 2s"), "{text}");
    let text = screen_at(2.1, None);
    assert!(text.contains("○ 3s"), "{text}");
    let text = screen_at(7., Some(Err("bad read".into())));
    assert!(
        text.contains("! bad read · showing the snapshot from 7s ago"),
        "{text}"
    );
    let text = screen_at(8., Some(Ok(fixture("regular"))));
    assert!(
        !text.contains("○ 8s") && !text.contains("bad read"),
        "{text}"
    );
}

#[test]
fn exact_hours_have_no_zero_minutes() {
    for (minutes, expected) in [(60, "1 h"), (134, "2 h 14")] {
        let mut s = fixture("regular");
        s.captured_at = 2800 + minutes * 60;
        let mut a = app_with(s);
        a.timeline = true;
        let lines = screen_text(&mut a, 46, 12);
        assert!(lines[0].ends_with(expected), "{lines:?}");
    }
}

#[test]
fn background_reply_split_at_any_byte_stays_off_the_keys() {
    use ratatui::crossterm::event::{KeyEvent as K, KeyModifiers as M};
    use ratatui::style::Color;
    for end in ["\x07", "\x1b\\"] {
        let answer = format!("\x1b]11;rgb:cc/aa/ee{end}");
        for cut in 1..answer.len() {
            let mut a = page("regular");
            a.home = true;
            let mut reply = Default::default();
            for part in [&answer[..cut], &answer[cut..]] {
                let mut chars = part.chars();
                while let Some(c) = chars.next() {
                    let key = match c {
                        '\x1b' => chars
                            .next()
                            .map_or(K::new(Esc, M::NONE), |v| K::new(Char(v), M::ALT)),
                        '\x07' => K::new(Char('g'), M::CONTROL),
                        _ => K::new(Char(c), M::NONE),
                    };
                    if !a.background_key(&mut reply, key, &Default::default()) {
                        assert!(cut == 1 && key.code == Esc, "leaked {key:?} at cut {cut}");
                        a.key(key.code);
                    }
                    assert!(a.home, "cut {cut}, {key:?}");
                }
            }
            assert_eq!(a.home_view.back, Color::Rgb(204, 170, 238), "cut {cut}");
            assert!(!a.background_key(&mut reply, K::new(Char(']'), M::ALT), &Default::default()));
        }
    }
}

#[test]
fn time_ends_now_when_the_last_job_is_queued() {
    let mut s = fixture("regular");
    s.jobs.truncate(2);
    s.jobs[0].finished_at = None;
    s.jobs[1].state = "queued".into();
    let mut a = app_with(s);
    a.timeline = true;
    let rows = screen_text(&mut a, 46, 33);
    assert!(rows[4].ends_with("now"), "{rows:?}");
}

#[test]
fn empty_jobs_keep_the_hub_error() {
    let mut a = page("empty");
    a.apply(Err("hub unreachable".into()));
    assert!(body(&mut a).contains("! hub unreachable"));
}

#[test]
fn uneven_branches_use_the_unfinished_prerequisites() {
    let mut s = fixture("regular");
    s.jobs[1].depends_on.clear();
    let mut b = job("Build", "queued", &["Compile"], 4000);
    b.dispatch_state = Some(DispatchState::Waiting {
        dependencies: b.depends_on.clone(),
    });
    let y = job("Check", "done", &["Prepare"], 4700);
    let z = job("Review", "running", &["Check"], 5100);
    let mut c = job("Ship", "queued", &["Build", "Review"], 5300);
    c.dispatch_state = Some(DispatchState::Waiting {
        dependencies: c.depends_on.clone(),
    });
    s.jobs.extend([b, y, z, c]);
    let mut a = app_with(s);
    let mut wrong = vec![];
    for (home, time) in [(true, false), (false, false), (false, true)] {
        a.home = home;
        a.timeline = time;
        let lines = screen_text(&mut a, 46, 60);
        for (title, word) in [
            ("Build", "next"),
            ("Ship", "queued"),
            ("Publish", "blocked"),
        ] {
            let row = lines.iter().position(|l| l.ends_with(title)).unwrap();
            if !lines[row + 1].contains(word) {
                wrong.push((home, time, title, word, lines[row + 1].clone()));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

#[test]
fn reading_a_job_names_its_unfinished_prerequisites() {
    let mut a = page("regular");
    a.reading = Some(Pick::Job("Publish".into()));
    let text = screen_text(&mut a, 80, 40).join("\n");
    assert!(
        text.contains("after Compile, running") && text.contains("after Verify, failed"),
        "{text}"
    );
}
