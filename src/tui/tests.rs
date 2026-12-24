use crate::tui::input::{Act, Input, Mode};
use crate::tui::layout::{self, width};
use crate::tui::model::{self, Activity, Ask, Job, Peer, Snapshot};
use crate::tui::{asks, decoded, draw, feed, knowledge, send_clipboard, theme, App, Opts, Want};
use crate::wire::base64;
use crate::wire::{
    BlockReason, DispatchState, IdleWhy, JobAction, JobProgress, JobRelation, Liveness, Progress,
};
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::KeyCode;
use ratatui::style::Modifier;
use ratatui::Terminal;

mod asks_screen;

mod clipboard;
mod events_screen;
mod freshness;
mod golden_frames;
mod home_screen;
mod knowledge_page;
mod lists;
mod screens;
mod snapshot_compat;

fn job(id: &str, state: &str, deps: &[&str], created: u64) -> Job {
    Job {
        job_id: id.into(),
        title: id.into(),
        state: state.into(),
        assigned_peer: Some("cc".into()),
        depends_on: deps.iter().map(|d| d.to_string()).collect(),
        dispatch: true,
        created_at: Some(created),
        prompt: format!("prompt of {id}"),
        ..Default::default()
    }
}

fn s1() -> Snapshot {
    let mut jobs = vec![job("scope", "done", &[], 100)];
    for (i, (id, state)) in [
        ("func", "done"),
        ("perf", "running"),
        ("deliv", "done"),
        ("sec", "failed"),
        ("upg", "running"),
    ]
    .iter()
    .enumerate()
    {
        jobs.push(job(id, state, &["scope"], 101 + i as u64));
    }
    jobs.push(job(
        "synth",
        "queued",
        &["func", "perf", "deliv", "sec", "upg"],
        110,
    ));
    jobs.push(job("fix", "queued", &["synth"], 111));
    jobs.push(job("deploy", "queued", &["fix"], 112));
    Snapshot {
        captured_at: 1000,
        jobs,
        ..Default::default()
    }
}

/* s1 plus two jobs without dependencies, older than the chain */
fn mixed() -> Snapshot {
    let mut snap = s1();
    snap.jobs.push(job("lint", "running", &[], 50));
    snap.jobs.push(job("docs", "done", &[], 60));
    snap
}

pub(super) fn day(name: &str) -> Snapshot {
    let text = match name {
        "needs" => include_str!("tests/days/needs.json"),
        "running" => include_str!("tests/days/running.json"),
        "done" => include_str!("tests/days/done.json"),
        "many" => include_str!("tests/days/many.json"),
        "quiet" => include_str!("tests/days/quiet.json"),
        "odd" => include_str!("tests/days/odd.json"),
        "waits" => include_str!("tests/days/waits.json"),
        "left" => include_str!("tests/days/left.json"),
        _ => unreachable!(),
    };
    decoded(serde_json::from_str(text).unwrap()).unwrap().1
}
pub(super) fn app_with(snap: Snapshot) -> App {
    let mut app = App::new(Opts {
        circle: None,
        ascii: false,
        color: false,
        anim: true,
        theme: Default::default(),
    });
    app.home = false;
    app.apply(Ok(snap));
    app
}

