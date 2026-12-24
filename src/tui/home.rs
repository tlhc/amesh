mod circuit;
use super::tube::{capped, Body};
use super::{layout, model, Act, App, Color, KeyCode, Mode};
use crate::wire::{AskState, BlockReason, DispatchState, Liveness, Progress};
use circuit::{Day, Route};
use layout::{brief, fit, wrap};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Pick {
    Job(String),
    Ask(String),
    Peer(String),
    Event(Option<(u64, u64)>),
    Note(String),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    Fail,
    Wait,
    Run,
    Next,
    Done,
}

use Kind::*;

pub(super) struct Item {
    pub id: Pick,
    pub kind: Kind,
    pub at: u64,
    pub title: String,
    pub meta: String,
    pub note: String,
    pub mark: char,
    pub word: &'static str,
    pub behind: Vec<bool>, // at each level, does a sibling follow?
    pub flash: Option<f64>,
    pub route: Route,
}

pub(super) fn age(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds} s"),
        60..3600 => format!("{} min", seconds / 60),
        3600..172800 => format!("{} h", seconds / 3600),
        _ => format!("{} days", seconds / 86400),
    }
}

pub(super) fn peer_name<'a>(s: &'a model::Snapshot, id: &'a str) -> &'a str {
    s.peer_by_id(id)
        .or_else(|| s.roster.iter().find(|p| p.peer_id == id))
        .map_or(id, layout::shown)
}
pub(super) fn worker<'a>(s: &'a model::Snapshot, j: &'a model::Job) -> &'a str {
    j.worker
        .as_deref()
        .map(|id| peer_name(s, id))
        .or(j.assigned_peer.as_deref())
        .unwrap_or("nobody")
}

const ATTENTION_SECS: u64 = 60;

