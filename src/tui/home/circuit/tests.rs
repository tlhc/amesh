use super::*;
use crate::tui::tests::{app_with, day};

fn home(s: model::Snapshot) -> App {
    let mut app = app_with(s);
    app.home = true;
    app.home_view.rgb = true;
    app.opts.color = true;
    app
}

#[test]
fn axis_pins_now_and_limits_short_stretches() {
    let empty = Axis::new(&[(5000, 5000)], 10, 90);
    assert_eq!(empty.left, 90);
    let short = Axis::new(&[(4960, 5000), (5000, 5000)], 10, 90);
    assert_eq!(short.at(4960), 88);
    assert_eq!(short.at(5000), 90);
    let split = Axis::new(&[(0, 120), (1020, 1140)], 5, 200);
    assert_eq!(split.at(1020) - split.at(120), 9);
    assert_eq!(split.at(200), split.at(120) + 5);
}
#[test]
fn many_folds_shrink_then_merge() {
    let spans: Vec<_> = (0..15).map(|k| (2000 * k, 2000 * k + 300)).collect();
    let axis = Axis::new(&spans, 5, 165);
    assert_eq!(axis.parts.len(), 15);
    assert_eq!(axis.at(2000) - axis.at(300), 3);
    let axis = Axis::new(&spans, 5, 45);
    assert_eq!(axis.parts.len(), 1);
}
#[test]
fn missing_future_and_reversed_ends() {
    let s = day("odd");
    let now = s.captured_at;
    let a = home(s);
    let route = |start: &str| {
        &a.home_view
            .items
            .iter()
            .find(|i| i.title.starts_with(start))
            .unwrap()
            .route
    };
    for title in ["Tab", "Ends before"] {
        let r = route(title);
        assert!(r.draw && r.start == r.end);
    }
    assert_eq!(route("Ends tomorrow").end, Some(now));
    for title in ["Running since", "No times"] {
        let r = route(title);
        assert!(!r.draw && r.start.is_none());
    }
    for title in ["A state", "Never sent", "Nobody"] {
        assert!(!route(title).draw);
    }
    assert_eq!(route("Its worker").who, "demo-pi");
}
#[test]
fn long_wait_does_not_compress_recent_work() {
    let mut s = day("left");
    let now = s.captured_at;
    s.jobs.retain(|j| j.state == "running");
    s.jobs[0].created_at = Some(now - 2 * DAY);
    s.asks.clear();
    let a = home(s);
    let spans = &a.home_view.day.spans;
    assert_eq!(spans, &[(now - DAY, now - DAY), (now, now)]);
    assert_eq!(Axis::new(spans, 0, 100).parts.len(), 2);
}
#[test]
fn junctions_keep_the_horizontal_in_front() {
    let mut cells = [Wire::default(); 25];
    let mut v = Segment {
        item: None,
        a: 1,
        b: 3,
        y: 2,
        home: 0,
        tone: Color::Reset,
        chosen: false,
    };
    v.draw(&mut cells, 5, 0, false);
    v.draw(&mut cells, 5, 0, true);
    assert_eq!(JOINT[cells[1].arms as usize], '┰');
    assert_eq!(JOINT[cells[11].arms as usize], '┗');
    v.y = 4;
    v.a = 2;
    v.draw(&mut cells, 5, 1, true);
    assert_eq!(cells[12].segment, 0);
    assert_eq!(JOINT[cells[12].arms as usize], '━');
    v.a = 1;
    v.draw(&mut cells, 5, 1, true);
    assert_eq!(JOINT[cells[11].arms as usize], '┣');
}
#[test]
fn lanes_and_colours_survive_reordering_and_return() {
    let mut s = day("left");
    let mut a = home(s.clone());
    let order = |a: &App| {
        a.home_view
            .day
            .agents
            .iter()
            .map(|p| (p.name.clone(), p.state))
            .collect::<Vec<_>>()
    };
    let first = order(&a);
    let colors = a.home_view.day.colors.clone();
    assert_eq!(first[0].0, "claude");
    assert_eq!(first[3], ("pi-2".into(), "left the hub"));
    assert_eq!(first[4], ("atlas".into(), "free"));
    s.roster.reverse();
    s.peers.reverse();
    s.jobs.reverse();
    a.apply(Ok(s.clone()));
    assert_eq!(order(&a), first);
    let mut other = s.roster[0].clone();
    other.peer_id = "aaa".into();
    other.name = "demo-claude".into();
    a.apply(Ok(model::Snapshot {
        roster: vec![other.clone()],
        ..Default::default()
    }));
    s.roster.push(other);
    a.apply(Ok(s));
    assert_eq!(order(&a)[0].0, "claude-code");
    for (id, n) in colors {
        assert_eq!(a.home_view.day.colors[&id], n)
    }
}
#[test]
fn crowd_keeps_senders_dots_and_attention() {
    let mut s = day("many");
    let mut a = home(s.clone());
    assert_eq!(a.home_view.day.rest, 2);
    s.jobs.clear();
    s.asks.clear();
    a.apply(Ok(s.clone()));
    assert_eq!(a.home_view.day.agents.len(), 6);
    let mut q = day("done").asks.remove(0);
    q.to_peer_id = s.roster[13].peer_id.clone();
    s.asks.push(q);
    s.roster[8].liveness = Some(Liveness::Work { since: 1 });
    s.roster[9].liveness = Some(Liveness::Wait {
        since: 1,
        reason: None,
    });
    a.apply(Ok(s));
    let d = &a.home_view.day;
    assert!(d.free);
    assert_eq!(d.agents.len(), 3);
    assert!(d.agents.iter().any(|a| a.id == d.dots[0].0));
}
#[test]
fn chosen_title_wins_over_an_overlapping_loop() {
    let mut s = day("done");
    s.jobs.truncate(1);
    s.asks.clear();
    let mut job = s.jobs[0].clone();
    job.job_id = "chosen".into();
    job.title = "Chosen title occupies this stretch".into();
    job.finished_at = Some(job.finished_at.unwrap() + 1);
    s.jobs.push(job);
    let mut a = home(s);
    let rows = a.screen(180, 40);
    let lane = rows
        .iter()
        .take(20)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        lane.contains("Chosen title occupies this stretch") && !lane.contains("Draft the import"),
        "{lane}"
    );
}
#[test]
fn work_summary_drops_whole_parts() {
    let mut a = home(day("done"));
    let summary = |a: &App, n| {
        a.home_view
            .summary(a.snap.as_ref().unwrap().captured_at, n)
            .1
    };
    assert_eq!(summary(&a, 24), "10 jobs");
    assert_eq!(summary(&a, 45), "10 jobs, 4 h 15 min of work since 07:12");
    a.apply(Ok(day("needs")));
    a.key(KeyCode::Char('x'));
    assert!(summary(&a, 24).ends_with("1 failed"));
}
#[test]
fn resting_light_and_waits_set_the_redraw_rate() {
    let mut a = home(day("done"));
    for (time, fast) in [
        (0., true),
        (4.69, true),
        (4.7, false),
        (14.9, false),
        (15., true),
    ] {
        a.home_view.seconds = time;
        a.last_ok = Some(time);
        a.screen(150, 40);
        assert_eq!(a.moving_now, fast, "{time}");
    }
    a.screen(30, 10);
    assert!(!a.moving_now);
    let mut s = day("needs");
    s.jobs.retain(|j| j.state == "failed");
    s.asks.clear();
    a.apply(Ok(s));
    a.home_view.seconds += 1.;
    a.screen(150, 40);
    assert!(!a.moving_now);
    a.apply(Ok(day("running")));
    a.screen(150, 40);
    assert!(a.moving_now);
    a.opts.anim = false;
    a.screen(150, 40);
    assert!(!a.moving_now);
    a.opts.anim = true;
    a.home_view.rgb = false;
    let frame = a.screen(150, 40);
    a.home_view.seconds += 1.;
    assert_eq!(a.screen(150, 40), frame);
    assert!(!a.moving_now);
    a.home_view.rgb = true;
    a.apply(Err("offline".into()));
    a.screen(150, 40);
    assert!(!a.moving_now);
}
#[test]
fn palette_reserves_alerts_and_indexes_every_hue() {
    for t in [Theme::default(), Theme::base([255; 3])] {
        let indexed = t.clone().indexed();
        let colors: HashSet<_> = (0..6).map(|i| t.agent(i)).collect();
        assert_eq!(colors.len(), 6);
        assert!(!colors.contains(&t.fail) && !colors.contains(&t.wait));
        for i in 0..6 {
            assert!(matches!(indexed.agent(i), Color::Indexed(_)));
            assert_eq!(t.agent(i), t.agent(i + 6));
        }
    }
}

