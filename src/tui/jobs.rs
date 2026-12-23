use super::{
    home::{age, Home, Item, Kind::*},
    layout::{self, brief, fit, prefix},
    model::Job,
    tube::{capped, mix, Body, Canvas},
    Act, App, Chain, Color, KeyCode, Line, Pick, Snapshot,
};
use crate::wire::{BlockReason, DispatchState};
use std::collections::{HashMap, HashSet};

fn reached(c: &Chain, s: &Snapshot) -> usize {
    c.stages
        .iter()
        .rposition(|step| {
            step.iter()
                .any(|id| s.job(id).is_some_and(|j| j.state != "queued"))
        })
        .unwrap_or(0)
}

pub(super) fn next_steps<'a>(s: &Snapshot, groups: &'a [Chain]) -> HashSet<&'a str> {
    groups
        .iter()
        .filter_map(|c| c.stages.get(reached(c, s) + 1))
        .flatten()
        .map(String::as_str)
        .collect()
}

pub(super) fn queued(j: &Job, who: &str, next: bool) -> String {
    use DispatchState::*;
    match &j.dispatch_state {
        Some(Waiting { .. }) if next => format!("{who}, next"),
        Some(Ready { .. }) => format!("{who}, starts now"),
        Some(Blocked { reason, .. }) => match reason {
            BlockReason::Failed => "waits for a job that failed".into(),
            BlockReason::Cancelled => "waits for a job that was cancelled".into(),
            BlockReason::Deleted => "waits for a job that was deleted".into(),
            BlockReason::Unknown => format!("{who}, not started"),
        },
        Some(Held) => "on hold, give it to an agent again".into(),
        Some(Unassigned) => "no agent has it yet".into(),
        Some(NoPeer { name }) => format!("there is no agent named {name}"),
        Some(OtherCircle { .. }) => format!("{who} is in another circle"),
        _ => format!("{who}, not started"),
    }
}
pub(super) fn sort_groups(groups: &mut [Chain], s: &Snapshot, h: &Home) {
    let positions: HashMap<_, _> = h
        .items
        .iter()
        .enumerate()
        .filter_map(|(n, i)| match &i.id {
            Pick::Job(id) => Some((id.as_str(), n)),
            _ => None,
        })
        .collect();
    groups.sort_by_cached_key(|c| {
        let ids = c.stages.iter().flatten();
        let kind = ids
            .clone()
            .filter_map(|id| positions.get(id.as_str()).map(|n| h.items[*n].kind))
            .min();
        let newest = ids
            .filter_map(|id| s.job(id)?.created_at)
            .max()
            .unwrap_or_default();
        (c.loose, kind, u64::MAX - newest)
    });
    if let Some(c) = groups.last_mut().filter(|c| c.loose) {
        c.stages[0].sort_by_key(|id| positions.get(id.as_str()).copied());
    }
}

fn preferred(c: &Chain, h: &Home) -> String {
    h.items
        .iter()
        .find_map(|i| match &i.id {
            Pick::Job(id) if c.stage.contains_key(id) && !i.seen() => Some(id.clone()),
            _ => None,
        })
        .unwrap_or_else(|| c.stages[0][0].clone())
}

pub(super) fn search<'a>(
    rows: impl Iterator<Item = (&'a str, &'a str)>,
    at: Option<&str>,
    d: i32,
    query: &str,
) -> Option<String> {
    let rows: Vec<_> = rows.collect();
    let query = query.to_lowercase();
    let n = rows.len();
    let pos = rows.iter().position(|(id, _)| Some(*id) == at).unwrap_or(0);
    (0..n)
        .map(|k| match d {
            0 => k,
            1 => (pos + k + 1) % n,
            _ => (pos + n - k - 1) % n,
        })
        .map(|i| rows[i])
        .find(|(id, text)| {
            id.to_lowercase().contains(&query) || text.to_lowercase().contains(&query)
        })
        .map(|(id, _)| id.into())
}

