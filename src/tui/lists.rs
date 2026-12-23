use super::{
    asks, feed,
    home::{age, Item, Kind::*, Pick},
    jobs,
    layout::{self, fit, width},
    tube::{capped, mix, Body, Canvas},
    Act, App, KeyCode, Line,
};
use std::time::Instant;

pub(super) enum Band {
    Cable(String, String),
    Sentence(String, String),
    Fuse(u64),
}

impl App {
    pub(super) fn list_pos(&self) -> usize {
        self.list
            .iter()
            .position(|i| match &i.id {
                Pick::Ask(id) => Some(id) == self.ask_sel.as_ref(),
                Pick::Note(id) => Some(id) == self.kn_sel.as_ref(),
                Pick::Event(key) => *key == self.ev_sel,
                _ => false,
            })
            .unwrap_or(0)
    }
    fn choose(&mut self, n: usize) {
        let Some(i) = self.list.get(n) else { return };
        match &i.id {
            Pick::Ask(id) => self.ask_sel = Some(id.clone()),
            Pick::Event(key) => {
                self.ev_sel = key.filter(|_| n > 0 || self.preview || self.reading.is_some())
            }
            Pick::Note(id) => {
                if self.kn_sel.as_ref() != Some(id) {
                    self.kn_sel = Some(id.clone());
                    self.kn_detail = None;
                    self.kn_detail_stale = false;
                }
            }
            _ => unreachable!(),
        }
    }

    pub(super) fn refresh_list(&mut self) {
        let Some(s) = &self.snap else {
            self.list.clear();
            return;
        };
        let mut next = if self.asks {
            asks::rows(self, s)
        } else if self.events {
            let pre = layout::prefix(s);
            feed::items(&self.feed)
                .iter()
                .rev()
                .map(|r| r.row(pre))
                .collect()
        } else if self.knowledge {
            let Some(page) = &self.kn else {
                self.list.clear();
                return;
            };
            page.items
                .iter()
                .map(|n| {
                    let left = n.left(page.captured_at);
                    Item {
                        id: Pick::Note(n.id.clone()),
                        kind: Done,
                        at: left,
                        title: n.title.clone(),
                        mark: if left > 0 { ' ' } else { '·' },
                        meta: n.ended(page.captured_at).into(),
                        note: String::new(),
                        flash: None,
                        route: Default::default(),
                    }
                })
                .collect()
        } else {
            self.list.clear();
            return;
        };
        if !self.list.is_empty() && self.reading.is_none() {
            let old: std::collections::HashMap<_, _> =
                self.list.iter().map(|i| (&i.id, i)).collect();
            for i in &mut next {
                let prev = old.get(&i.id);
                if prev.is_none_or(|p| p.kind != i.kind || self.knowledge && p.meta != i.meta) {
                    i.flash = Some(self.home_view.seconds)
                } else {
                    i.flash = prev.and_then(|p| p.flash)
                }
            }
        }
        let picked = self.list.get(self.list_pos()).map(|i| &i.id);
        if self.preview && !next.iter().any(|i| Some(&i.id) == picked) {
            self.preview = false;
        }
        if self
            .reading
            .as_ref()
            .is_some_and(|id| !next.iter().any(|i| &i.id == id))
        {
            self.reading = None;
            self.scroll = 0;
            self.changed = Some(self.home_view.seconds);
        }
        self.list = next;
        if self.list.is_empty() {
            if self.knowledge {
                self.kn_sel = None;
                self.kn_detail = None;
                self.kn_detail_stale = false;
            }
            if self.asks {
                self.ask_sel = None;
            }
            if self.events {
                self.ev_sel = None;
            }
        } else if !self.events || self.ev_sel.is_some() {
            self.choose(self.list_pos());
        }
    }