fn items(
    s: &model::Snapshot,
    groups: &[model::Chain],
    seen: &HashSet<(String, Option<u64>)>,
) -> Vec<Item> {
    use DispatchState::*;
    let jobs: HashMap<_, _> = s.jobs.iter().map(|j| (&j.job_id, j)).collect();
    let mut out = Vec::new();
    /* A worker at work may still have an unrelated stuck queue. */
    let mut held = HashSet::new();
    let prefix = layout::prefix(s);
    let now = s.captured_at;
    let ago = |at| age(now.saturating_sub(at));
    let first = |text: &str| text.trim().lines().next().unwrap_or("").to_owned();
    let running = |id, title, who: &str, start: u64, state: Option<&Progress>| {
        let mut item = Item {
            id,
            kind: Wait,
            title,
            at: start,
            meta: String::new(),
            note: String::new(),
            mark: '!',
            word: "",
            behind: Vec::new(),
            flash: None,
            route: Default::default(),
        };
        item.meta = match state {
            Some(Progress::Wait { since, reason }) => {
                item.at = *since;
                item.note = reason.clone().unwrap_or_default();
                format!("{who} is at a prompt for {}", ago(*since))
            }
            Some(Progress::Idle { since, .. }) if now.saturating_sub(*since) >= ATTENTION_SECS => {
                item.at = *since;
                format!("{who} idle for {}, no answer yet", ago(*since))
            }
            Some(Progress::Gone) => format!("{who} left the hub"),
            Some(Progress::Offline) => format!("{who} is offline"),
            _ => {
                item.kind = Run;
                item.mark = '●';
                format!("{who}, {}", ago(start))
            }
        };
        item
    };
    let asks: HashMap<_, _> = s
        .asks
        .iter()
        .map(|a| (a.correlation_id.as_str(), a))
        .collect();
    for j in &s.jobs {
        let who = brief(worker(s, j), prefix);
        let id = Pick::Job(j.job_id.clone());
        let title = s
            .detail
            .as_ref()
            .filter(|d| d.job_id == j.job_id && !d.title.is_empty())
            .map_or(&j.title, |d| &d.title)
            .clone();
        let at = j.finished_at.unwrap_or(now);
        let result = first(j.result.as_deref().unwrap_or(""));
        let mut word = "";
        let (kind, mark, meta, note) = match j.state.as_str() {
            "failed" => (
                if seen.contains(&(j.job_id.clone(), j.finished_at)) {
                    Done
                } else {
                    Fail
                },
                '×',
                format!("{who} failed {} ago", ago(at)),
                result
                    .strip_prefix("FAILED:")
                    .unwrap_or(&result)
                    .trim_start()
                    .to_string(),
            ),
            "queued" => {
                let running = |d: &String| jobs.get(d).is_some_and(|p| p.state == "running");
                word = match &j.dispatch_state {
                    Some(Blocked { .. }) => "blocked",
                    Some(Waiting { dependencies })
                        if !dependencies.is_empty() && dependencies.iter().all(running) =>
                    {
                        "next"
                    }
                    _ => "queued",
                };
                let (kind, meta) = match &j.dispatch_state {
                    Some(Blocked {
                        reason: BlockReason::Cancelled,
                        ..
                    }) => (Wait, "waits for a job that was cancelled".into()),
                    Some(Blocked {
                        reason: BlockReason::Deleted,
                        ..
                    }) => (Wait, "waits for a job that was deleted".into()),
                    Some(Ready { .. }) => (Next, format!("{who}, starts now")),
                    Some(Held) => (Next, "on hold, give it to an agent again".into()),
                    Some(Unassigned) => (Next, "no agent has it yet".into()),
                    Some(NoPeer { name }) => (Next, format!("there is no agent named {name}")),
                    Some(OtherCircle { .. }) => (Next, format!("{who} is in another circle")),
                    _ => (Next, format!("{who}, {word}")),
                };
                (kind, '○', meta, String::new())
            }
            "done" => (Done, '✓', format!("{who}, {} ago", ago(at)), result),
            "cancelled" => (
                Done,
                '–',
                format!("{who}, cancelled {} ago", ago(at)),
                String::new(),
            ),
            "running" => {
                let ask = j.ask_id.as_deref().and_then(|id| asks.get(id));
                let at = ask
                    .and_then(|a| a.opened_at)
                    .or(j.created_at)
                    .unwrap_or(now);
                let state = j
                    .progress
                    .as_ref()
                    .and_then(|p| p.state.as_ref())
                    .or_else(|| match &ask?.state {
                        Some(AskState::Open { progress }) => Some(progress),
                        _ => None,
                    });
                let item = running(id, title, who, at, state);

                if let Some(id) = ask
                    .map(|a| a.to_peer_id.as_str())
                    .or(j.assignee_id.as_deref())
                    .or(j.worker.as_deref())
                    .or(j.assigned_peer.as_deref())
                    .filter(|_| item.kind == Wait)
                {
                    held.insert(id);
                }
                out.push(item);
                continue;
            }
            state => (Done, '?', format!("{who}, {state}"), result),
        };
        out.push(Item {
            id,
            kind,
            at,
            title,
            meta,
            note,
            mark,
            word,
            behind: Vec::new(),
            flash: None,
            route: Default::default(),
        });
    }
    for a in s.asks_outside_jobs().into_iter().filter(|a| a.open) {
        let state = match &a.state {
            Some(AskState::Open { progress }) => Some(progress),
            _ => None,
        };
        let item = running(
            Pick::Ask(a.correlation_id.clone()),
            first(
                s.ask_detail
                    .as_ref()
                    .filter(|d| d.correlation_id == a.correlation_id)
                    .map_or(&a.text, |d| &d.text),
            ),
            brief(&a.to_peer, prefix),
            a.opened_at.unwrap_or(now),
            state,
        );
        if item.kind == Wait {
            held.insert(&a.to_peer_id);
        }
        out.push(item);
    }
    let recipients = s
        .asks
        .iter()
        .filter(|a| a.open)
        .filter_map(|a| s.peer_by_id(&a.to_peer_id));
    for p in s.roster.iter().chain(recipients) {
        if !held.insert(&p.peer_id) {
            continue;
        }
        let who = brief(layout::shown(p), prefix);
        let (at, title, meta, note) = if let Some(Liveness::Wait { since, reason }) = &p.liveness {
            (
                *since,
                format!("{who} is waiting at a prompt"),
                format!("for {}, answer it in its own terminal", ago(*since)),
                reason.clone().unwrap_or_default(),
            )
        } else if let Some(q) = p
            .delivery
            .as_ref()
            .filter(|d| d.condition.is_online())
            .and_then(|d| d.stuck.as_ref())
            .filter(|q| now.saturating_sub(q.since) >= ATTENTION_SECS)
        {
            let mut why = Vec::new();
            let delivery = p.delivery.as_ref().unwrap();
            if delivery.condition == crate::wire::DeliveryCondition::NoPush {
                why.push("no push connection".into());
            }
            if p.delivery_issue == Some(crate::wire::DeliveryIssue::CodexThreadNotLoaded) {
                why.push("its Codex thread is not loaded".into());
            }
            if delivery.awaiting_confirmation > 0 {
                why.push(format!(
                    "{} delivered, not confirmed",
                    delivery.awaiting_confirmation
                ));
            }
            let noun = if q.count == 1 {
                "message has"
            } else {
                "messages have"
            };
            (
                q.since,
                format!("{} {noun} not reached {who}", q.count),
                format!("queued for {}", ago(q.since)),
                why.join(", "),
            )
        } else {
            continue;
        };
        out.push(Item {
            id: Pick::Peer(p.peer_id.clone()),
            kind: Wait,
            mark: '!',
            at,
            title,
            meta,
            note,
            word: "",
            behind: Vec::new(),
            flash: None,
            route: Default::default(),
        });
    }
    out.sort_by_key(|i| {
        (
            i.kind,
            match i.kind {
                Next => 0,
                Fail | Done => u64::MAX - i.at,
                _ => i.at,
            },
        )
    });
    nest(&mut out, groups, &jobs);
    out
}

