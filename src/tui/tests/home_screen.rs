use super::*;

fn home_app(s: Snapshot) -> App {
    let mut app = app_with(s);
    app.home = true;
    app
}

fn scene() -> Snapshot {
    let mut failed = job(
        "Fix the registration warning when the hub refuses the session",
        "failed",
        &[],
        20,
    );
    failed.assigned_peer = Some("mesh-pi-2".into());
    failed.finished_at = Some(991);
    failed.result = Some("FAILED: the frozen patch does not apply\nsecond".into());
    let mut idle = job("Review the drainer fix", "running", &[], 40);
    idle.assigned_peer = Some("mesh-pi".into());
    idle.progress = Some(JobProgress {
        busy: false,
        state: Some(Progress::Idle {
            since: 760,
            why: IdleWhy::AskStillOpen,
        }),
    });
    let mut run = job("Run the native clients", "running", &[], 100);
    run.assigned_peer = Some("mesh-codex".into());
    let mut done = job("Check the installer", "done", &[], 50);
    done.finished_at = Some(700);
    done.result = Some("All checks passed.\nsecond".into());
    Snapshot {
        captured_at: 1000,
        jobs: vec![done, run, idle, failed],
        roster: ["mesh-pi", "mesh-pi-2", "mesh-codex"]
            .map(|name| peer(name, "online", None))
            .into(),
        ..Default::default()
    }
}

#[test]
fn home_frames() {
    for frame in include_str!("days/frames.txt").split("--- ").skip(1) {
        let (key, want) = frame.split_once('\n').unwrap();
        let mut args = key.split('-');
        let mut a = home_app(day(args.next().unwrap()));
        let (w, h) = args.next().unwrap().split_once('x').unwrap();
        let (w, h) = (w.parse().unwrap(), h.parse().unwrap());
        for action in args {
            match action {
                "ascii" => a.opts.ascii = true,
                "seen" => {
                    a.key(KeyCode::Char('x'));
                }
                "open" => {
                    a.screen(w, h);
                    a.key(KeyCode::Enter);
                }
                n => {
                    for _ in 0..n.parse::<usize>().unwrap() {
                        a.key(KeyCode::Down);
                    }
                }
            }
        }
        let got = screen_text(&mut a, w, h);
        assert_eq!(got[..h - 1].join("\n") + "\n", want, "{key}");
    }
}

#[test]
fn the_headline_says_task_when_it_fits() {
    let mut s = scene();
    s.jobs.retain(|j| j.title == "Run the native clients");
    let mut a = home_app(s);
    let bent = screen_text(&mut a, 42, 33);
    assert!(bent[0].ends_with(" ╭──────╮") && bent[2].ends_with(" ╶─────╯"));
    assert!(bent[1].ends_with("┏━╾─╯ task │"));
    assert!(screen_text(&mut a, 41, 33)[1].ends_with("┏━╸ task"));
    assert!(screen_text(&mut a, 38, 33)[1].ends_with("┏━╸ task"));
    assert!(screen_text(&mut a, 37, 33)[1].ends_with("┏━╸"));
}