impl App {
    fn group(&self) -> usize {
        self.groups
            .iter()
            .position(|c| self.sel.as_ref().is_some_and(|id| c.stage.contains_key(id)))
            .unwrap_or(0)
    }
    pub(super) fn jobs_key(&mut self, code: KeyCode) -> Act {
        let act = self.input.key(code);
        if matches!(act, Act::Jobs | Act::Asks | Act::Events | Act::Knowledge) {
            self.open_tab(act);
            return act;
        }
        let group = self.group();
        let Some(c) = self.groups.get(group) else {
            match act {
                Act::Open(false) => self.go_home(),
                Act::Find(_) => self.copied = Some((std::time::Instant::now(), "no match".into())),
                _ => (),
            }
            return act;
        };
        let before = self.sel.clone();
        match act {
            Act::Open(false) if self.preview => self.preview = false,
            Act::Open(false) => self.go_home(),
            Act::Open(true) => {
                if let Some(i) = self.sel.as_deref().and_then(|id| self.home_view.job(id)) {
                    if self.preview || !self.can_preview {
                        self.reading = Some(i.id.clone());
                        self.scroll = 0;
                    } else {
                        self.preview = true;
                    }
                }
            }
            Act::Move(d) => {
                let ids = c.topo();
                let pos = ids
                    .iter()
                    .position(|id| Some(id) == self.sel.as_ref())
                    .unwrap_or(0);
                self.sel =
                    Some(ids[pos.saturating_add_signed(d as isize).min(ids.len() - 1)].clone());
            }
            Act::Chain(d) => {
                let next = (group as i32 + d).rem_euclid(self.groups.len() as i32) as usize;
                self.sel = Some(preferred(&self.groups[next], &self.home_view));
            }
            Act::Timeline => self.timeline = !self.timeline,
            Act::Find(d) => {
                let rows = self
                    .groups
                    .iter()
                    .flat_map(|g| g.stages.iter().flatten())
                    .filter_map(|id| Some((id.as_str(), self.home_view.job(id)?.title.as_str())));
                if let Some(id) = search(rows, self.sel.as_deref(), d, &self.input.query) {
                    self.copied = None;
                    self.sel = Some(id)
                } else {
                    self.copied = Some((std::time::Instant::now(), "no match".into()));
                }
            }
            _ => (),
        }
        if self.sel != before {
            self.preview = false;
            if group != self.group() {
                self.changed = Some(self.home_view.seconds);
            }
        }
        act
    }