fn nest(out: &mut Vec<Item>, groups: &[model::Chain], jobs: &HashMap<&String, &model::Job>) {
    use std::cmp::Reverse;
    use DispatchState::{Blocked, Waiting};
    let mut rank: HashMap<_, _> = groups
        .iter()
        .flat_map(|g| &g.stage)
        .map(|(id, stage)| (id, (*stage, Reverse(0))))
        .collect();
    for (n, i) in out.iter().enumerate() {
        if let Pick::Job(id) = &i.id {
            if let Some(r) = rank.get_mut(id) {
                r.1 = Reverse(n);
            }
        }
    }
    // Push in reverse so popping keeps the order of roots and siblings.
    let mut children: HashMap<&String, Vec<Item>> = HashMap::new();
    let mut roots = Vec::new();
    for mut i in out.drain(..).rev() {
        if let (Next, Pick::Job(id)) = (i.kind, &i.id) {
            let (choices, dependencies): (&[String], &[String]) =
                match jobs.get(id).and_then(|j| j.dispatch_state.as_ref()) {
                    Some(Blocked {
                        dependency,
                        dependencies,
                        ..
                    }) => (std::slice::from_ref(dependency), dependencies),
                    Some(Waiting { dependencies }) => (dependencies.as_slice(), dependencies),
                    _ => (&[][..], &[][..]),
                };
            // Strictly increasing stages keep a cycle in a snapshot from swallowing its rows.
            let parent = choices
                .iter()
                .filter(|p| {
                    rank.get(*p)
                        .zip(rank.get(id))
                        .is_some_and(|(a, b)| a.0 < b.0)
                })
                .max_by_key(|p| rank.get(*p));
            let rest: Vec<_> = dependencies
                .iter()
                .filter(|d| Some(*d) != parent)
                .filter_map(|d| jobs.get(d).map(|j| j.title.as_str()))
                .collect();
            if !rest.is_empty() {
                i.note = format!("also after {}", rest.join(" and "));
            }
            if let Some(p) = parent {
                children.entry(p).or_default().push(i);
                continue;
            }
        }
        roots.push(i);
    }
    while let Some(i) = roots.pop() {
        if let Pick::Job(id) = &i.id {
            if let Some(kids) = children.remove(id) {
                for (n, mut child) in kids.into_iter().enumerate() {
                    child.behind.clone_from(&i.behind);
                    child.behind.push(n != 0);
                    roots.push(child);
                }
            }
        }
        out.push(i);
    }
}