#[test]
fn home_lists_work_once_in_priority_order() {
    use crate::wire::{AskState, Delivery, DeliveryCondition, Stuck};
    let mut s = scene();
    let mut failed = job("Later failure", "failed", &[], 1);
    failed.finished_at = Some(995);
    s.jobs.push(failed);
    let mut cancelled = job("Retired", "cancelled", &[], 1);
    cancelled.finished_at = Some(820);
    s.jobs.push(cancelled);
    s.jobs.push(job("Next first", "queued", &[], 5));
    s.jobs.push(job("Next second", "queued", &[], 4));
    s.jobs[2].ask_id = Some("owned".into());
    s.asks.push(Ask {
        correlation_id: "owned".into(),
        to_peer_id: "mesh-pi".into(),
        open: true,
        text: "duplicate".into(),
        ..Default::default()
    });
    s.roster[0].liveness = Some(Liveness::Wait {
        since: 1,
        reason: None,
    });
    for (id, state) in [
        ("gone", Progress::Gone),
        ("off", Progress::Offline),
        (
            "attend",
            Progress::Wait {
                since: 640,
                reason: Some("Grant access".into()),
            },
        ),
        ("working", Progress::Work { since: 100 }),
    ] {
        s.asks.push(Ask {
            correlation_id: id.into(),
            text: format!("\n  ask {id}\nsecond"),
            opened_at: Some(850),
            state: Some(AskState::Open { progress: state }),
            ..single_ask("boss", id, id)
        });
    }
    let mut at = peer("mesh-terminal", "online", None);
    at.liveness = Some(Liveness::Wait {
        since: 800,
        reason: Some("Confirm".into()),
    });
    s.roster.push(at);
    let mut q = peer("mesh-queue", "online", None);
    q.delivery = Some(Delivery {
        condition: DeliveryCondition::NoPush,
        awaiting_confirmation: 0,
        stuck: Some(Stuck {
            count: 3,
            since: 700,
        }),
    });
    s.roster.push(q);
    let mut a = home_app(s);
    let text = screen_text(&mut a, 66, 110).join("\n");
    let mut rest = text.as_str();
    for part in [
        "Later failure",
        "Fix the registration",
        "pi-2 failed 9 s ago",
        "the frozen patch",
        "ask attend",
        "attend is at a prompt for 6 min",
        "Grant access",
        "3 messages have not reached queue",
        "queued for 5 min",
        "Review the drainer",
        "pi idle for 4 min, no answer yet",
        "terminal is waiting at a prompt",
        "answer it in its own terminal",
        "Confirm",
        "gone left the hub",
        "off is offline",
        "Run the native clients",
        "codex, 15 min",
        "ask working",
        "Next first",
        "Next second",
        "Retired",
        "cancelled",
        "Check the installer",
        "All checks passed.",
    ] {
        rest = rest
            .split_once(part)
            .unwrap_or_else(|| panic!("missing {part}: {text}"))
            .1;
    }
    for wrong in ["duplicate", "FAILED:", "mesh-", "pi is waiting at a prompt"] {
        assert!(!text.contains(wrong), "{text}");
    }
}

#[test]
fn home_opens_a_working_ask_and_only_fetches_its_detail() {
    let mut ask = single_ask("boss", "readerfixed", "readerfixed");
    ask.text = "working question".into();
    ask.state = Some(crate::wire::AskState::Open {
        progress: Progress::Work { since: 800 },
    });
    let mut s = Snapshot {
        captured_at: 1000,
        asks: vec![ask],
        ..Default::default()
    };
    let mut a = home_app(s.clone());
    a.opts.ascii = true;
    let text = screen_text(&mut a, 46, 33).join("\n");
    assert!(
        text.is_ascii() && text.contains("1 running") && text.contains("readerfixed"),
        "{text}"
    );
    assert_eq!(a.wanted(), Want::default());
    a.key(KeyCode::Enter);
    assert_eq!(a.wanted().detail.as_deref(), Some("ask=ask-1"));
    s.ask_detail = Some(crate::wire::AskDetail {
        correlation_id: "ask-1".into(),
        text: "full question".into(),
        reply: None,
    });
    a.apply(Ok(s));
    assert!(screen_text(&mut a, 46, 33)
        .join("\n")
        .contains("full question"));
    a.key(KeyCode::Enter);
    assert!(a.home && a.reading == Some(super::super::Pick::Ask("ask-1".into())));
}