    pub(super) fn list_key(&mut self, code: KeyCode) -> Act {
        let act = self.input.key(code);
        let pos = self.list_pos();
        let locked = self.events && feed::unnumbered(&self.feed);
        match act {
            Act::Open(false) if self.preview => {
                self.preview = false;
                if self.events && pos == 0 {
                    self.ev_sel = None;
                }
            }
            Act::Open(false) => self.go_home(),
            Act::Open(true) => {
                if let Some(i) = self.list.get(pos) {
                    if self.preview || !self.can_preview {
                        self.reading = Some(i.id.clone());
                        if let Pick::Event(key) = i.id {
                            self.ev_sel = key;
                        }
                        self.scroll = 0;
                    } else {
                        self.preview = true;
                        self.choose(pos);
                    }
                }
            }
            Act::Jobs | Act::Asks | Act::Events | Act::Knowledge => self.open_tab(act),
            Act::Move(d) if !locked => {
                let to = pos.saturating_add_signed(d as isize);
                if to != pos && to < self.list.len() {
                    self.preview = false;
                    self.choose(to);
                }
            }
            Act::Find(d) if !locked => {
                let asks = self.snap.as_ref().filter(|_| self.asks);
                let pre = asks.map(layout::prefix).unwrap_or_default();
                let data: Vec<_> = self
                    .list
                    .iter()
                    .map(|i| {
                        let id = match &i.id {
                            Pick::Ask(id) | Pick::Note(id) => id.clone(),
                            Pick::Event(key) => {
                                key.map(|(_, seq)| seq.to_string()).unwrap_or_default()
                            }
                            _ => unreachable!(),
                        };
                        let mut text = format!("{} {}", i.title, i.note);
                        if let Some(a) = asks.and_then(|s| s.ask(Some(&id))) {
                            text.push_str(&format!(
                                " {} {} {}",
                                asks::sender(a, pre),
                                layout::brief(&a.to_peer, pre),
                                i.meta
                            ));
                        }
                        (id, text)
                    })
                    .collect();
                let found = jobs::search(
                    data.iter().map(|(k, v)| (k.as_str(), v.as_str())),
                    data.get(pos).map(|p| p.0.as_str()),
                    d,
                    &self.input.query,
                );
                if let Some(n) = data.iter().position(|p| Some(&p.0) == found.as_ref()) {
                    self.copied = None;
                    self.preview = false;
                    self.choose(n)
                } else {
                    self.copied = Some((Instant::now(), "no match".into()))
                }
            }
            _ => (),
        }
        act
    }

    pub(super) fn list_problem(&self) -> Option<String> {
        if self.events {
            if let Some(e) = &self.ev_error {
                return Some(format!("! events: {e}"));
            }
            if !self.ev_loaded {
                return Some("reading the hub".into());
            }
            if feed::unnumbered(&self.feed) {
                return Some("this hub numbers no events, so only the newest opens; restart it on the current amesh".into());
            }
        } else if self.knowledge {
            if let Some(e) = &self.kn_error {
                return Some(format!(
                    "! knowledge: {e}{}",
                    if self.kn.is_some() {
                        " · showing the last read"
                    } else {
                        ""
                    }
                ));
            }
            if self.kn.is_none() {
                return Some("reading the hub".into());
            }
            if self.kn_detail_stale {
                return Some("! the last detail read failed · showing the old row".into());
            }
        } else if self.asks && self.snap.as_ref().is_some_and(|s| !s.capabilities.ask_list) {
            return Some(
                "this hub lists only the asks of jobs; restart it on the current amesh".into(),
            );
        }
        None
    }