#[test]
fn only_jobs_are_counted_and_only_known_results_finish_the_day() {
    let mut s = day("running");
    s.jobs.clear();
    let mut a = home(s.clone());
    let summary = |a: &App| a.home_view.summary(s.captured_at, 90);
    assert_eq!(summary(&a).1, "5 min of work since 16:47");
    let mut odd = day("odd");
    odd.jobs.retain(|j| j.state == "paused");
    odd.asks.clear();
    a.apply(Ok(odd));
    assert_eq!(summary(&a).0, "ALL QUIET");
}

#[test]
fn quiet_and_queued_have_distinct_headlines() {
    let mut s = day("running");
    s.jobs.retain(|j| j.state == "queued");
    s.asks.clear();
    let mut a = home(s.clone());
    let screen = |a: &mut App| {
        a.screen(46, 12)
            .into_iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
    };
    let queued = screen(&mut a);
    assert!(queued[0].contains("2 queued") && !queued[1].contains("queued"));
    assert!(a.screen(46, 33)[1].to_string().contains("┱─╯ tasks │"));
    s.jobs.clear();
    a.apply(Ok(s));
    let quiet = screen(&mut a);
    assert!(quiet[0].contains("all quiet") && quiet[2].contains("Jobs and questions"));
}

#[test]
fn a_light_runs_along_the_headlines_tube() {
    let top = |a: &mut App, time| {
        a.home_view.seconds = time;
        a.last_ok = Some(time);
        a.screen(46, 33)[..3].to_vec()
    };
    for (name, lit, dark) in [("running", 2.9, 2.6), ("done", 15.3, 14.)] {
        let mut a = home(day(name));
        let still = top(&mut a, dark);
        let now = top(&mut a, lit);
        assert!(now[0] != still[0] && now[2] == still[2], "{name}");
        a.opts.anim = false;
        assert_eq!(top(&mut a, lit), still, "{name}");
        a.apply(Err("offline".into()));
        let dim = Some(a.opts.theme.dim);
        for span in top(&mut a, lit).iter().flat_map(|l| &l.spans) {
            assert!(span.content.trim().is_empty() || span.style.fg == dim);
        }
    }
}

