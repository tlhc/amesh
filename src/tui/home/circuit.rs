use super::*;
use crate::tui::{
    tube::{glyph, mix, window, Canvas},
    Theme,
};
use layout::{clock, width};
use std::collections::BTreeSet;

const DAY: u64 = 86400;

fn took(s: u64) -> String {
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s / 60),
        3600..172800 => format!("{} h {:02} min", s / 3600, s % 3600 / 60),
        _ => format!("{} days", s / DAY),
    }
}

#[derive(Default)]
pub(in crate::tui) struct Route {
    name: String,
    who: String,
    by: String,
    start: Option<u64>,
    end: Option<u64>,
    draw: bool,
}
struct Agent {
    id: String,
    name: String,
    state: &'static str,
    since: Option<u64>,
    needs: bool,
}
#[derive(Default)]
pub(super) struct Day {
    keep_long: bool,
    colors: HashMap<String, usize>,
    agents: Vec<Agent>,
    crew: String,
    dots: Vec<(String, u64)>,
    spans: Vec<(u64, u64)>,
    rest: usize,
    free: bool,
}

impl Day {
    fn named(&self, text: &str) -> String {
        if self.keep_long {
            text.to_owned()
        } else {
            text.replacen("claude-code", "claude", 1)
        }
    }

    pub(super) fn refresh(&mut self, s: &model::Snapshot, items: &mut [Item]) {
        let now = s.captured_at;
        let clip = |v: u64| v.min(now);
        self.dots.clear();
        self.spans.clear();
        self.spans.push((now, now));
        let pre = layout::prefix(s);
        let people: HashMap<_, _> = s
            .peers
            .iter()
            .chain(&s.roster)
            .map(|p| (p.peer_id.as_str(), p))
            .collect();
        let roster: HashSet<_> = s.roster.iter().map(|p| p.peer_id.as_str()).collect();
        let names: HashMap<_, _> = s
            .peers
            .iter()
            .chain(&s.roster)
            .map(|p| (p.name.as_str(), p.peer_id.as_str()))
            .collect();
        self.keep_long = people.values().any(|p| {
            let name = brief(layout::shown(p), pre);
            name.contains("claude-code")
                && names.contains_key(
                    format!("{pre}{}", name.replacen("claude-code", "claude", 1)).as_str(),
                )
        });
        let resolve = |id: Option<&str>, name: &str| {
            id.filter(|k| !k.is_empty())
                .or_else(|| names.get(name).copied())
                .unwrap_or(name)
                .to_string()
        };
        let mut ids = BTreeSet::new();
        let mut gave = HashSet::new();
        let mut active = HashSet::new();
        let mut needs = HashSet::new();
        let jobs: HashMap<_, _> = s.jobs.iter().map(|j| (&j.job_id, j)).collect();
        let asks: HashMap<_, _> = s.asks.iter().map(|a| (&a.correlation_id, a)).collect();
        for i in items {
            let (who, by, a, b, eligible) = match &i.id {
                Pick::Job(id) => {
                    let Some(j) = jobs.get(id) else { continue };
                    let a = j
                        .ask_id
                        .as_ref()
                        .and_then(|k| asks.get(k)?.opened_at)
                        .or(j.created_at);
                    (
                        resolve(
                            j.worker.as_deref().or(j.assignee_id.as_deref()),
                            j.assigned_peer.as_deref().unwrap_or(""),
                        ),
                        resolve(j.from_peer_id.as_deref(), &j.from_peer),
                        a,
                        j.finished_at,
                        matches!(i.mark, '✓' | '×' | '!' | '●')
                            || i.mark == '–' && j.ask_id.is_some(),
                    )
                }
                Pick::Ask(id) => {
                    let Some(q) = asks.get(id) else { continue };
                    (
                        resolve(Some(&q.to_peer_id), &q.to_peer),
                        resolve(q.from_peer_id.as_deref(), &q.from_peer),
                        q.opened_at,
                        None,
                        true,
                    )
                }
                Pick::Peer(id) => (id.clone(), String::new(), None, None, false),
                _ => continue,
            };
            if i.mark == '!' {
                needs.insert(who.clone());
            }
            let end = if matches!(i.kind, Run | Wait) {
                None
            } else {
                b.or(a).map(clip)
            };
            let start = a.map(clip).or(end).map(|a| a.min(end.unwrap_or(now)));
            let draw = eligible && !who.is_empty() && start.is_some();
            if let Some(x) = start.filter(|_| draw) {
                ids.insert(who.clone());
                gave.insert(by.clone());
                active.insert(who.clone());
                self.spans.push((
                    x,
                    if i.kind == Wait || i.mark == '–' {
                        x
                    } else {
                        end.unwrap_or(now)
                    },
                ));
            }
            let raw = if who.is_empty() {
                "nobody"
            } else {
                brief(
                    people
                        .get(who.as_str())
                        .map_or(who.as_str(), |p| layout::shown(p)),
                    pre,
                )
            };
            if matches!(i.id, Pick::Peer(_)) {
                i.title = self.named(&i.title);
            }
            i.route = Route {
                name: raw.to_owned(),
                who,
                by,
                start,
                end,
                draw,
            };
        }
        for q in s.asks_outside_jobs().into_iter().filter(|a| !a.open) {
            if let Some(a) = q.opened_at {
                let b = clip(q.closed_at.unwrap_or(a));
                let x = clip(a).min(b);
                self.spans.push((x, b));
                let who = resolve(Some(&q.to_peer_id), &q.to_peer);
                active.insert(who.clone());
                self.dots.push((who, x))
            }
        }
        for p in &s.roster {
            ids.insert(p.peer_id.clone());
        }
        self.agents.clear();
        for id in &ids {
            let n = self.colors.len();
            self.colors.entry(id.clone()).or_insert(n);
            let p = people.get(id.as_str());
            let raw = brief(p.map_or(id.as_str(), |p| layout::shown(p)), pre);
            let name = self.named(raw);
            let (state, since) = match p {
                None => ("left the hub", None),
                Some(p) if p.status != "online" => ("offline", None),
                Some(p) => match p.liveness.as_ref() {
                    Some(Liveness::Offline) => ("offline", None),
                    Some(Liveness::Work { since }) => {
                        let at = clip(*since);
                        self.spans.push((at, now));
                        ("working", Some(at))
                    }
                    Some(Liveness::Wait { since, .. }) => ("at a prompt", Some(clip(*since))),
                    Some(Liveness::Idle { since }) => (
                        if needs.contains(id) { "idle" } else { "free" },
                        Some(clip(*since)),
                    ),
                    _ => ("online", None),
                },
            };
            self.agents.push(Agent {
                id: id.clone(),
                name,
                state,
                since,
                needs: needs.contains(id) || state == "at a prompt",
            });
        }
        let count = |state: &str| self.agents.iter().filter(|a| a.state == state).count();
        let here = self.agents.len() - count("offline") - count("left the hub");
        let busy = count("working");
        let noun = if here == 1 { "agent" } else { "agents" };
        self.crew = if busy > 0 {
            format!("{here} {noun}, {busy} working")
        } else if here == 0 {
            "0 agents online".to_owned()
        } else {
            format!("{here} {noun}, none working")
        };
        self.agents.sort_by_key(|a| {
            (
                !roster.contains(a.id.as_str()),
                people.get(a.id.as_str()).map_or("", |p| p.circle.as_str()),
                !gave.contains(&a.id),
            )
        });
        self.rest = 0;
        self.free = true;
        if self.agents.len() > 6 {
            let keep = |a: &Agent| {
                active.contains(&a.id) || gave.contains(&a.id) || a.needs || a.state == "working"
            };
            let fallback = !self.agents.iter().any(keep);
            let mut k = 0;
            self.agents.retain(|a| {
                k += 1;
                if keep(a) || fallback && k <= 6 {
                    return true;
                }
                self.rest += 1;
                self.free &= a.state == "free";
                false
            });
        }
        /* Keep the real times for labels. Only the axis and work total have a cutoff. */
        let cutoff = now.saturating_sub(DAY);
        for (start, end) in &mut self.spans {
            *start = (*start).max(cutoff);
            *end = (*end).max(cutoff);
        }
        self.spans.sort_unstable();
    }
    fn hue(&self, id: &str, t: &Theme) -> Color {
        self.colors.get(id).map_or(t.dim, |&n| t.agent(n))
    }
    fn tone(&self, i: &Item, t: &Theme) -> Color {
        if i.kind == Fail {
            t.fail
        } else if i.kind == Wait {
            t.wait
        } else if matches!(i.mark, '×' | '○' | '–' | '?') {
            t.dim
        } else {
            self.hue(&i.route.who, t)
        }
    }
}
struct Axis {
    parts: Vec<(u64, u64, f64, f64)>,
    rate: f64,
    left: usize,
    right: usize,
}
impl Axis {
    /* Merge the shortest pauses until the folds take at most one third of the axis. */
    fn new(spans: &[(u64, u64)], x0: usize, right: usize) -> Self {
        let room = right - x0;
        let mut hole = if room >= 150 {
            9
        } else if room >= 90 {
            5
        } else {
            3
        };
        let mut limit = 900;
        /* Each stretch keeps its time bounds and the two unrounded endpoints. */
        let mut parts: Vec<(u64, u64, f64, f64)> = vec![];
        loop {
            parts.clear();
            for &(a, b) in spans {
                if let Some(last) = parts
                    .last_mut()
                    .filter(|last| a.saturating_sub(last.1) < limit)
                {
                    last.1 = last.1.max(b)
                } else {
                    parts.push((a, b, 0., 0.))
                }
            }
            if (parts.len() - 1) * hole * 3 <= room {
                break;
            }
            if hole > 3 {
                hole = 3
            } else {
                limit *= 2
            }
        }
        let duration = parts.iter().map(|(a, b, ..)| b - a).sum::<u64>().max(1);
        let rate = ((room - hole * (parts.len() - 1)) as f64 / duration as f64).min(0.05);
        let mut x = right as f64;
        for (a, b, start, end) in parts.iter_mut().rev() {
            *end = x;
            *start = x - (*b - *a) as f64 * rate;
            x = *start - hole as f64;
        }
        let left = parts[0].2.round() as usize;
        Self {
            parts,
            rate,
            left,
            right,
        }
    }
    fn at(&self, t: u64) -> usize {
        let mut prev = self.parts[0].2;
        for &(a, b, x, y) in &self.parts {
            if t < a {
                return ((prev + x) / 2.).round() as usize;
            }
            if t <= b {
                return (x + (t - a) as f64 * self.rate).round() as usize;
            }
            prev = y
        }
        self.right
    }
    fn ticks(&self, c: &mut Canvas, row: usize) {
        let mut taken = Vec::new();
        let dim = c.theme.dim;
        let back = c.back;
        let mut mark = |pos: usize, text: String, fade| {
            let x = pos.max(self.left).min(c.w - 1 - text.len());
            let end = x + text.len();
            if taken.iter().all(|&(a, b)| end + 2 <= a || x >= b + 2) {
                taken.push((x, end));
                c.put(row, x, &text, |_| mix(dim, back, fade), false);
            }
        };
        for (n, &(a, _, x, y)) in self.parts.iter().enumerate() {
            if y - x >= 4. || n == 0 {
                mark(x.round() as usize, clock(Some(a)), 0.3)
            }
        }
        for pair in self.parts.windows(2) {
            let gap = age(pair[1].0 - pair[0].1);
            mark(
                ((pair[0].3 + pair[1].2 - gap.len() as f64) / 2.).round() as usize,
                gap,
                0.6,
            );
        }
        mark(self.right - 2, "now".into(), 0.6);
        let step = [1800, 3600, 7200, 10800, 21600]
            .into_iter()
            .find(|&n| self.rate * n as f64 >= 12.)
            .unwrap_or(21600);
        for &(a, b, ..) in &self.parts {
            let mut tick = a.saturating_add(step - a % step);
            while tick < b {
                mark(self.at(tick), clock(Some(tick)), 0.3);
                tick = tick.saturating_add(step);
            }
        }
    }
}