#[derive(Default)]
pub(super) struct Home {
    pub items: Vec<Item>,
    day: Day,
    seen: HashSet<(String, Option<u64>)>,
    selected: usize,
    moved: bool,
    pub opened: bool,
    can_open: bool,
    pub(super) seconds: f64,
    pub(super) back: Color,
    pub(super) rgb: bool,
}

impl Home {
    pub(super) fn clear(&mut self) {
        self.items.clear();
        self.selected = 0;
        self.opened = false;
        self.moved = false;
    }

    pub(super) fn pick(&self) -> Option<&Pick> {
        self.items.get(self.selected).map(|i| &i.id)
    }

    pub(super) fn open_pick(&self) -> Option<&Pick> {
        self.pick().filter(|_| self.opened)
    }

    pub(super) fn update(&mut self, s: &model::Snapshot, groups: &[model::Chain], lit: bool) {
        let mut next = items(s, groups, &self.seen);
        self.day.refresh(s, &mut next);
        let old: HashMap<_, _> = self.items.iter().map(|i| (&i.id, i)).collect();
        for i in &mut next {
            if lit {
                i.flash = match old.get(&i.id) {
                    Some(prev) if prev.kind == i.kind => prev.flash,
                    _ => Some(self.seconds),
                };
            }
        }
        if next.is_empty() {
            self.clear();
            return;
        }
        if self.moved {
            if let Some(pos) = next.iter().position(|i| Some(&i.id) == self.pick()) {
                self.selected = pos;
            } else {
                self.selected = self.selected.min(next.len().saturating_sub(1));
                self.opened = false;
            }
        }
        self.items = next;
    }
}

impl App {
    pub(super) fn home_key(&mut self, code: KeyCode) -> Act {
        let act = self.input.key(code);
        self.input.mode = Mode::Normal;
        let h = &mut self.home_view;
        if code == KeyCode::Char('x') {
            if let (Some(Pick::Job(id)), Some(s)) = (h.pick(), &self.snap) {
                if let Some(job) = s.job(id).filter(|j| j.state == "failed") {
                    let key = (job.job_id.clone(), job.finished_at);
                    if !h.seen.remove(&key) {
                        h.seen.insert(key);
                    }
                    /* Keep the row, not the id, so repeated x steps through failures. */
                    h.items = items(s, &self.groups, &h.seen);
                    h.day.refresh(s, &mut h.items);
                    super::jobs::sort_groups(&mut self.groups, s, h);
                    h.opened = false;
                }
            }
            return Act::None;
        }
        match act {
            Act::Move(d) if !h.items.is_empty() => {
                h.selected = h
                    .selected
                    .saturating_add_signed(d as isize)
                    .min(h.items.len().saturating_sub(1));
                h.moved = true;
                h.opened = false;
                return act;
            }
            Act::Open(false) => {
                h.opened = false;
                return act;
            }
            Act::Open(true) => {
                if let Some(i) = h.items.get(h.selected) {
                    h.moved = true;
                    if matches!(i.id, Pick::Peer(_)) {
                        h.opened = !h.opened && h.can_open;
                    } else if h.opened || !h.can_open {
                        self.reading = Some(i.id.clone());
                        self.scroll = 0;
                    } else {
                        h.opened = true;
                    }
                }
                return act;
            }
            Act::Chain(_) => return Act::None,
            Act::Jobs | Act::Asks | Act::Events | Act::Knowledge => self.open_tab(act),
            _ => (),
        }
        act
    }
}

impl Item {
    pub fn text(&self, s: &model::Snapshot) -> String {
        match &self.id {
            Pick::Ask(id) if s.ask(Some(id)).is_some_and(|a| !a.open) => self.note.clone(),
            Pick::Ask(id) => s
                .ask_detail
                .as_ref()
                .filter(|d| d.correlation_id == *id)
                .map(|d| d.text.clone())
                .or_else(|| s.ask(Some(id)).map(|a| a.text.clone()))
                .unwrap_or_default(),
            Pick::Job(id) => s
                .detail
                .as_ref()
                .filter(|d| d.job_id == *id)
                .map(|d| (&d.result, &d.prompt))
                .or_else(|| s.job(id).map(|j| (&j.result, &j.prompt)))
                .map(|(result, prompt)| {
                    result
                        .as_ref()
                        .filter(|r| !r.is_empty())
                        .unwrap_or(prompt)
                        .clone()
                })
                .unwrap_or_default(),
            _ => self.note.clone(),
        }
    }