    pub(super) fn jobs_screen(&mut self, cols: usize, rows: usize) -> Vec<Line<'static>> {
        let mut canvas = Canvas::new(self, cols, rows);
        let Some(s) = &self.snap else {
            canvas.waiting(self);
            return canvas.lines();
        };
        let group = self.group();
        let Some(c) = self.groups.get(group) else {
            canvas.header("NO JOBS", false, false, false);
            canvas.facts("", "");
            canvas.message("Jobs your agents give each other show up here.");
            return canvas.lines();
        };
        let h = &self.home_view;
        let selected = self.sel.get_or_insert_with(|| preferred(c, h));
        let ids = c.topo();
        let jobs: Vec<_> = ids
            .iter()
            .filter_map(|id| Some((s.job(id)?, h.job(id)?)))
            .collect();
        let items: Vec<_> = jobs.iter().map(|(_, i)| *i).collect();
        if items.is_empty() {
            return canvas.lines();
        }
        let sel = jobs
            .iter()
            .position(|(j, _)| j.job_id == *selected)
            .unwrap_or(0);
        let count = |kind| items.iter().filter(|i| i.kind == kind).count();
        let fail = items.iter().filter(|i| i.failed()).count();
        let cancelled = items.iter().filter(|i| i.mark == '–').count();
        let finished = items.iter().filter(|i| matches!(i.mark, '✓' | '–')).count();
        let warm = count(Fail) + count(Wait) > 0;
        let run = count(Run) > 0;
        self.moving_now = warm || run || items.iter().any(|i| i.lit(h.seconds));
        let room = canvas.w - 6;
        let others: Vec<_> = self
            .groups
            .iter()
            .enumerate()
            .filter_map(|(n, c)| (n != group).then_some(c))
            .take(3)
            .collect();
        let reserve =
            if self.timeline || others.is_empty() || rows - 1 - canvas.top < 14 + others.len() {
                0
            } else {
                2 + others.len()
            };
        let mut blocks = if self.timeline {
            clock(&mut canvas, s, &jobs, c.loose, warm, run)
        } else {
            canvas.header(&format!("{finished} OF {}", items.len()), warm, run, true);
            let mut left = [
                (fail, "failed"),
                (count(Wait), "stuck"),
                (count(Run), "running"),
                (count(Next), "to come"),
                (cancelled, "cancelled"),
            ]
            .into_iter()
            .filter(|(k, _)| *k > 0)
            .map(|(k, word)| format!("{k} {word}"))
            .collect::<Vec<_>>()
            .join(", ");
            if left.is_empty() && finished == items.len() {
                left = "all done".into();
            }
            let right = if c.loose {
                "on their own".into()
            } else if self.groups.len() > 1 {
                format!("chain {} of {}", group + 1, self.groups.len())
            } else {
                String::new()
            };
            canvas.facts(&left, &right);
            let wide = !c.loose && c.stages.iter().any(|step| step.len() > 1);
            let odd = c.stages.windows(2).any(|pair| {
                pair[1].iter().any(|id| {
                    c.deps[id].len() != pair[0].len()
                        || !pair[0].iter().all(|x| c.deps[id].contains(x))
                })
            });
            let reached = reached(c, s);
            let numbers: HashMap<_, _> =
                ids.iter().enumerate().map(|(n, id)| (id, n + 1)).collect();
            let room = room - if wide { 2 } else { 0 };
            let mut plan = Vec::new();
            for level in 0..4 {
                plan.clear();
                for (k, step) in c.stages.iter().enumerate() {
                    for (m, id) in step.iter().enumerate() {
                        let n = plan.len();
                        let Some(&(j, i)) = jobs.get(n) else { continue };
                        let lead = if odd {
                            format!("{} ", numbers[id])
                        } else {
                            String::new()
                        };
                        let mut title = capped(
                            &i.title,
                            room.saturating_sub(lead.len()).max(1),
                            if level >= if i.quiet() { 2 } else { 3 } {
                                1
                            } else {
                                3
                            },
                        );
                        if title.is_empty() {
                            title.push(String::new());
                        }
                        let mut words = if j.state == "done" {
                            let who = brief(super::home::worker(s, j), prefix(s));
                            format!(
                                "{who} took {}",
                                age(j
                                    .finished_at
                                    .unwrap_or(s.captured_at)
                                    .saturating_sub(begun(j, s)))
                            )
                        } else {
                            i.meta.clone()
                        };
                        let after = odd && !c.deps[id].is_empty();
                        if after {
                            let mut deps: Vec<_> =
                                c.deps[id].iter().map(|id| numbers[id]).collect();
                            deps.sort_unstable();
                            words.push_str(&format!(
                                ", after {}",
                                deps.iter()
                                    .map(usize::to_string)
                                    .collect::<Vec<_>>()
                                    .join(" and ")
                            ));
                        }
                        let meta = if i.quiet() && level >= 1 && !after {
                            Vec::new()
                        } else {
                            capped(&words, room, 2)
                        };
                        let extra = if self.preview && sel == n {
                            i.preview(s, room)
                        } else if level == 0 && i.failed() {
                            capped(&i.note, room, 2)
                        } else {
                            vec![]
                        };
                        let last = m + 1 == step.len();
                        let arm = if !wide {
                            ""
                        } else if step.len() == 1 {
                            "┣━━━"
                        } else if m == 0 {
                            "┣━┳━"
                        } else if last {
                            "┃ ┗━"
                        } else {
                            "┃ ┣━"
                        };
                        plan.push(Body {
                            title,
                            meta,
                            extra,
                            arm,
                            lead,
                            gap: usize::from(last || level == 0),
                            dark: k > reached,
                            ..Body::default()
                        });
                    }
                }
                if plan.iter().map(|b| b.height() + b.gap).sum::<usize>()
                    <= rows - reserve - canvas.top
                {
                    break;
                }
            }
            plan
        };
        self.can_preview = items[sel].adds_text(s, &blocks[sel]);
        if self.timeline && self.preview {
            blocks[sel].extra = items[sel].preview(s, room);
        }
        let (y, _) = canvas.hang(&items, &mut blocks, sel, self.preview, rows - reserve, true);
        if reserve > 0 {
            let y = (y + 1).min(rows - reserve);
            let t = canvas.theme.clone();
            let dim = mix(t.dim, canvas.back, 0.25);
            canvas.put(y, 5, "more jobs, tab opens", |_| dim, false);
            for (k, c) in others.iter().enumerate() {
                let mut x = 5;
                for i in c
                    .stages
                    .iter()
                    .flatten()
                    .filter_map(|id| h.job(id))
                    .take(12)
                {
                    let tone = if i.failed() {
                        t.fail
                    } else if i.kind == Done {
                        t.done
                    } else {
                        mix(canvas.hue(i.kind, 0, 1), t.title, 0.2)
                    };
                    canvas.put(y + 1 + k, x, &i.mark.to_string(), |_| tone, true);
                    x += 1;
                }
                let title = &h.job(&preferred(c, h)).unwrap().title;
                canvas.put(
                    y + 1 + k,
                    x + 1,
                    &fit(title, canvas.w - x - 2),
                    |_| mix(t.title, t.dim, 0.55),
                    false,
                );
            }
        }
        canvas.lines()
    }
}
pub(super) fn begun(j: &Job, s: &Snapshot) -> u64 {
    s.ask(j.ask_id.as_deref())
        .and_then(|a| a.opened_at)
        .or(j.created_at)
        .unwrap_or(s.captured_at)
}
pub(super) struct Bar {
    start: usize,
    end: usize,
    label: String,
}
impl Bar {
    pub fn draw(&self, c: &mut Canvas, y: usize, i: &Item, tone: Color, k: usize) {
        let t = c.theme.clone();
        let right = c.w - 9;
        let dim = mix(t.dim, c.back, 0.6);
        c.put(y, 5, &"╌".repeat(self.start - 5), |_| dim, false);
        if i.kind != Next {
            for x in self.start..=self.end {
                let back = (self.end - x) as f64;
                let shine = if i.kind == Run {
                    (-back / 7.).exp().max(
                        (-(back - (24. - (c.t * 14. + k as f64 * 9.) % 40.)).abs() / 1.6).exp(),
                    )
                } else {
                    0.25
                };
                let fg = mix(
                    mix(tone, c.back, if i.kind == Done { 0.55 } else { 0.45 }),
                    mix(tone, t.title, 0.35),
                    shine,
                );
                c.put(y, x, "━", |_| fg, true);
                if !i.quiet() {
                    c.glow(y, x, tone, 0.42 * (-back / 5.).exp());
                }
            }
            let fg = if i.kind == Run {
                t.title
            } else {
                mix(tone, t.title, 0.3)
            };
            c.put(y, self.end, &i.mark.to_string(), |_| fg, true);
        }
        let fg = if i.quiet() {
            t.dim
        } else {
            mix(tone, t.title, 0.2)
        };
        c.put(y, right + 1, &fit(&self.label, 7), |_| fg, false);
    }
}
fn clock(
    c: &mut Canvas,
    s: &Snapshot,
    jobs: &[(&Job, &Item)],
    alone: bool,
    warm: bool,
    run: bool,
) -> Vec<Body> {
    let now = s.captured_at;
    let ranges: Vec<_> = jobs
        .iter()
        .map(|(j, i)| {
            let start = begun(j, s);
            let end = j.finished_at.unwrap_or(now).max(start);
            if i.kind == Next {
                (0, 0)
            } else if alone {
                (0, end - start)
            } else {
                (start, end)
            }
        })
        .collect();
    let zero = ranges
        .iter()
        .zip(jobs)
        .filter_map(|((a, _), (_, i))| (i.kind != Next).then_some(*a))
        .min()
        .unwrap_or(now);
    let stop = ranges
        .iter()
        .map(|(_, b)| *b)
        .max()
        .unwrap_or(now)
        .max(zero);
    let span = stop.saturating_sub(zero).max(60);
    let words = match span {
        0..3600 => format!("{} MIN", span / 60),
        3600..86400 if span % 3600 < 60 => format!("{} H", span / 3600),
        3600..86400 => format!("{} H {}", span / 3600, span % 3600 / 60),
        86400..172800 => "1 DAY".into(),
        _ => format!("{} DAYS", span / 86400),
    };
    c.header(&words, warm, run, true);
    if alone {
        c.facts("the longest of them", "");
    } else {
        let end = if stop == now {
            "now".into()
        } else {
            stamp(stop, now)
        };
        c.facts(&stamp(zero, now), "");
        if c.stale.is_none() {
            let x = c.w - 9 - end.len();
            let dim = c.theme.dim;
            if x >= 7 + stamp(zero, now).len() {
                c.put(c.sub, x, &end, |_| dim, false);
            }
        }
    }
    let at = |x: u64| {
        5 + ((c.w - 15) as f64 * (x.saturating_sub(zero).min(span) as f64 / span as f64)).round()
            as usize
    };
    jobs.iter()
        .zip(ranges)
        .map(|((_, i), (a, b))| Body {
            title: vec![fit(&i.title, c.w - 6)],
            gap: 1,
            bar: Some(if i.kind == Next {
                Bar {
                    start: c.w - 9,
                    end: c.w - 9,
                    label: "next".into(),
                }
            } else {
                Bar {
                    start: at(a),
                    end: at(b),
                    label: age(b - a),
                }
            }),
            ..Body::default()
        })
        .collect()
}
pub(super) fn stamp(t: u64, now: u64) -> String {
    let day = |t: u64| {
        (t.min(i64::MAX as u64) as i64)
            .saturating_add(layout::utc_offset(t))
            .div_euclid(86400)
    };
    let clock = layout::clock(Some(t.min(i64::MAX as u64 - 86400)));
    if day(now) == day(t) {
        return clock;
    }
    let (_, m, d) = super::knowledge::civil(day(t));
    let month = MONTH[m as usize - 1];
    format!("{month} {d} {clock}")
}

pub(super) const MONTH: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