struct Layout {
    step: usize,
    first: usize,
    top: usize,
    beside: bool,
    wide: usize,
    labels: Vec<String>,
}
fn sign(name: &str) -> Option<usize> {
    let mut n = 0;
    for ch in name.chars() {
        if !(ch.is_ascii_uppercase() || ch.is_ascii_digit() || " -.".contains(ch)) {
            return None;
        }
        n += glyph(ch)[0].chars().count() + 1;
    }
    n.checked_sub(1)
}
fn label(name: &str, w: usize) -> String {
    fit(name, if w >= 120 { 24 } else { 16 })
}

impl Layout {
    fn new(c: &Canvas, h: &Home, span: usize) -> Self {
        let w = c.w;
        let agents = &h.day.agents;
        let labels: Vec<_> = agents.iter().map(|a| label(&a.name, w)).collect();
        let wide = labels
            .iter()
            .map(|a| sign(&a.to_uppercase()).unwrap_or(99))
            .max()
            .unwrap_or(99);
        let big = !c.ascii && w >= 120 && wide <= 34.min(w / 5);
        let beside = span + 65 <= w;
        let n = h.items.len();
        if w >= 40 && c.rows >= 14 && !labels.is_empty() {
            for step in (1..=5).rev() {
                if step > 3 && !big || matches!(step, 2 | 3) && w < 90 {
                    continue;
                }
                let first = if step > 3 {
                    8
                } else if step > 1 || !beside {
                    7
                } else {
                    6
                };
                let top = first
                    + (labels.len() - 1) * step
                    + if step > 3 {
                        4
                    } else if step > 1 {
                        3
                    } else {
                        2
                    }
                    + usize::from(h.day.rest > 0);
                let need = if step > 1 { (n + 2).min(14) } else { n.min(6) };
                if top + need < c.rows {
                    let wide = if step > 3 {
                        wide.max(22)
                    } else {
                        labels.iter().map(|a| width(a)).max().unwrap_or_default()
                    };
                    return Self {
                        step,
                        first,
                        top,
                        beside,
                        wide,
                        labels,
                    };
                }
            }
        }
        Self {
            step: 0,
            first: 0,
            top: c.top,
            beside: false,
            wide: 0,
            labels,
        }
    }
}