    pub(super) fn list_screen(&mut self, cols: usize, rows: usize) -> Vec<Line<'static>> {
        let mut c = Canvas::new(self, cols, rows);
        let Some(s) = &self.snap else {
            c.waiting(self);
            return c.lines();
        };
        c.stale = c.stale.or_else(|| self.list_problem());
        if c.stale.is_some() {
            c.t = 0.;
            c.active = false;
        }
        if self.list.is_empty() {
            let (words, text) = if self.events {
                ("SILENCE", "What your agents tell each other shows up here.")
            } else if self.asks {
                ("NO ASKS", "Questions between your agents show up here.")
            } else {
                (
                    "NO NOTES",
                    "What your agents learn and write down shows up here.",
                )
            };
            if c.stale.is_some() {
                c.facts("", "")
            } else {
                c.header(words, false, false, false);
                c.message(text)
            }
            return c.lines();
        }
        let now = s.captured_at;
        let mut extra = 0;
        if self.asks {
            let stuck = self.list.iter().filter(|i| i.kind == Wait).count();
            let open = self.list.iter().filter(|i| i.kind == Run).count();
            let answered = self.list.len() - stuck - open;
            let mut counts = [(stuck, "stuck"), (open, "open"), (answered, "answered")]
                .into_iter()
                .filter(|(n, _)| *n > 0)
                .map(|(n, w)| format!("{n} {w}"));
            c.header(
                &counts.next().unwrap().to_uppercase(),
                stuck > 0,
                open > 0,
                true,
            );
            let rest = counts.collect::<Vec<_>>().join(", ");
            c.facts(
                if stuck + open == 0 {
                    "nobody is waiting"
                } else {
                    &rest
                },
                "",
            );
            self.moving_now = stuck > 0;
        } else if self.events {
            feed::trace(&mut c, &self.list, now);
            self.moving_now = c.rows >= 14 && self.list[0].flash.is_some_and(|at| c.t - at < 3.);
        } else {
            let n = self.list.iter().filter(|i| i.at > 0).count();
            let soon = self
                .list
                .iter()
                .filter(|i| i.at > 0 && i.at < 604800)
                .count();
            /* The hub puts active notes first. Only an ended row proves we have all active notes. */
            let total = self.kn.as_ref().unwrap().total;
            let ended = if n < self.list.len() {
                total.saturating_sub(n as u64)
            } else {
                0
            };
            c.header(
                &format!("{n} NOTE{}", if n == 1 { "" } else { "S" }),
                false,
                false,
                true,
            );
            let left = match soon {
                0 => "none end this week".into(),
                1 => "1 ends this week".into(),
                _ => format!("{soon} end this week"),
            };
            c.facts(
                &left,
                &if ended == 0 {
                    String::new()
                } else {
                    format!("{ended} ended")
                },
            );
            extra = total.saturating_sub(self.list.len() as u64);
        }
        let sel = self.list_pos();
        let room = c.w - 6;
        let pre = layout::prefix(s);
        let mut plan = Vec::new();
        for level in 0..=2 {
            plan.clear();
            for (n, i) in self.list.iter().enumerate() {
                let opened = self.preview && n == sel;
                let mut b = Body::default();
                match &i.id {
                    Pick::Ask(cid) => {
                        let a = s.ask(Some(cid)).unwrap();
                        b.band = Some(Band::Cable(
                            asks::sender(a, pre).into(),
                            layout::brief(&a.to_peer, pre).into(),
                        ));
                        let max = if a.open && level < 2 {
                            3
                        } else if level == 0 {
                            2
                        } else {
                            1
                        };
                        b.gap = usize::from(a.open || level < 2);
                        b.title = capped(
                            &i.title.split_whitespace().collect::<Vec<_>>().join(" "),
                            room,
                            max,
                        );
                        if a.open {
                            b.meta.push(fit(&i.meta, room));
                        } else {
                            b.extra = capped(&i.note, room, if level == 0 { 2 } else { 1 });
                        }
                        if n == sel {
                            self.can_preview = i.adds_text(s, &b);
                            if opened {
                                let mut lines = i.preview(s, room);
                                if a.open {
                                    if lines.last().is_some_and(|l| l.starts_with("y copies")) {
                                        b.extra.push(lines.pop().unwrap())
                                    }
                                    b.title = lines;
                                } else {
                                    b.extra = lines;
                                }
                            }
                        }
                    }
                    Pick::Note(id) => {
                        b.gap = usize::from(i.at > 0);
                        if i.at > 0 {
                            b.band = Some(Band::Fuse(i.at));
                        }
                        let w = if i.at > 0 || opened {
                            room
                        } else {
                            room - 1 - i.meta.len()
                        };
                        b.title = capped(
                            &i.title,
                            w,
                            if opened {
                                9
                            } else if i.at > 0 {
                                2
                            } else {
                                1
                            },
                        );
                        if n == sel {
                            let text = self
                                .kn_detail
                                .as_ref()
                                .filter(|d| d.id == *id)
                                .map_or("", |d| d.body.as_str());
                            self.can_preview = !text.is_empty() || i.title != b.title.join(" ");
                            if opened {
                                b.extra = capped(text, room, 9)
                            }
                        }
                    }
                    Pick::Event(_) => {
                        let ago = age(now.saturating_sub(i.at));
                        b.band = Some(Band::Sentence(fit(&i.title, room - ago.len() - 1), ago));
                        if opened {
                            b.extra = capped(&i.note, room, 9)
                        } else if n < 5 && !i.note.is_empty() {
                            b.extra.push(fit(i.note.lines().next().unwrap(), room))
                        }
                        if n == sel {
                            self.can_preview = !i.note.is_empty() && i.note != b.extra.join(" ");
                        }
                        b.gap = usize::from(n < 5);
                        if let Some(gap) = self
                            .list
                            .get(n + 1)
                            .map(|j| i.at.saturating_sub(j.at))
                            .filter(|&gap| gap >= 1800)
                        {
                            b.gap = 3;
                            b.lead = format!("quiet for {}", age(gap));
                        }
                    }
                    _ => unreachable!(),
                }
                plan.push(b)
            }
            if !self.asks || plan.iter().map(|b| b.height() + b.gap).sum::<usize>() <= rows - c.top
            {
                break;
            }
        }
        let items = self.list.iter().collect::<Vec<_>>();
        let (end, more) = c.hang(
            &items,
            &mut plan,
            sel,
            self.preview,
            rows - usize::from(extra > 0),
            false,
        );
        if extra > 0 && !more {
            let dim = c.theme.dim;
            c.put(
                end.min(rows - 2),
                5,
                &fit(&format!("{extra} more are not listed"), room),
                |_| dim,
                false,
            );
        }
        self.moving_now = c.active && (self.moving_now || c.motion);
        c.lines()
    }
}