#[test]
fn a_collision_keeps_long_names_for_the_whole_day() {
    let mut s = day("done");
    for name in ["demo-claude", "demo-claude-code-2"] {
        let mut p = s.roster[0].clone();
        p.name = name.into();
        p.peer_id = name.into();
        s.roster.push(p);
    }
    let a = home(s);
    assert!(a
        .home_view
        .day
        .agents
        .iter()
        .any(|a| a.name == "claude-code-2"));
}

#[test]
fn lanes_are_still_when_stale_or_too_small() {
    let mut a = home(day("running"));
    a.screen(30, 10);
    assert!(!a.moving_now);
    let count = "3 agents, 2 working";
    assert!(a.screen(80, 24)[5].to_string().contains(count));
    a.apply(Err("read failed".into()));
    assert!(!a.screen(80, 24)[5].to_string().contains(count));
    let before = a.screen(256, 51);
    a.home_view.seconds = 3.;
    a.last_ok = Some(3.);
    assert_eq!(before, a.screen(256, 51));
    assert!(!a.moving_now);
    assert!(before.iter().any(|l| l.to_string().contains("read failed")));
    assert!(!before
        .iter()
        .any(|l| l.to_string().contains("of work since")));
}

#[test]
fn labels_over_vertical_wires_use_the_titles_weight() {
    use ratatui::style::Modifier;
    let mut a = home(day("needs"));
    let rows = a.screen(256, 51);
    let label = &rows[9];
    assert!(label.to_string().contains("Which signing key"));
    assert!(label
        .spans
        .iter()
        .filter(|s| s.content.contains(char::is_alphabetic))
        .all(|s| !s.style.add_modifier.contains(Modifier::BOLD)));
}

