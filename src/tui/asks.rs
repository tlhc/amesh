use super::{
    home::{age, Item, Kind::*, Pick},
    layout::{self, short},
    model::{Ask, Snapshot},
    tube::{mix, Canvas},
    App,
};
use crate::wire::{AskAction, AskState, Progress};
/* the asks no job points at, as the screen lists them: those whose recipient is at a prompt,
then idle, the longest stalled on top; then those whose recipient left or is offline, then the
other open ones, the oldest on top and those from before the hub kept the time last; then the
closed, the latest first */
pub(crate) fn order(snap: &Snapshot) -> Vec<&Ask> {
    let mut asks = snap.asks_outside_jobs();
    let key = |ask: &Ask| {
        let (class, at) = match &ask.state {
            _ if !ask.open => (4, ask.closed_at.map(|t| u64::MAX - t)),
            Some(AskState::Open {
                progress: Progress::Wait { since, .. },
            }) => (0, Some(*since)),
            Some(AskState::Open {
                progress: Progress::Idle { since, .. },
            }) => (1, Some(*since)),
            _ if needs(ask) => (2, ask.opened_at),
            _ => (3, ask.opened_at),
        };
        (class, at.is_none(), at)
    };
    asks.sort_by(|a, b| {
        key(a)
            .cmp(&key(b))
            .then_with(|| a.correlation_id.cmp(&b.correlation_id))
    });
    asks
}

/* an open ask a person must act on: its recipient at a prompt, idle, gone or offline, the
classes asks::order lists first */
fn needs(ask: &Ask) -> bool {
    matches!(
        ask.state,
        Some(AskState::Open {
            progress: Progress::Wait { .. }
                | Progress::Idle { .. }
                | Progress::Gone
                | Progress::Offline,
        })
    )
}
pub(crate) fn failed(ask: &Ask) -> bool {
    matches!(
        ask.state,
        Some(AskState::Closed {
            failed_effective: true,
            ..
        })
    )
}
pub(crate) fn commands(ask: &Ask) -> Vec<(&'static str, String)> {
    let mut commands = Vec::new();
    for action in ask.actions.iter().flatten() {
        let mut command = match action {
            AskAction::CloseLeft => format!(
                "amesh peer ack {} --failed true --message {}",
                layout::quote(&ask.correlation_id),
                layout::quote("recipient left")
            ),
            AskAction::Nudge { to } => format!(
                "amesh peer notify {} {}",
                layout::quote(to),
                layout::quote(&format!(
                    "ask {} waits for your ack",
                    short(&ask.correlation_id)
                ))
            ),
            AskAction::Unknown => continue,
        };
        let key_name = match action {
            AskAction::CloseLeft => "close",
            _ => "nudge",
        };
        command.retain(|c| !c.is_control());
        commands.push((key_name, command));
    }
    commands
}

pub(super) fn sender<'a>(a: &'a Ask, pre: &str) -> &'a str {
    if a.from_peer_id.is_none() || a.from_peer.is_empty() {
        "someone"
    } else {
        layout::brief(&a.from_peer, pre)
    }
}

pub(super) fn rows(app: &App, s: &Snapshot) -> Vec<Item> {
    let pre = layout::prefix(s);
    let open: std::collections::HashMap<_, _> = app
        .home_view
        .items
        .iter()
        .filter_map(|i| match &i.id {
            Pick::Ask(id) => Some((id, i)),
            _ => None,
        })
        .collect();
    order(s)
        .into_iter()
        .map(|a| {
            let d = s
                .ask_detail
                .as_ref()
                .filter(|d| d.correlation_id == a.correlation_id);
            let title = d.map_or(&a.text, |d| &d.text).clone();
            let at = a.opened_at.unwrap_or(s.captured_at);
            let (kind, meta, note, mark) = if let Some(i) = open.get(&a.correlation_id) {
                let state = if i.kind == Wait {
                    i.meta
                        .strip_prefix(layout::brief(&a.to_peer, pre))
                        .unwrap_or(&i.meta)
                        .trim()
                        .trim_start_matches("is ")
                        .to_string()
                } else {
                    format!("{} so far", age(s.captured_at.saturating_sub(at)))
                };
                (i.kind, state, String::new(), i.mark)
            } else {
                let reply = d
                    .and_then(|d| d.reply.as_deref())
                    .or(a.reply.as_deref())
                    .filter(|r| !r.is_empty())
                    .unwrap_or("closed without an answer");
                if failed(a) {
                    (
                        Fail,
                        String::new(),
                        reply.strip_prefix("FAILED:").unwrap_or(reply).trim().into(),
                        '×',
                    )
                } else {
                    (Done, String::new(), reply.into(), '✓')
                }
            };
            Item {
                id: Pick::Ask(a.correlation_id.clone()),
                kind,
                title,
                at,
                meta,
                note,
                mark,
                word: "",
                behind: Vec::new(),
                flash: None,
                route: Default::default(),
            }
        })
        .collect()
}

impl Canvas {
    pub(super) fn cable(&mut self, y: usize, i: &Item, from: &str, to: &str, order: usize) {
        let t = &self.theme.clone();
        let room = (self.w - 14) / 2;
        let a = layout::fit(from, room);
        let b = layout::fit(to, room);
        let x = 6 + layout::width(&a);
        let end = self.w - 1 - layout::width(&b);
        let size = end - x - 1;
        let cut = (size * 2 / 3).min(size - 4);
        let open = matches!(i.kind, Wait | Run);
        self.put(y, 5, &a, |_| if open { t.title } else { t.dim }, open);
        self.put(
            y,
            end,
            &b,
            |_| match i.kind {
                Wait => t.wait,
                Run => t.run,
                _ => t.dim,
            },
            open,
        );
        for k in 0..size {
            let (ch, color) = match i.kind {
                Wait => {
                    let ch = if k == cut {
                        "╸"
                    } else if k == cut + 3 {
                        "╺"
                    } else if k > cut && k < cut + 3 {
                        " "
                    } else {
                        "━"
                    };
                    (
                        ch,
                        mix(t.wait, self.back, if k <= cut { 0.1 } else { 0.62 }),
                    )
                }
                Run => {
                    let gap = (self.t * 20. + order as f64 * 17.) % (size + 16) as f64 - k as f64;
                    let ray = if gap >= 0. { (-gap / 5.).exp() } else { 0. };
                    self.glow(y, x + k, t.run, 0.35 * ray);
                    (
                        "━",
                        mix(mix(t.run, t.near, k as f64 / size as f64), t.title, ray),
                    )
                }
                _ => {
                    let ray = i.flash.filter(|_| self.active).map_or(0., |at| {
                        let pos = 1. - (self.t - at) / 1.6;
                        if pos > 0. {
                            (-(k as f64 - pos * size as f64).abs() / 3.).exp()
                        } else {
                            0.
                        }
                    });
                    (
                        "─",
                        mix(if i.failed() { t.fail } else { t.dim }, t.done, ray),
                    )
                }
            };
            self.put(y, x + k, ch, |_| color, open)
        }
    }
}