impl Canvas {
    pub(super) fn paint_row(
        &mut self,
        b: &Body,
        i: &Item,
        y: usize,
        n: usize,
        selected: bool,
        tone: super::Color,
    ) {
        let t = &self.theme.clone();
        let mut r = y;
        let fade = if selected {
            0.
        } else {
            (n as f64 * 0.045).min(0.62)
        };
        let note = matches!(i.id, Pick::Note(_));
        let mut text = t.title;
        match &b.band {
            Some(Band::Cable(a, z)) => {
                self.motion |= i.kind == Run || i.flash.is_some_and(|at| self.t - at < 1.6);
                self.cable(r, i, a, z, n);
                if matches!(i.kind, Fail | Done) {
                    text = t.dim;
                }
            }
            Some(Band::Sentence(line, ago)) => {
                let verb = line
                    .split_once(' ')
                    .map(|(who, rest)| {
                        let start = 6 + width(who);
                        let len = if i.failed() {
                            "could not finish".len()
                        } else {
                            width(rest.split(' ').next().unwrap_or(""))
                        };
                        start..start + len
                    })
                    .unwrap_or_default();
                let words = mix(t.title, self.back, fade);
                let fg = mix(tone, self.back, fade);
                self.put(
                    r,
                    5,
                    line,
                    |x| if verb.contains(&x) { fg } else { words },
                    true,
                );
                self.put(r, self.w - 1 - ago.len(), ago, |_| t.dim, false);
                if !b.lead.is_empty() && y + b.height() + 1 < self.rows - 2 {
                    self.put(y + b.height() + 1, 5, &b.lead, |_| t.dim, false)
                }
            }
            Some(Band::Fuse(left)) => {
                self.fuse(r, *left);
                self.motion |= *left < 604800;
            }
            None => {
                if !selected {
                    text = t.dim;
                }
                if b.title.len() == 1 && 5 + width(&b.title[0]) + i.meta.len() < self.w - 1 {
                    self.put(y, self.w - 1 - i.meta.len(), &i.meta, |_| t.dim, false);
                }
            }
        }
        r += usize::from(b.band.is_some());
        let mut dim = false;
        for line in &b.title {
            let cut = if note {
                line.find("; ")
                    .or_else(|| line.find(" - "))
                    .map(|k| 5 + width(&line[..k]))
            } else {
                None
            };
            self.put(
                r,
                5,
                line,
                |x| {
                    if dim || cut.is_some_and(|end| x >= end) {
                        t.dim
                    } else {
                        text
                    }
                },
                false,
            );
            dim |= cut.is_some();
            r += 1
        }
        for line in &b.meta {
            self.put(r, 5, line, |_| mix(tone, t.title, 0.25), false);
            r += 1;
        }
        let fg = if matches!(i.id, Pick::Event(_)) {
            mix(t.dim, self.back, fade * 0.7)
        } else if note {
            mix(t.title, t.dim, 0.5)
        } else {
            t.title
        };
        for line in &b.extra {
            self.put(
                r,
                5,
                line,
                |_| {
                    if line.starts_with("y copies") {
                        t.dim
                    } else {
                        fg
                    }
                },
                false,
            );
            r += 1;
        }
    }
}