/* Each bit points to a neighbour. A crossing retains the last segment's light. */
const U: u8 = 1;
const D: u8 = 2;
const L: u8 = 4;
const R: u8 = 8;
const JOINT: [char; 16] = [
    ' ', '┸', '┰', '┃', '╸', '┛', '┓', '┫', '╺', '┗', '┏', '┣', '━', '┻', '┳', '╋',
];

#[derive(Clone, Copy, Default)]
struct Wire {
    arms: u8,
    segment: usize,
    way: usize,
}
impl Wire {
    fn add(&mut self, arms: u8, segment: usize, way: usize) {
        self.arms |= arms;
        self.segment = segment;
        self.way = way;
    }
}
struct Segment<'a> {
    item: Option<&'a Item>,
    a: usize,
    b: usize,
    y: usize,
    home: usize,
    tone: Color,
    chosen: bool,
}
impl Segment<'_> {
    fn mark(&self) -> char {
        self.item.map_or('●', |i| i.mark)
    }
    fn live(&self) -> bool {
        self.item.is_none_or(|i| i.route.end.is_none())
    }
    fn hot(&self) -> bool {
        self.item.is_some_and(|i| matches!(i.kind, Wait | Fail))
    }
    fn draw(&self, wires: &mut [Wire], w: usize, n: usize, vertical: bool) {
        let Self { a, b, y, home, .. } = *self;
        if self.mark() == '–' {
            return;
        }
        let rise = y.abs_diff(home);
        if !vertical {
            for x in a..=b {
                let arms = if x == a {
                    R
                } else if x == b {
                    L
                } else {
                    R | L
                };
                wires[y * w + x].add(arms, n, rise + x - a)
            }
        } else if rise != 0 {
            for (x, from, offset) in [(a, home, 0), (b, y, rise + b - a)] {
                if x == b && self.mark() != '✓' {
                    break;
                }
                let (lo, hi) = (y.min(home), y.max(home));
                for r in lo..=hi {
                    let cell = &mut wires[r * w + x];
                    if r == lo || r == hi || cell.arms & (L | R) != L | R {
                        cell.add(
                            if r == lo {
                                D
                            } else if r == hi {
                                U
                            } else {
                                D | U
                            },
                            n,
                            offset + r.abs_diff(from),
                        )
                    }
                }
            }
        }
    }
}