    pub fn quiet(&self) -> bool {
        matches!(self.kind, Done | Next)
    }
}

impl Pick {
    pub fn exists(&self, s: &model::Snapshot) -> bool {
        match self {
            Self::Job(id) => s.job(id).is_some(),
            Self::Ask(id) => s.ask(Some(id)).is_some(),
            Self::Peer(_) => false,
            Self::Event(_) | Self::Note(_) => true,
        }
    }
    pub fn detail(&self) -> Option<String> {
        match self {
            Self::Job(id) => Some(format!("detail={id}")),
            Self::Ask(id) => Some(format!("ask={id}")),
            _ => None,
        }
    }
    pub fn commands(&self, s: &model::Snapshot) -> Vec<(&'static str, String)> {
        match self {
            Self::Ask(id) => s.ask(Some(id)).map(super::asks::commands),
            Self::Job(id) => s.job(id).map(layout::job_commands),
            _ => None,
        }
        .unwrap_or_default()
    }
}

impl Item {
    pub fn seen(&self) -> bool {
        self.kind == Done && self.failed()
    }
    pub fn failed(&self) -> bool {
        self.mark == '×'
    }
    pub fn lit(&self, t: f64) -> bool {
        self.flash.is_some_and(|at| t - at < 0.9)
    }
    pub fn preview(&self, s: &model::Snapshot, room: usize) -> Vec<String> {
        let text = self.text(s);
        let text = text.trim();
        let mut out = capped(
            if self.failed() {
                text.strip_prefix("FAILED:").unwrap_or(text)
            } else {
                text
            },
            room,
            9,
        );
        if let Some((verb, _)) = self.id.commands(s).first() {
            let next = match *verb {
                "retry" => "retry it".to_string(),
                "send" => "send it".into(),
                "resend" => "give it to another agent".into(),
                "close" => "close it".into(),
                _ => {
                    let who = match &self.id {
                        Pick::Ask(id) => s.ask(Some(id)).map(|a| a.to_peer.as_str()),
                        Pick::Job(id) => s.job(id).map(|j| worker(s, j)),
                        _ => None,
                    };
                    format!(
                        "ask {} again",
                        brief(who.unwrap_or("the worker"), layout::prefix(s))
                    )
                }
            };
            out.push(fit(&format!("y copies the command to {next}"), room));
        }
        out
    }
    pub fn adds_text(&self, s: &model::Snapshot, b: &Body) -> bool {
        let raw = self.text(s);
        let raw = raw.trim();
        let text = if self.failed() {
            raw.strip_prefix("FAILED:").unwrap_or(raw).trim()
        } else {
            raw
        };
        let shown = b
            .side
            .iter()
            .chain(&b.extra)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" ");
        !self.id.commands(s).is_empty()
            || (!text.is_empty() && text != b.title.join(" ") && text != shown)
            || match &self.id {
                Pick::Ask(id) => s.ask(Some(id)).is_some_and(|a| {
                    a.text_len > a.text.chars().count()
                        || a.reply_len > a.reply.as_deref().unwrap_or("").chars().count()
                }),
                Pick::Job(id) => s.job(id).is_some_and(|j| {
                    j.result_len > j.result.as_deref().unwrap_or("").chars().count()
                        || j.prompt_len > j.prompt.chars().count()
                }),
                _ => false,
            }
    }
}
impl Home {
    pub fn unseen(&self) -> bool {
        self.items
            .get(self.selected)
            .is_some_and(|i| i.kind == Fail)
    }
    pub fn job(&self, id: &str) -> Option<&Item> {
        self.items
            .iter()
            .find(|i| matches!(&i.id,Pick::Job(k) if k==id))
    }
}