#[test]
fn home_keeps_the_selected_id_then_the_vacated_place() {
    use KeyCode::*;
    let mut s = scene();
    let mut a = home_app(s.clone());
    let selected = |app: &mut App| {
        screen_text(app, 46, 33)
            .into_iter()
            .find(|l| l.contains('▶'))
            .unwrap()
    };
    assert!(selected(&mut a).contains("Fix the registration"));
    let mut new = job("new", "failed", &[], 1);
    new.finished_at = Some(999);
    s.jobs.push(new);
    a.apply(Ok(s.clone()));
    assert!(selected(&mut a).contains("new"));
    a.key(Down);
    a.key(Tab);
    a.key(BackTab);
    assert!(selected(&mut a).contains("Fix the registration"));
    s.jobs.pop();
    a.apply(Ok(s.clone()));
    assert!(selected(&mut a).contains("Fix the registration"));
    a.key(Char('j'));
    a.key(Up);
    a.key(Down);
    assert!(selected(&mut a).contains("Review the drainer"));
    s.jobs.remove(2);
    a.apply(Ok(s));
    assert!(selected(&mut a).contains("Run the native clients"));
    a.key(Enter);
    assert_eq!(
        a.wanted().detail.as_deref(),
        Some("detail=Run the native clients")
    );
    a.key(Esc);
    assert_eq!(a.wanted().detail, None);
    a.key(Enter);
    a.key(Enter);
    assert!(a.home && a.reading == Some(super::super::Pick::Job("Run the native clients".into())));
}

#[test]
fn home_shortcuts_copy_and_preview() {
    use KeyCode::*;
    let mut s = scene();
    s.jobs[3].actions = Some(vec![
        JobAction::Retry {
            needs_assignee: false,
        },
        JobAction::Send,
    ]);
    s.detail = Some(crate::wire::JobDetail {
        job_id: s.jobs[3].job_id.clone(),
        result: Some("detail ".repeat(200)),
        ..Default::default()
    });
    let mut a = home_app(s.clone());
    a.screen(46, 33);
    a.key(Enter);
    let lines = screen_text(&mut a, 46, 33);
    let excerpt: Vec<_> = lines.iter().filter(|l| l.contains("detail")).collect();
    assert_eq!(excerpt.len(), 9);
    assert!(excerpt[8].ends_with('…'));
    for (n, k) in ['y', 'Y'].into_iter().enumerate() {
        assert_eq!(a.key(Char(k)), Act::Copy(n));
        let mut out = vec![];
        a.copy_command(n, false, &mut out);
        assert!(!out.is_empty());
        assert!(screen_text(&mut a, 46, 33)
            .last()
            .unwrap()
            .contains("sent to clipboard"));
    }
    assert_eq!(a.key(Char('r')), Act::Refresh);
    assert_eq!(a.key(Char('q')), Act::Quit);
    a.key(Char('c'));
    assert_eq!(a.sel.as_ref(), Some(&s.jobs[3].job_id));
    assert!(a.reading.is_none());
    let mut a = home_app(s);
    a.key(Char('e'));
    assert!(a.wanted().events);
    a.key(Esc);
    a.key(Char('i'));
    assert!(a.wanted().knowledge && !a.wanted().events);
}

#[test]
fn home_scroll_counts_both_ends() {
    let mut a = home_app(Snapshot {
        jobs: (0..30)
            .map(|i| job(&format!("line{i:02}"), "running", &[], i))
            .collect(),
        ..Default::default()
    });
    for (n, key) in (0..30)
        .map(|n| (n, KeyCode::Down))
        .chain((0..30).rev().map(|n| (n, KeyCode::Up)))
    {
        for (w, h) in [(46, 33), (30, 8)] {
            let lines = screen_text(&mut a, w, h);
            let jobs: Vec<usize> = lines
                .iter()
                .filter_map(|l| l.split_once(" line").map(|(_, n)| n.parse().unwrap()))
                .collect();
            let start = jobs[0];
            let below = 30 - start - jobs.len();
            assert!(
                lines.iter().any(|l| l.contains(&format!("▶ line{n:02}"))),
                "{lines:?}"
            );
            for (count, side) in [(start, "above"), (below, "below")] {
                assert_eq!(
                    lines
                        .iter()
                        .find(|l| l.contains(&format!("more {side}")))
                        .map(|l| l.trim_start_matches(['┃', '│', ' ']).to_string()),
                    (count > 0).then(|| format!("{count} more {side}"))
                );
            }
        }
        a.key(key);
    }
}