impl Canvas {
    fn loop_titles(&mut self, segments: &mut [Segment<'_>], x0: usize) {
        let c = self;
        let w = c.w;
        let back = c.back;
        let theme = &c.theme.clone();

        segments.sort_by_key(|v| (!v.chosen, v.a));
        let mut used = Vec::new();
        for v in segments {
            let Some(item) = v.item else { continue };
            let room = if v.chosen {
                60.min(w - 2 - x0)
            } else {
                (v.b - v.a).saturating_sub(3)
            };
            if room < 12 {
                continue;
            }
            let mut text = fit(&item.title, room);
            let x = if v.chosen {
                (v.a + 2).min(w - 2 - width(&text))
            } else {
                v.a + 2
            };
            if let Some(left) = used
                .iter()
                .filter(|&&(y, _, end)| y == v.y && end > x)
                .map(|&(_, a, _)| a)
                .min()
            {
                if left <= x + 1 {
                    continue;
                }
                if x + width(&text) > left {
                    text = fit(&text, left - x - 1);
                }
            }
            let size = width(&text);
            if size < 12 && size < width(&item.title) {
                continue;
            }
            used.push((v.y, x, x + size + 1));
            let ink = if v.chosen {
                theme.title
            } else {
                mix(theme.dim, back, 0.12)
            };
            c.put(v.y + 1, x, &text, |_| ink, v.chosen);
        }
    }
    fn paint_wires(
        &mut self,
        segments: &[Segment<'_>],
        wires: &[Wire],
        step: usize,
        sweep: Option<f64>,
    ) {
        let c = self;
        let w = c.w;
        let back = c.back;
        let theme = &c.theme.clone();
        let t = c.t;
        let beat = 0.5 + 0.5 * (t * 2.4).sin();
        for (p, cell) in wires.iter().enumerate().filter(|(_, cell)| cell.arms != 0) {
            let (y, x) = (p / w, p % w);
            let v = &segments[cell.segment];
            let mut dim = if v.chosen || v.live() {
                0.
            } else if v.item.is_some_and(Item::seen) {
                0.80
            } else if cell.arms & (L | R) != 0 {
                0.30
            } else {
                0.52
            };
            let mut light: f64 = if v.chosen { 0.45 } else { 0. };
            if v.item.is_some_and(|i| i.kind == Run) {
                light = light.max((-(t * 34. - cell.way as f64).rem_euclid(90.) / 5.).exp());
            }
            if v.hot() {
                light = light.max(0.25 * beat)
            }
            if let Some(cross) = sweep {
                let dx = cross - x as f64;
                light = light.max(0.95 * (-(dx / 4.).powi(2)).exp());
                dim *= 1. - (-(dx / 7.).powi(2)).exp();
            }
            let fg = mix(mix(v.tone, back, dim), theme.title, light);
            c.put(
                y,
                x,
                JOINT[cell.arms as usize].encode_utf8(&mut [0; 4]),
                |_| fg,
                true,
            );
            if sweep.is_some() || v.chosen {
                c.glow(y, x, v.tone, 0.22 * light)
            }
        }
        for v in segments {
            let mut power = if v.mark() == '–' {
                0.
            } else if v.chosen {
                0.34
            } else if v.live() {
                0.24
            } else if v.item.is_some_and(Item::seen) {
                0.
            } else {
                0.12
            };
            if let Some(i) = v.item {
                power += 0.5 * flash(i, c)
            }
            let far = if step > 2 { 6 } else { 2 };
            for x in v.a - far + 1..v.b + far {
                let edge = ((x + far - v.a).min(v.b + far - x) as f64 / far as f64)
                    .min(1.)
                    .powf(1.4);
                c.glow(v.y, x, v.tone, power * edge);
                if step > 2 {
                    for y in [v.y - 1, v.y + 1] {
                        c.glow(y, x, v.tone, 0.3 * power * edge)
                    }
                }
            }
        }
    }

    fn aura(&mut self, y: usize, a: usize, b: usize, hue: Color, amount: f64) {
        if !self.rgb || self.stale.is_some() {
            return;
        }
        for x in a.saturating_sub(6)..=(b + 6).min(self.w - 1) {
            let edge = ((x + 7 - a).min(b + 7 - x) as f64 / 9.).min(1.).powf(1.3);
            for (r, soft) in [0.35, 0.8, 1., 0.8, 0.35].into_iter().enumerate() {
                self.glow((y + r).wrapping_sub(1), x, hue, amount * soft * edge)
            }
        }
    }

    /* The headline counts tasks: the tube of its last letter bends around that word. */
    fn unit(&mut self, words: &str, span: usize, run: bool) {
        let one = words.starts_with("1 ");
        let text = if one { "task" } else { "tasks" };
        let theme = &self.theme;
        let [from, to, lit] = if self.stale.is_some() {
            [theme.dim; 3]
        } else {
            [self.ends.1, theme.agent(4), theme.title]
        };
        let (a, n) = (span - 1, text.len() + 2);
        let z = a + n + 3;
        if z >= self.w {
            if span + text.len() < self.w {
                self.put(1, span + 1, text, |_| from, false)
            }
            return;
        }
        self.aura(0, a + 2, z, to, 0.17);
        let path = (a..a + 3)
            .map(|x| (1, x))
            .chain((a + 2..=z).map(|x| (0, x)))
            .chain([(1, z)])
            .chain((a + 3..=z).rev().map(|x| (2, x)));
        let joint = if words.ends_with('D') { '┱' } else { '╾' };
        let (over, under) = ("─".repeat(n), "─".repeat(n - 1));
        let tube = format!("{joint}─╯╭{over}╮│╯{under}╶");
        /* in step with the wires' light, or with the sweep of a screen at rest; none at t = 0 */
        let every = if run { 90. } else { 510. };
        for (k, ((y, x), ch)) in path.zip(tube.chars()).enumerate() {
            let gone = (self.t * 34. - 1. - k as f64).rem_euclid(every);
            let hue = mix(from, to, (x - a) as f64 / (z - a) as f64);
            let fg = mix(hue, lit, 0.16 + 0.8 * (-gone / 5.).exp());
            self.put(y, x, ch.encode_utf8(&mut [0; 4]), |_| fg, true);
        }
        self.put(1, a + 4, text, |_| lit, false);
    }
}

impl Home {
    fn circuit(&self, c: &mut Canvas, lay: &Layout, now: u64, sweep: bool) -> Axis {
        let day = &self.day;
        let step = lay.step;
        let w = c.w;
        let x0 = lay.wide + 8;
        let right = w - 4;
        let axis = Axis::new(&day.spans, x0, right);
        let lanes: HashMap<_, _> = day
            .agents
            .iter()
            .enumerate()
            .map(|(k, a)| (a.id.as_str(), lay.first + k * step))
            .collect();
        let theme = &c.theme.clone();
        let back = c.back;
        let t = c.t;
        let beat = 0.5 + 0.5 * (t * 2.4).sin();
        let sweep = sweep.then(|| x0 as f64 - 20. + t % 15. * (right - x0 + 40) as f64 / 4.7);
        let mut segments = Vec::new();
        for agent in &day.agents {
            let Some(&y) = lanes.get(agent.id.as_str()) else {
                continue;
            };
            if !c.ascii {
                c.put(
                    y,
                    x0,
                    &"─".repeat(right - x0 + 1),
                    |_| mix(theme.dim, back, 0.8),
                    false,
                );
                for pair in axis.parts.windows(2) {
                    for x in pair[0].3.round() as usize + 1..pair[1].2.round() as usize {
                        c.put(
                            y,
                            x,
                            if x % 2 == 0 { " " } else { "┄" },
                            |_| mix(theme.dim, back, 0.75),
                            false,
                        )
                    }
                }
            }
            if let Some(since) = agent.since.filter(|_| {
                agent.state == "working"
                    && !self
                        .items
                        .iter()
                        .any(|i| i.route.draw && i.route.who == agent.id && i.route.end.is_none())
            }) {
                segments.push(Segment {
                    item: None,
                    a: axis.at(since).min(right - 2),
                    b: right,
                    y,
                    home: y,
                    tone: day.hue(&agent.id, theme),
                    chosen: false,
                });
            }
        }
        if day.spans.len() > 1 {
            axis.ticks(c, lay.first - if step > 3 { 2 } else { 1 });
        }
        if step < 4 && c.stale.is_none() {
            c.put(lay.first - 2, 5, &day.crew, |_| theme.dim, false);
        }
        let own = segments.len();
        for (n, i) in self.items.iter().enumerate().filter(|(_, i)| i.route.draw) {
            let r = &i.route;
            let (Some(&y), Some(start)) = (lanes.get(r.who.as_str()), r.start) else {
                continue;
            };
            let a = axis.at(start).min(right - 2);
            let b = axis.at(r.end.unwrap_or(now)).max(a + 2);
            let home = lanes.get(r.by.as_str()).copied().unwrap_or(y);
            segments.push(Segment {
                item: Some(i),
                a,
                b,
                y,
                home,
                tone: if i.failed() {
                    theme.fail
                } else {
                    day.tone(i, theme)
                },
                chosen: n == self.selected,
            });
        }
        segments[own..].sort_by_key(|v| (v.chosen, v.item.and_then(|i| i.route.start)));
        let mut wires = vec![Wire::default(); w * lay.top];
        /* Lay all lit horizontals before the uprights that pass behind them. */
        for (n, v) in segments.iter().enumerate() {
            if v.mark() == '–' {
                c.put(
                    v.y,
                    v.a,
                    &format!("{}–", "╌".repeat(v.b - v.a)),
                    |_| mix(v.tone, back, if v.chosen { 0. } else { 0.45 }),
                    false,
                );
            }
            v.draw(&mut wires, w, n, false);
        }
        for (n, v) in segments.iter().enumerate() {
            v.draw(&mut wires, w, n, true);
        }
        c.paint_wires(&segments, &wires, step, sweep);
        for (id, start) in &day.dots {
            if let Some(&y) = lanes.get(id.as_str()) {
                let x = axis.at(*start);
                if wires[y * w + x].arms == 0 {
                    let fg = mix(day.hue(id, theme), back, 0.25);
                    c.put(y, x, "•", |_| fg, true)
                }
            }
        }
        for v in segments.iter().filter(|v| v.live() || v.mark() == '×') {
            let old = v.item.is_some_and(Item::seen);
            let fg = if old {
                mix(v.tone, back, 0.5)
            } else {
                mix(v.tone, theme.title, 0.35 + 0.5 * beat)
            };
            c.put(v.y, v.b, v.mark().encode_utf8(&mut [0; 4]), |_| fg, true);
            if !old {
                let range = usize::from(step > 1);
                for y in v.y - range..=v.y + range {
                    for x in v.b - 3..=v.b + 3 {
                        let r = y.abs_diff(v.y) as f64;
                        let dx = x.abs_diff(v.b) as f64;
                        c.glow(
                            y,
                            x,
                            v.tone,
                            (0.34 + 0.16 * beat)
                                * (-(r * r * 2.2 + dx * dx * 0.5) / 2.2).exp()
                                * if v.hot() { 1.4 } else { 1. },
                        );
                    }
                }
            }
        }
        if step > 2 {
            c.loop_titles(&mut segments, x0);
        }
        for (agent, name) in day.agents.iter().zip(&lay.labels) {
            let Some(&y) = lanes.get(agent.id.as_str()) else {
                continue;
            };
            let on = agent.state == "working" || agent.needs;
            let gone = agent.state == "left the hub";
            let hue = if agent.needs && !gone {
                theme.wait
            } else {
                day.hue(&agent.id, theme)
            };
            let tone = if on && !gone {
                mix(hue, theme.title, 0.2 + 0.25 * beat)
            } else {
                mix(
                    hue,
                    back,
                    if gone || agent.state == "offline" {
                        0.74
                    } else {
                        0.42
                    },
                )
            };
            if step > 3 {
                let x = c.sign(y - 1, 5, &name.to_uppercase(), |_| tone);
                if on && !gone {
                    c.aura(y - 1, 5, x - 2, hue, 0.16 + 0.05 * beat)
                }
                let mut state = agent.state.to_string();
                if let Some(since) = agent.since {
                    state.push_str(&format!(" for {}", age(now - since)))
                }
                c.put(
                    y + 2,
                    5,
                    &state,
                    |_| {
                        if on && !gone {
                            mix(hue, theme.title, 0.3)
                        } else {
                            mix(theme.dim, back, 0.25)
                        }
                    },
                    false,
                );
            } else {
                let mark = match agent.state {
                    "offline" | "left the hub" => "–",
                    _ if agent.needs => "!",
                    "working" => "●",
                    _ => "○",
                };
                c.put(y, 3, mark, |_| tone, on);
                c.put(y, 5, name, |_| tone, on);
            }
        }
        if day.rest > 0 {
            let rest = format!(
                "{} more agent{}{}",
                day.rest,
                if day.rest > 1 { "s" } else { "" },
                if day.free { ", all free" } else { "" }
            );
            c.put(lay.top - 2, 5, &rest, |_| mix(theme.dim, back, 0.35), false)
        }
        axis
    }
}
fn flash(i: &Item, c: &Canvas) -> f64 {
    if c.active {
        i.flash.map_or(0., |time| (1. - (c.t - time) / 0.9).max(0.))
    } else {
        0.
    }
}

impl Home {
    fn summary(&self, now: u64, room: usize) -> (String, String, bool, bool) {
        let count = |k| self.items.iter().filter(|i| i.kind == k).count();
        let need = count(Fail) + count(Wait);
        let run = count(Run);
        let next = count(Next);
        let failed = self.items.iter().filter(|i| i.seen()).count();
        let done = self
            .items
            .iter()
            .filter(|i| matches!(i.mark, '✓' | '–'))
            .count();
        let words = if need > 0 {
            format!("{need} NEED{} YOU", if need == 1 { "S" } else { "" })
        } else if run > 0 {
            format!("{run} RUNNING")
        } else if next > 0 {
            let blocked = self
                .items
                .iter()
                .filter(|i| i.kind == Next)
                .all(|i| !i.behind.is_empty());
            format!("{next} {}", if blocked { "BLOCKED" } else { "QUEUED" })
        } else if self.items.is_empty() || self.items.iter().any(|i| i.mark == '?') {
            "ALL QUIET".into()
        } else {
            "ALL DONE".into()
        };
        let mut counts = [
            (run, "running", need > 0),
            (next, "queued", need + run > 0),
            (done, "done", need + run + next + failed > 0),
            (failed, "failed", true),
        ]
        .into_iter()
        .filter(|(n, _, show)| *n > 0 && *show)
        .map(|(n, label, _)| format!("{n} {label}"))
        .collect::<Vec<_>>()
        .join(", ");
        while failed > 0 && counts.len() > room {
            let Some((_, rest)) = counts.split_once(", ") else {
                break;
            };
            counts = rest.into();
        }
        let cutoff = now.saturating_sub(DAY);
        let mut work = 0;
        let mut begin = now;
        let mut last = None;
        for i in self
            .items
            .iter()
            .filter(|i| i.route.draw && matches!(i.mark, '✓' | '×' | '●'))
        {
            let Some(a) = i.route.start else { continue };
            let b = i.route.end.unwrap_or(now);
            work += b.max(cutoff) - a.max(cutoff);
            begin = begin.min(a.max(cutoff));
            last = Some(last.unwrap_or(0).max(b));
        }
        if let Some(end) = last {
            let n = self
                .items
                .iter()
                .filter(|i| matches!(i.id, Pick::Job(_)))
                .count();
            if counts.is_empty() && n > 0 {
                counts = format!("{n} job{}", if n == 1 { "" } else { "s" });
            }
            let more = format!("{} of work since {}", took(work), clock(Some(begin)));
            if counts.is_empty() {
                counts = more;
            } else if counts.len() + 2 + more.len() <= room {
                counts.push_str(", ");
                counts += &more;
            } else {
                return (words, counts, need > 0, run > 0);
            }
            if need + run == 0 {
                let ago = format!(", the last one ended {} ago", age(now - end));
                if counts.len() + ago.len() <= room {
                    counts += &ago;
                }
            }
        }
        (words, counts, need > 0, run > 0)
    }

    fn listing(&mut self, c: &mut Canvas, s: &model::Snapshot, axis: Option<&Axis>) {
        let (w, top, sel) = (c.w, c.top, self.selected);
        let n = self.items.len();
        let space = c.rows - 1 - top;
        let table = w >= 150;
        let narrow = w < 70;
        let fields: Vec<_> = self
            .items
            .iter()
            .map(|i| {
                let r = &i.route;
                let who = label(&self.day.named(&r.name), w);
                if !i.word.is_empty() {
                    return (who, String::new(), i.word.into());
                }
                if let Some(start) = r.start {
                    (
                        who,
                        took(r.end.unwrap_or(s.captured_at) - start),
                        r.end.map_or_else(|| "now".into(), |at| clock(Some(at))),
                    )
                } else {
                    (who, String::new(), String::new())
                }
            })
            .collect();
        let whos = fields.iter().map(|v| width(&v.0)).max().unwrap_or_default();
        let longs = fields.iter().map(|v| v.1.len()).max().unwrap_or_default();
        let whens = fields.iter().map(|v| v.2.len()).max().unwrap_or_default();
        let (tw, who, duration, when, room) = if table {
            let tw = (w * 3 / 10).min(
                self.items
                    .iter()
                    .map(|i| width(&i.title) + 4 * i.behind.len())
                    .max()
                    .unwrap_or_default(),
            );
            let who = 8 + tw;
            let duration = who + whos + 3 + longs;
            let when = duration + 3 + whens;
            (tw, who, duration, when, 120.min(w - when - 7))
        } else if narrow {
            (w - 6, 0, 0, 0, w - 6)
        } else {
            let when = w - 2;
            let duration = when - whens - 2;
            let who = duration - longs - 2 - whos;
            (who - 8, who, duration, when, w - 6)
        };
        let shift = |i: &Item| 4 * i.behind.len().min((tw.saturating_sub(16) / 4).max(1));
        let block = |k: usize, less: usize| {
            let i = &self.items[k];
            let hot = matches!(i.kind, Fail | Wait);
            let here = self.opened && k == sel;
            let by = shift(i);
            let tw = tw - by;
            let room = if table { room } else { room - by };
            let inside = self
                .items
                .get(k + 1)
                .is_some_and(|next| !next.behind.is_empty());
            let full = here || less == 0 || less == 1 && by == 0;
            let mut b = Body {
                title: vec![fit(&i.title, tw)],
                ..Body::default()
            };
            if !full && !table {
                b.gap = usize::from(less == 1 && !inside);
                return b;
            }
            let r = &i.route;
            let (name, len, end) = &fields[k];
            let who = self.day.named(&r.name);
            let mut meta = match i.meta.strip_prefix(&r.name) {
                Some(rest) if rest.starts_with([',', ' ']) => format!("{who}{rest}"),
                _ => i.meta.clone(),
            };
            let note = match i.mark {
                '–' => "cancelled",
                '?' => i.meta.split_once(", ").map_or("", |(_, s)| s),
                _ => i.note.as_str(),
            };
            let peek = if here {
                i.preview(s, (w - 6).min(110).saturating_sub(by).max(1))
            } else {
                vec![]
            };
            if narrow {
                b.title = if hot {
                    wrap(&i.title, tw)
                } else {
                    capped(&i.title, tw, 2)
                };
                if b.title.is_empty() {
                    b.title.push(String::new())
                }
                if i.kind == Done {
                    meta = [name, len, end]
                        .into_iter()
                        .filter(|x| !x.is_empty())
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                }
                if i.kind == Run && r.start.is_some() {
                    meta = format!("{who}, {len}")
                }
                b.meta.push(fit(&meta, room));
                if (i.kind == Wait && !matches!(i.id, Pick::Peer(_))) || peek.is_empty() {
                    b.extra.extend(capped(note, room, if hot { 2 } else { 1 }))
                }
                b.extra.extend(peek);
                b.gap = usize::from(!inside);
            } else {
                let why = match i.kind {
                    Wait if !note.is_empty() && (!here || !matches!(i.id, Pick::Peer(_))) => {
                        format!("{meta}. {note}")
                    }
                    Wait => meta,
                    Next if !meta.ends_with(&format!(", {}", i.word)) => meta
                        .strip_prefix(&format!("{who}, "))
                        .unwrap_or(&meta)
                        .into(),
                    _ => note.into(),
                };
                let rows = capped(
                    &why,
                    room,
                    if hot && full {
                        if table {
                            3
                        } else {
                            2
                        }
                    } else {
                        1
                    },
                );
                if table {
                    b.side = rows;
                    b.gap =
                        usize::from(!inside && ((hot || by > 0) && less < 2 || !peek.is_empty()));
                    b.extra = peek
                } else {
                    if peek.is_empty() || i.kind == Wait {
                        b.extra = rows
                    }
                    b.extra.extend(peek);
                    b.gap = usize::from(!inside && (!b.extra.is_empty() || by > 0))
                }
            }
            b
        };
        let busy = self
            .items
            .iter()
            .take_while(|i| !i.quiet() || !i.behind.is_empty())
            .count();
        // Shorten the waiting branches before taking reasons away from their parents.
        let mut plan: Vec<_> = (0..busy).map(|k| block(k, 0)).collect();
        let size = |b: &Body| b.height() + b.gap;
        for less in 1..=2 {
            if plan.iter().map(size).sum::<usize>() <= space {
                break;
            }
            plan = (0..busy).map(|k| block(k, less)).collect()
        }
        /* Reserve a row for every later result before expanding earlier ones. */
        let mut spare = space.saturating_sub(plan.iter().map(size).sum::<usize>() + n - busy);
        let mut last = None;
        for k in busy..n {
            let mut b = block(k, if spare > 0 || table { 0 } else { 2 });
            if size(&b) > spare + 1 && !(self.opened && sel == k) {
                b = block(k, 2)
            }
            let i = &self.items[k];
            let stretch = if i.kind == Done {
                i.route
                    .end
                    .map(|end| {
                        axis.and_then(|ax| ax.parts.iter().position(|p| end <= p.1))
                            .unwrap_or(0)
                    })
                    .or(last)
            } else {
                last
            };
            if table && k > 0 && spare > 0 && plan[k - 1].gap == 0 && (stretch != last || k == busy)
            {
                plan[k - 1].gap = 1;
                spare -= 1
            }
            spare = spare.saturating_sub(size(&b) - 1);
            last = stretch;
            plan.push(b);
        }
        let visible = window(&mut plan, sel, space, w - 6);
        let selected = &self.items[sel];
        let b = &plan[sel];
        self.can_open = if matches!(selected.id, Pick::Peer(_)) {
            let visible_text = b
                .side
                .iter()
                .chain(&b.extra)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            !selected.note.trim().is_empty() && !visible_text.contains(selected.note.trim())
        } else {
            selected.adds_text(s, b)
        };
        let theme = &c.theme.clone();
        let back = c.back;
        let beat = 0.5 + 0.5 * (c.t * 2.4).sin();
        let mut y = top;
        let mut head = None;
        if visible.start > 0 {
            c.put(
                y,
                5,
                &format!("{} more above", visible.start),
                |_| theme.dim,
                false,
            );
            y += 1;
        }
        if visible.end < n {
            c.put(
                c.rows - 2,
                5,
                &format!("{} more below", n - visible.end),
                |_| theme.dim,
                false,
            );
        }
        for k in visible.clone() {
            let i = &self.items[k];
            let b = &plan[k];
            let chosen = k == sel;
            let hot = matches!(i.kind, Fail | Wait);
            let live = i.kind == Run;
            let hue = self.day.tone(i, theme);
            let old = if chosen || hot || live {
                0.
            } else {
                0.38f64.min(k as f64 * 0.03)
            };
            let warm = if hot {
                0.26 + 0.07 * beat
            } else if chosen {
                0.13
            } else {
                0.
            } + 0.5 * flash(i, c);
            if warm > 0. && c.rgb {
                for x in 0..w {
                    let amount = warm * (1. - x as f64 / (w as f64 * 0.8)).max(0.).powf(1.6);
                    for r in y..y + b.height() {
                        c.glow(r, x, hue, amount)
                    }
                }
            }
            let by = shift(i);
            let mut arm = "├─";
            if by == 0 {
                head = Some((y, hue));
            }
            for depth in 0..by / 4 {
                let last = depth + 1 == by / 4;
                let more = if last {
                    i.behind[depth..].contains(&true)
                } else {
                    i.behind[depth]
                };
                if more {
                    for r in y..y + b.height() {
                        c.put(r, 5 + 4 * depth, "│", |_| mix(theme.dim, back, 0.45), true);
                    }
                } else if last {
                    arm = "└─";
                }
            }
            c.put(y, 1 + by, arm, |_| mix(hue, back, 0.25 + old / 2.), true);
            let mark = if chosen { '▶' } else { i.mark };
            c.put(
                y,
                3 + by,
                mark.encode_utf8(&mut [0; 4]),
                |_| {
                    if chosen {
                        theme.title
                    } else if live {
                        mix(hue, theme.title, 0.3 * beat)
                    } else {
                        mix(hue, back, old)
                    }
                },
                true,
            );
            let ink = if chosen || hot {
                theme.title
            } else {
                mix(
                    mix(theme.title, theme.dim, if live { 0.25 } else { 0.5 }),
                    back,
                    old,
                )
            };
            for (r, line) in b.title.iter().enumerate() {
                c.put(y + r, 5 + by, line, |_| ink, chosen || hot)
            }
            if !narrow {
                let (who_text, len, end) = &fields[k];
                let bright = mix(hue, theme.title, 0.2);
                let dim = mix(theme.dim, back, old);
                let name = if chosen || live || hot {
                    bright
                } else {
                    mix(hue, back, 0.12 + old)
                };
                c.put(y, who, who_text, |_| name, chosen);
                c.put(y, duration - len.len(), len, |_| dim, false);
                c.put(
                    y,
                    when - end.len(),
                    end,
                    |_| if live || hot { bright } else { dim },
                    false,
                );
            }
            let answer = if hot {
                mix(theme.title, hue, 0.35)
            } else if chosen {
                mix(theme.title, theme.dim, 0.45)
            } else {
                mix(theme.dim, back, 0.18 + old)
            };
            for (r, line) in b.side.iter().enumerate() {
                c.put(y + r, when + 4, line, |_| answer, false)
            }
            let below = y + b.title.len().max(b.side.len());
            let detail = if self.opened && chosen {
                mix(theme.title, theme.dim, 0.5)
            } else if hot {
                mix(theme.title, hue, 0.45)
            } else {
                mix(theme.dim, back, 0.1 + old)
            };
            for (r, line) in b.meta.iter().chain(&b.extra).enumerate() {
                c.put(below + r, 5 + by, line, |_| detail, false)
            }
            y += size(b);
        }
        for r in c.sub..head.map_or(y, |(row, _)| row) {
            if c.empty_at(r, 1) {
                c.put(r, 1, "│", |_| mix(theme.dim, back, 0.45), true)
            }
        }
        if let Some((row, hue)) = head {
            c.put(row, 1, "└", |_| mix(hue, back, 0.3), true);
        }
    }
}
impl App {
    pub(in crate::tui) fn home_screen(&mut self, cols: usize, rows: usize) -> Canvas {
        let mut c = Canvas::new(self, cols, rows);
        let Some(s) = &self.snap else {
            c.waiting(self);
            return c;
        };
        let h = &mut self.home_view;
        let now = s.captured_at;
        let (words, mut facts, need, run) = h.summary(now, cols - 6);
        let span = c.header(&words, need, run, !h.items.is_empty());
        /* NEEDS YOU also counts agents at a prompt and stuck messages. */
        if !need {
            c.unit(&words, span, run)
        }
        let lay = Layout::new(&c, h, span);
        if c.stale.is_some() {
            c.facts("", "")
        } else if lay.beside {
            facts = h.summary(now, (cols - span - 7).min(90)).1;
            let dim = c.theme.dim;
            c.put(3, span + 5, &facts, |_| dim, false);
        } else {
            c.facts(&facts, "");
            let right = cols.min(92);
            let count = &h.day.crew;
            if lay.step == 0 && 5 + width(&facts) + 2 + count.len() < right {
                let dim = c.theme.dim;
                c.put(c.sub, right - 1 - count.len(), count, |_| dim, false);
            }
        }
        c.top = lay.top;
        let sweep =
            c.active && lay.step > 0 && !h.items.is_empty() && !need && !run && c.t % 15. < 4.7;
        self.moving_now =
            c.active && (run && lay.step > 0 || sweep || h.items.iter().any(|i| i.lit(c.t)));
        let axis = (lay.step > 0).then(|| h.circuit(&mut c, &lay, now, sweep));
        if h.items.is_empty() {
            let dim = c.theme.dim;
            for (r, line) in wrap(
                "Jobs and questions between your agents show up here.",
                (cols - 6).min(86),
            )
            .iter()
            .take(rows - 1 - lay.top)
            .enumerate()
            {
                c.put(lay.top + r, 5, line, |_| dim, false)
            }
        } else {
            h.listing(&mut c, s, axis.as_ref())
        }
        c
    }
}

#[cfg(test)]
mod tests;