fn screen_text(app: &mut App, cols: usize, rows: usize) -> Vec<String> {
    app.screen(cols, rows)
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

fn doing(id: &str, state: &str, since: u64, reason: Option<&str>) -> Peer {
    Peer {
        peer_id: id.into(),
        name: id.into(),
        status: "online".into(),
        activity: Some(Activity {
            state: state.into(),
            since,
            reason: reason.map(Into::into),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn peer(id: &str, status: &str, state: Option<&str>) -> Peer {
    Peer {
        peer_id: id.into(),
        name: id.into(),
        status: status.into(),
        activity: state.map(|s| Activity {
            state: s.into(),
            ..Default::default()
        }),
        liveness: state.map(|s| match s {
            "work" => crate::wire::Liveness::Work { since: 0 },
            "wait" => crate::wire::Liveness::Wait {
                since: 0,
                reason: None,
            },
            "idle" => crate::wire::Liveness::Idle { since: 0 },
            _ => crate::wire::Liveness::Unknown,
        }),
        ..Default::default()
    }
}

fn with_roster(mut snap: Snapshot, roster: Vec<Peer>) -> Snapshot {
    snap.capabilities.peer_activity = true;
    snap.capabilities.roster = true;
    snap.roster = roster;
    snap
}

const CC: &str = "openhitls-sm2-opt-claude-code";
const CODEX: &str = "openhitls-sm2-opt-codex";
const PI: &str = "openhitls-sm2-opt-pi";
const PI2: &str = "openhitls-sm2-opt-pi-2";

fn lone(cid: &str, from: &str, to: &str, opened_at: Option<u64>) -> Ask {
    Ask {
        correlation_id: cid.into(),
        from_peer: from.into(),
        to_peer: to.into(),
        to_peer_id: to.into(),
        open: true,
        opened_at,
        text: format!("question {cid}"),
        ..Default::default()
    }
}

fn closed(mut ask: Ask, at: u64, by: &str, failed: bool, reply: &str) -> Ask {
    ask.open = false;
    ask.closed_at = Some(at);
    ask.closed_by = (!by.is_empty()).then(|| by.into());
    ask.failed = failed;
    ask.reply = Some(reply.into());
    ask
}

/* asks and the peers they name, who are the view's own peers, as a hub with ask_list sends
them */
fn with_asks(mut snap: Snapshot, asks: Vec<Ask>, peers: Vec<Peer>) -> Snapshot {
    snap.capabilities.ask_list = true;
    snap.capabilities.peer_activity = true;
    snap.capabilities.roster = true;
    snap.asks.extend(asks);
    snap.roster.extend(peers.iter().cloned());
    snap.peers.extend(peers);
    snap
}

fn stamp(
    mut ask: Ask,
    state: crate::wire::AskState,
    actions: Vec<crate::wire::AskAction>,
    just: Option<bool>,
) -> Ask {
    ask.open = matches!(state, crate::wire::AskState::Open { .. });
    ask.state = Some(state);
    ask.actions = Some(actions);
    ask.closed_just_now = just;
    ask
}

/* the fan-out of the design: one question to three peers; codex has answered, pi's turn
ended without an answer */
fn fan_out() -> Snapshot {
    use crate::wire::{AskAction, AskOutcome, AskState, IdleWhy, Liveness, Progress};
    let mut snap = with_asks(
        Snapshot {
            captured_at: 1000,
            ..Default::default()
        },
        vec![
            stamp(
                lone("ask-1223c9e0", CC, PI2, Some(820)),
                AskState::Open {
                    progress: Progress::Work { since: 830 },
                },
                vec![],
                None,
            ),
            stamp(
                lone("ask-a3a07b51", CC, PI, Some(820)),
                AskState::Open {
                    progress: Progress::Idle {
                        since: 940,
                        why: IdleWhy::TurnEnded,
                    },
                },
                vec![AskAction::Nudge { to: PI.into() }],
                None,
            ),
            stamp(
                closed(
                    lone("ask-a904f2d6", CC, CODEX, Some(820)),
                    950,
                    "recipient",
                    false,
                    "2 findings, both fixed",
                ),
                AskState::Closed {
                    outcome: AskOutcome::AckedOk,
                    failed_effective: false,
                },
                vec![],
                Some(false),
            ),
        ],
        vec![
            doing(CC, "idle", 830, None),
            doing(CODEX, "idle", 950, None),
            doing(PI, "idle", 940, None),
            doing(PI2, "work", 830, None),
        ],
    );
    for peer in snap.peers.iter_mut().chain(snap.roster.iter_mut()) {
        peer.liveness = Some(match peer.peer_id.as_str() {
            PI2 => Liveness::Work { since: 830 },
            CODEX => Liveness::Idle { since: 950 },
            PI => Liveness::Idle { since: 940 },
            _ => Liveness::Idle { since: 830 },
        });
    }
    /* every sender here is a peer of the view whose name is its id, as the hub resolves it */
    for ask in snap.asks.iter_mut() {
        ask.from_peer_id = Some(ask.from_peer.clone());
    }
    snap
}

fn with_lone_asks(snap: Snapshot) -> Snapshot {
    with_asks(
        snap,
        vec![
            lone("ask-1223c9e0", CC, PI2, Some(820)),
            lone("ask-a3a07b51", CC, PI, Some(820)),
        ],
        vec![doing(PI2, "work", 830, None), doing(PI, "work", 830, None)],
    )
}

fn copy_app() -> App {
    let mut app = app_with(sample());
    app.sel = Some("j".into());
    app
}

fn reached(id: &str, push: bool, queued: usize) -> Peer {
    Peer {
        push,
        queued,
        ..peer(id, "online", Some("idle"))
    }
}

fn marked(
    id: &str,
    condition: crate::wire::DeliveryCondition,
    stuck: Option<(usize, u64)>,
) -> Peer {
    let mut peer = reached(id, true, 0);
    peer.liveness = Some(crate::wire::Liveness::Idle { since: 0 });
    peer.delivery = Some(crate::wire::Delivery {
        awaiting_confirmation: 0,
        condition,
        stuck: stuck.map(|(count, since)| crate::wire::Stuck { count, since }),
    });
    peer
}

fn ev(seq: u64, kind: &str, from: &str, to: &str, body: &str) -> model::Event {
    let asked = kind == "ask" || kind == "ack";
    model::Event {
        seq: Some(seq),
        at: Some(1000 + seq),
        kind: kind.into(),
        from_peer: from.into(),
        to_peer: to.into(),
        correlation_id: if asked {
            format!("ask-{seq:08}")
        } else {
            String::new()
        },
        text: if kind == "ask" {
            body.into()
        } else {
            String::new()
        },
        message: (kind != "ask").then(|| body.into()),
        ..Default::default()
    }
}

fn unnumbered(text: &str) -> model::Event {
    model::Event {
        kind: "notify".into(),
        from_peer: "cc".into(),
        to_peer: "pi".into(),
        message: Some(text.into()),
        ..Default::default()
    }
}

fn single_ask(from: &str, to_id: &str, to_name: &str) -> Ask {
    Ask {
        correlation_id: "ask-1".into(),
        from_peer: from.into(),
        to_peer: to_name.into(),
        to_peer_id: to_id.into(),
        open: true,
        opened_at: Some(820),
        ..Default::default()
    }
}
fn sample() -> Snapshot {
    Snapshot {
        captured_at: 1000,
        jobs: vec![Job {
            job_id: "j".into(),
            title: "review".into(),
            state: "running".into(),
            assigned_peer: Some("codex".into()),
            worker: Some("codex".into()),
            ask_id: Some("ask-1".into()),
            relation: Some(JobRelation::Open),
            progress: Some(JobProgress {
                state: Some(Progress::Idle {
                    since: 940,
                    why: IdleWhy::TurnEnded,
                }),
                busy: false,
            }),
            prompt: "check the patch".into(),
            actions: Some(vec![
                JobAction::Nudge { to: "codex".into() },
                JobAction::Resend,
            ]),
            ..Default::default()
        }],
        asks: vec![Ask {
            correlation_id: "ask-1".into(),
            from_peer: "boss".into(),
            to_peer: "codex".into(),
            to_peer_id: "codex".into(),
            opened_at: Some(820),
            open: true,
            ..Default::default()
        }],
        ..Default::default()
    }
}