#[test]
fn home_fits_every_pane() {
    let mut s = scene();
    s.jobs[1].title = "A长标题".repeat(24);
    s.jobs[3].result = Some("long text ".repeat(80));
    let mut a = home_app(s);
    a.screen(46, 33);
    a.key(KeyCode::Enter);
    let mut many = home_app(day("many"));
    many.key(KeyCode::Down);
    let mut odd = home_app(day("odd"));
    odd.screen(90, 40);
    odd.key(KeyCode::Enter);
    let mut waits = home_app(day("waits"));
    waits.key(KeyCode::Down);
    assert!(screen_text(&mut waits, 100, 60)
        .iter()
        .any(|l| l.contains("└─▶ Test the settings page")));
    waits.key(KeyCode::Enter);
    let opened = screen_text(&mut waits, 34, 33);
    assert!(
        opened.iter().any(|l| l.ends_with("Do this: Test the")),
        "{opened:?}"
    );
    for a in [&mut a, &mut many, &mut odd, &mut waits] {
        for plain in [true, false] {
            a.opts.ascii = plain;
            for cols in 30..=260 {
                for rows in 8..=60 {
                    if !(matches!(rows, 8 | 13 | 14 | 20 | 33 | 51 | 60)
                        || matches!(cols, 30 | 40 | 46 | 70 | 90 | 120 | 150 | 256 | 260))
                    {
                        continue;
                    }
                    let lines = a.screen(cols, rows);
                    assert_eq!(lines.len(), rows);
                    assert!(lines.iter().all(|l| l.width() <= cols), "{cols}x{rows}");
                    assert!(lines.last().unwrap().to_string().contains("c"));
                    assert!(
                        lines.iter().any(|l| l.to_string().contains(if plain {
                            "> "
                        } else {
                            "▶ "
                        })),
                        "{cols}x{rows}"
                    );
                    if plain {
                        assert!(!lines.iter().any(|l| l
                            .to_string()
                            .contains(['┰', '┸', '┻', '╋', '┄', '┃', '━', '╸', '╺'])));
                    }
                }
            }
        }
    }
}

#[test]
fn home_moves_only_when_fresh_and_glows_only_in_truecolor() {
    let mut a = home_app(scene());
    a.home_view.rgb = true;
    assert!(a
        .screen(46, 33)
        .iter()
        .flat_map(|l| &l.spans)
        .all(|s| s.style.fg.is_none() && s.style.bg.is_none()));
    a.opts.color = true;
    a.home_view.rgb = true;
    let frames = |a: &mut App| {
        a.home_view.seconds = 0.;
        let first = a.screen(46, 33);
        a.home_view.seconds = 1.3;
        (first, a.screen(46, 33))
    };
    let glow = |lines: &[ratatui::text::Line]| {
        lines
            .iter()
            .flat_map(|l| &l.spans)
            .any(|s| s.style.bg.is_some())
    };
    let (x, y) = frames(&mut a);
    assert_eq!(
        x.iter().map(ToString::to_string).collect::<Vec<_>>(),
        y.iter().map(ToString::to_string).collect::<Vec<_>>()
    );
    assert_ne!(x, y);
    assert!(glow(&x));
    a.home_view.rgb = false;
    assert!(!glow(&a.screen(46, 33)));
    a.home_view.rgb = true;
    a.opts.anim = false;
    let (x, y) = frames(&mut a);
    assert_eq!(x, y);
    a.opts.anim = true;
    a.apply(Err("bad read".into()));
    let (x, y) = frames(&mut a);
    assert_eq!(x, y);
    assert!(!glow(&x));
    assert!(x[4].to_string().contains("bad read"));
    a.error = None;
    a.last_ok = None;
    let (x, y) = frames(&mut a);
    assert_eq!(x, y);
    assert!(!glow(&x));
    a.snap = None;
    a.apply(Err("amesh hub response incomplete: outcome unknown".into()));
    assert_eq!(screen_text(&mut a, 46, 33)[1], "hub response incomplete");
}