#[test]
fn only_axis_and_work_total_stop_at_a_day() {
    let mut s = day("quiet");
    let now = s.captured_at;
    let mut j = day("done").jobs.remove(0);
    j.created_at = Some(now - DAY - 796);
    j.finished_at = Some(now - DAY + 44);
    s.jobs.push(j);
    let mut a = home(s);
    let rows = a
        .screen(160, 40)
        .into_iter()
        .map(|l| l.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rows.contains("14 min") && rows.contains("free for 3 days"),
        "{rows}"
    );
    assert!(rows.contains("44 s of work since 09:30"));
    assert_eq!(a.home_view.day.spans[0], (now - DAY, now - DAY + 44));
}

#[test]
fn an_unselected_failure_glows_until_seen() {
    let mut a = home(day("needs"));
    a.home_view.back = Color::Rgb(0, 0, 0);
    a.key(KeyCode::Down);
    a.key(KeyCode::Down);
    let glows = |a: &mut App| {
        let glow = mix(a.home_view.back, a.opts.theme.fail, 0.12);
        let rows = a.screen(256, 51);
        rows[13]
            .spans
            .iter()
            .any(|s| s.content.contains("━━━━") && s.style.bg == Some(glow))
    };
    assert!(glows(&mut a));
    a.key(KeyCode::Up);
    a.key(KeyCode::Up);
    a.key(KeyCode::Char('x'));
    assert!(!glows(&mut a));
}

#[test]
fn a_missing_peers_name_is_literal() {
    let mut s = day("running");
    s.jobs.retain(|j| j.state == "queued");
    s.jobs.truncate(1);
    s.jobs[0].dispatch_state = Some(crate::wire::DispatchState::NoPeer {
        name: "x-claude-code".into(),
    });
    let mut a = home(s);
    let rows = a
        .screen(160, 40)
        .into_iter()
        .map(|l| l.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rows.contains("there is no agent named x-claude-code"),
        "{rows}"
    );
}

#[test]
fn lost_prerequisites_need_the_user_but_not_the_worker() {
    use crate::wire::{BlockReason, DispatchState};
    for reason in [BlockReason::Cancelled, BlockReason::Deleted] {
        let mut s = day("waits");
        s.asks.clear();
        s.jobs.retain(|j| j.title == "Remove the old import screen");
        if let Some(DispatchState::Blocked { reason: r, .. }) = &mut s.jobs[0].dispatch_state {
            *r = reason;
        }
        let a = home(s);
        let h = &a.home_view;
        assert_eq!(h.summary(0, 80).0, "1 NEEDS YOU");
        assert!(!h.items[0].route.draw);
        assert!(
            !h.day
                .agents
                .iter()
                .find(|a| a.id == h.items[0].route.who)
                .unwrap()
                .needs
        );
    }
}