#[test]
fn home_light_palette_keeps_user_colours() {
    use ratatui::style::Color;
    let file = std::env::temp_dir().join(format!("home-theme-{}.json", std::process::id()));
    std::fs::write(&file, r##"{"done":"#112233"}"##).unwrap();
    let t = theme::Theme::base([120, 140, 141]).with(theme::Theme::load(&file).unwrap());
    std::fs::remove_file(file).unwrap();
    assert_eq!(t.done, Color::Rgb(17, 34, 51));
    assert_eq!(t.run, Color::Rgb(0, 126, 178));
    assert_eq!(theme::Theme::base([120, 140, 140]), theme::Theme::default());
}

#[test]
fn home_does_not_hide_a_working_peers_queue() {
    use crate::wire::{Delivery, DeliveryCondition, Stuck};
    let mut s = scene();
    s.roster[2].delivery = Some(Delivery {
        condition: DeliveryCondition::NoPush,
        awaiting_confirmation: 0,
        stuck: Some(Stuck {
            since: 120,
            count: 2,
        }),
    });
    let mut a = home_app(s);
    let show = |app: &mut App| screen_text(app, 46, 33).join("\n");
    assert!(show(&mut a).contains("2 messages have not reached codex"));
    a.key(KeyCode::Down);
    assert!(show(&mut a).contains("no push connection"));
    a.key(KeyCode::Enter);
    assert!(!a.home_view.opened);
}

#[test]
fn home_prompt_opens_only_when_there_is_more_to_say() {
    let mut s = scene();
    s.jobs.truncate(1);
    let mut a = home_app(s.clone());
    for (reason, more) in [
        ("Allow?".to_string(), false),
        ("Please confirm ".repeat(12), true),
    ] {
        s.roster[0].liveness = Some(Liveness::Wait {
            since: 900,
            reason: Some(reason),
        });
        a.apply(Ok(s.clone()));
        let before = screen_text(&mut a, 46, 33);
        a.key(KeyCode::Enter);
        let after = screen_text(&mut a, 46, 33);
        assert_eq!(a.home_view.opened, more);
        assert_eq!(after != before, more);
        a.key(KeyCode::Esc);
        assert_eq!(screen_text(&mut a, 46, 33), before);
    }
}

#[test]
fn home_flashes_only_on_a_change_of_kind() {
    let mut s = scene();
    s.jobs.truncate(1);
    s.jobs.push(job("Other", "running", &[], 900));
    let mut a = home_app(s.clone());
    a.opts.color = true;
    a.home_view.rgb = true;
    let flash = |app: &mut App| {
        app.screen(46, 33)
            .into_iter()
            .find(|l| l.to_string().contains("Check the installer"))
            .unwrap()
            .spans
            .iter()
            .any(|s| s.style.bg.is_some())
    };
    assert!(!flash(&mut a));
    s.jobs[0].state = "queued".into();
    a.apply(Ok(s.clone()));
    assert!(flash(&mut a));
    a.home_view.seconds = 0.5;
    a.apply(Ok(s));
    assert!(flash(&mut a));
    a.home_view.seconds = 0.91;
    assert!(!flash(&mut a));
}

#[test]
fn home_only_a_selected_ask_follows_the_asks_key() {
    let mut s = scene();
    s.asks.push(Ask {
        text: "First".into(),
        ..single_ask("boss", "a", "a")
    });
    s.asks.push(Ask {
        text: "Second".into(),
        correlation_id: "ask-2".into(),
        ..single_ask("boss", "b", "b")
    });
    let mut a = home_app(s);
    a.screen(46, 33);
    for _ in 0..4 {
        a.key(KeyCode::Down);
    }
    a.key(KeyCode::Char('a'));
    assert!(a.asks && a.reading.is_none());
    assert_eq!(a.ask_sel.as_deref(), Some("ask-2"));
}

#[test]
fn home_counts_take_priority_over_presence() {
    let mut s = scene();
    s.jobs.push(job("Queued", "queued", &[], 3));
    let mut app = home_app(s);
    let row = &screen_text(&mut app, 46, 14)[4];
    assert!(row.ends_with("1 running, 1 queued, 1 done"), "{row}");
    assert!(screen_text(&mut app, 90, 12)[1].ends_with("3 agents, none working"));
}

#[test]
fn home_keeps_active_gaps_before_old_results() {
    let mut s = scene();
    for i in 0..3 {
        s.jobs.push(job(&format!("work-{i}"), "running", &[], i));
    }
    for i in 0..6 {
        s.jobs.push(job(&format!("done-{i}"), "done", &[], i));
    }
    let mut app = home_app(s);
    let lines = screen_text(&mut app, 46, 33);
    let heads: Vec<_> = lines
        .iter()
        .enumerate()
        .skip(6)
        .filter_map(|(n, l)| (l.contains("├─") || l.contains("└─")).then_some(n))
        .collect();
    assert_eq!(heads.len(), 6, "{lines:?}");
    for n in heads.iter().take(6).skip(1) {
        assert_eq!(lines[n - 1].trim(), "│");
    }
    assert!(lines[31].contains("more below"), "{lines:?}");
    for _ in 0..12 {
        app.key(KeyCode::Down);
    }
    let bottom = screen_text(&mut app, 46, 33);
    assert!(
        bottom
            .iter()
            .any(|line| line.contains("▶ Check the installer")),
        "{bottom:?}"
    );
}

#[test]
fn home_preview_preserves_lines_without_failure_prefix() {
    let mut app = home_app(scene());
    app.screen(46, 33);
    app.key(KeyCode::Enter);
    let lines = screen_text(&mut app, 46, 33);
    let at = lines
        .iter()
        .position(|l| l.ends_with("the frozen patch does not apply"))
        .unwrap();
    assert!(!lines[at].contains("FAILED:") && lines[at + 1].ends_with("second"));
}

#[test]
fn home_idle_needs_a_minute_for_jobs_and_questions() {
    let mut s = scene();
    s.jobs = vec![s.jobs.remove(2)];
    let idle = Progress::Idle {
        since: 941,
        why: IdleWhy::TurnEnded,
    };
    s.jobs[0].progress.as_mut().unwrap().state = Some(idle.clone());
    s.asks.push(Ask {
        text: "Question".into(),
        state: Some(crate::wire::AskState::Open { progress: idle }),
        ..single_ask("boss", "reader", "reader")
    });
    let mut app = home_app(s.clone());
    let lines = screen_text(&mut app, 30, 20);
    assert!(lines[3].contains("2 running"), "{lines:?}");
    s.captured_at += 1;
    app.apply(Ok(s));
    let lines = screen_text(&mut app, 30, 20);
    assert!(lines[3].contains("2 need you"), "{lines:?}");
    for who in ["pi", "reader"] {
        assert!(lines
            .iter()
            .any(|l| l.contains(&format!("{who} idle for 1 min"))));
    }
}

#[test]
fn home_a_short_idle_does_not_hide_a_minute_old_queue() {
    use crate::wire::{Delivery, DeliveryCondition, Stuck};
    let mut s = scene();
    s.jobs.clear();
    s.roster[0].delivery = Some(Delivery {
        condition: DeliveryCondition::Push,
        awaiting_confirmation: 0,
        stuck: Some(Stuck {
            count: 3,
            since: 941,
        }),
    });
    let mut app = home_app(s.clone());
    let view = |app: &mut App| screen_text(app, 46, 33).join("\n");
    assert!(!view(&mut app).contains("not reached"));
    s.captured_at += 1;
    s.asks.push(Ask {
        text: "Question".into(),
        state: Some(crate::wire::AskState::Open {
            progress: Progress::Idle {
                since: 942,
                why: IdleWhy::TurnEnded,
            },
        }),
        ..single_ask("boss", "mesh-pi", "mesh-pi")
    });
    app.apply(Ok(s.clone()));
    assert!(view(&mut app).contains("3 messages have not reached pi"));
    s.captured_at += 1;
    app.apply(Ok(s));
    assert!(!view(&mut app).contains("not reached"));
}

#[test]
fn home_x_moves_failures_by_end_time_and_keeps_the_cursor_in_place() {
    let mut s = scene();
    s.jobs.retain(|j| j.state == "failed" || j.state == "done");
    s.jobs[0].finished_at = Some(990);
    let mut older = job("Older failure", "failed", &[], 0);
    older.finished_at = Some(980);
    s.jobs.push(older);
    let mut a = home_app(s);
    let x = KeyCode::Char('x');
    let lines = screen_text(&mut a, 46, 33);
    assert!(lines[32].contains("x seen"), "{lines:?}");
    a.key(KeyCode::Enter);
    a.key(x);
    let lines = screen_text(&mut a, 46, 33);
    assert_eq!(a.wanted().detail, None);
    assert!(
        lines.iter().any(|l| l.contains("▶ Older failure"))
            && lines[4].contains("1 done, 1 failed"),
        "{lines:?}"
    );
    assert!(lines.iter().any(|l| l.contains("× Fix the registration")));
    a.key(x);
    let lines = screen_text(&mut a, 46, 33);
    assert!(lines[4].contains("1 done, 2 failed"), "{lines:?}");
    assert!(lines.iter().any(|l| l.contains("▶ Fix the registration")));
    assert!(
        lines
            .iter()
            .position(|l| l.contains("Check the installer"))
            .unwrap()
            < lines
                .iter()
                .position(|l| l.contains("Older failure"))
                .unwrap()
    );
    a.key(KeyCode::Enter);
    let text = screen_text(&mut a, 46, 33).join("\n");
    assert!(text.contains("second") && !text.contains("FAILED:"));
    a.key(x);
    let lines = screen_text(&mut a, 30, 20);
    assert!(
        lines[3].contains("1 needs you") && lines[4].contains("1 done, 1 failed"),
        "{lines:?}"
    );
}

#[test]
fn home_seen_is_local_to_one_failure_and_one_tui() {
    let mut s = scene();
    s.jobs = vec![s.jobs.pop().unwrap()];
    let mut a = home_app(s.clone());
    a.key(KeyCode::Char('x'));
    a.apply(Ok(s.clone()));
    a.home_view.clear();
    a.apply(Ok(s.clone()));
    let lines = screen_text(&mut a, 30, 20);
    assert!(lines[4].contains("1 failed"), "{lines:?}");
    assert!(screen_text(&mut home_app(s.clone()), 30, 20)[3].contains("1 needs you"));
    s.jobs[0].finished_at = Some(999);
    a.apply(Ok(s));
    assert!(screen_text(&mut a, 30, 20)[3].contains("1 needs you"));
}

#[test]
fn home_x_leaves_other_kinds_alone() {
    let mut s = scene();
    s.jobs.push(job("Next", "queued", &[], 0));
    s.jobs[0].finished_at = Some(999);
    s.jobs[0].result = Some("Two\nlines".into());
    let mut app = home_app(s);
    app.key(KeyCode::Char('x'));
    assert!(screen_text(&mut app, 30, 10)[1].contains("1 done, 1 failed"));
    for _ in 0..4 {
        app.screen(46, 33);
        app.key(KeyCode::Enter);
        let before = screen_text(&mut app, 46, 33);
        assert!(before[4].contains("1 failed"));
        app.key(KeyCode::Char('x'));
        assert_eq!(screen_text(&mut app, 46, 33), before);
        app.key(KeyCode::Down);
    }
}

#[test]
fn an_open_explanation_stays_on_its_peer() {
    let mut s = scene();
    s.jobs.clear();
    s.roster.truncate(1);
    s.roster[0].liveness = Some(Liveness::Wait {
        since: 900,
        reason: Some("Confirm the change ".repeat(15)),
    });
    let mut a = home_app(s.clone());
    screen_text(&mut a, 46, 33);
    let old = a.home_view.pick().cloned().unwrap();
    a.key(KeyCode::Enter);
    assert!(a.home_view.opened);
    s.jobs.push(job("urgent", "failed", &[], 999));
    a.apply(Ok(s));
    assert_eq!(a.home_view.open_pick(), Some(&old));
}

#[test]
fn a_direct_read_returns_to_the_opened_question() {
    let mut s = Snapshot {
        asks: vec![Ask {
            text: "Can we start?".into(),
            ..single_ask("lead", "peer", "peer")
        }],
        ..Default::default()
    };
    let mut a = home_app(s.clone());
    screen_text(&mut a, 46, 33);
    a.key(KeyCode::Enter);
    let old = a.reading.clone().unwrap();
    s.jobs.push(job("urgent", "failed", &[], 999));
    a.apply(Ok(s));
    a.key(KeyCode::Esc);
    assert_eq!(a.home_view.pick(), Some(&old));
}

#[test]
fn home_cells_match_the_text_renderer() {
    use ratatui::widgets::Paragraph;
    for (w, h, name) in [
        (29, 7, "needs"),
        (30, 8, "needs"),
        (46, 33, "running"),
        (91, 40, "odd"),
        (160, 40, "odd"),
        (256, 51, "needs"),
    ] {
        let mut a = home_app(day(name));
        a.opts.color = true;
        a.home_view.rgb = true;
        a.home_view.seconds = 2.45;
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        let lines = a.screen(w.into(), h.into());
        let expected = terminal
            .draw(|frame| frame.render_widget(Paragraph::new(lines), frame.area()))
            .unwrap()
            .buffer
            .clone();
        let frame = terminal.draw(|frame| draw(frame, &mut a)).unwrap();
        for (n, (old, new)) in expected
            .content
            .iter()
            .zip(&frame.buffer.content)
            .enumerate()
        {
            assert_eq!(
                (old.symbol(), old.style()),
                (new.symbol(), new.style()),
                "{name} at {n}"
            );
        }
    }
}

#[test]
fn a_cycle_keeps_each_job_once() {
    let mut s = Snapshot::default();
    for (id, dep) in [("One", "Two"), ("Two", "One"), ("Self", "Self")] {
        let mut j = job(id, "queued", &[dep], 0);
        j.dispatch_state = Some(DispatchState::Waiting {
            dependencies: j.depends_on.clone(),
        });
        s.jobs.push(j);
    }
    let mut a = home_app(s);
    let items = &a.home_view.items;
    let mut titles: Vec<_> = items.iter().map(|i| i.title.as_str()).collect();
    titles.sort_unstable();
    assert_eq!(titles, ["One", "Self", "Two"]);
    assert!(screen_text(&mut a, 46, 20)
        .iter()
        .any(|l| l.contains("   └─○")));
}

#[test]
fn a_seen_failure_takes_its_blocked_job_with_it() {
    let mut s = Snapshot::default();
    let blocked = |name, deps: &[&str]| {
        let mut j = job(name, "queued", deps, 1);
        j.dispatch_state = Some(DispatchState::Blocked {
            dependencies: j.depends_on.clone(),
            dependency: "Build".into(),
            reason: BlockReason::Failed,
        });
        j
    };
    s.jobs = vec![job("Build", "failed", &[], 0), blocked("Check", &["Build"])];
    let mut a = home_app(s.clone());
    a.key(KeyCode::Char('x'));
    assert!(screen_text(&mut a, 46, 12)[0].contains("1 blocked"));

    let mut announce = job("Announce", "queued", &["Ship"], 2);
    announce.dispatch_state = Some(DispatchState::Waiting {
        dependencies: announce.depends_on.clone(),
    });
    s.jobs
        .extend([blocked("Ship", &["Build", "Check"]), announce]);
    a.apply(Ok(s.clone()));
    let lines = screen_text(&mut a, 46, 12);
    assert!(lines[0].contains("3 blocked"), "{lines:?}");
    assert!(
        lines.iter().any(|l| l.starts_with("     └─○ Ship")),
        "{lines:?}"
    );

    s.jobs.push(job("Other", "queued", &[], 3));
    a.apply(Ok(s));
    let lines = screen_text(&mut a, 46, 12);
    assert!(lines[0].contains("4 queued"), "{lines:?}");
}
