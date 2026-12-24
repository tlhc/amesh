use super::asks;
use super::model::{Ask, Event, Snapshot};
use super::{
    home::{age, Item as Row, Kind::*, Pick},
    layout::brief,
    tube::{mix, Canvas},
};

/* events the screen holds at most, as many as the hub keeps */
pub(crate) const KEEP: usize = 500;

/* what the events screen holds, oldest first: the hub's events, each with the hub run it was
read in */
#[derive(Clone, Debug)]
pub(crate) struct Held(pub(crate) u64, pub(crate) Box<Event>);

/* a row of the list: an event with the other records of its broadcast or fan-out, and its hub
run */
pub(crate) struct Item<'a>(pub(crate) u64, pub(crate) Vec<&'a Event>);

impl Item<'_> {
    /* what the selection holds on: the row's hub run and its first record's seq, so a ring that
    numbers from below again after the clock stepped back keeps to its own rows */
    pub fn key(&self) -> Option<(u64, u64)> {
        Some((self.0, self.1[0].seq?))
    }
}

/* the events held came from a hub that numbers none */
pub(crate) fn unnumbered(held: &[Held]) -> bool {
    held.iter().any(|h| h.1.seq.is_none())
}

/* the oldest go once more than `keep` events are held */
pub(crate) fn trim(held: &mut Vec<Held>, keep: usize) {
    let over = held.len().saturating_sub(keep);
    held.drain(..over);
}

/* the rows of the list: the records of one broadcast are one row, and so are the asks one
sender sent with one text in one second, the records of a fan-out */
pub(crate) fn items(held: &[Held]) -> Vec<Item<'_>> {
    let together = |a: &Event, b: &Event| {
        a.kind == b.kind
            && match a.kind.as_str() {
                "broadcast" => !a.id.is_empty() && a.id == b.id,
                "ask" => {
                    a.at.is_some() && (a.at, &a.from_peer, &a.text) == (b.at, &b.from_peer, &b.text)
                }
                _ => false,
            }
    };
    let mut out: Vec<Item> = Vec::new();
    for Held(ring, e) in held {
        let e: &Event = e;
        match out.last_mut().filter(|item| together(item.1[0], e)) {
            Some(item) => item.1.push(e),
            None => out.push(Item(*ring, vec![e])),
        }
    }
    out
}

pub(crate) fn opens<'a>(item: &Item, snap: &'a Snapshot) -> Option<&'a Ask> {
    match item {
        Item(_, group) if group[0].kind == "ask" => asks::order(snap)
            .into_iter()
            .find(|ask| group.iter().any(|e| e.correlation_id == ask.correlation_id)),
        _ => None,
    }
}

impl Item<'_> {
    pub(super) fn row(&self, pre: &str) -> Row {
        let e = self.1[0];
        let a = brief(
            if e.from_peer.is_empty() {
                &e.peer
            } else {
                &e.from_peer
            },
            pre,
        );
        let mut b = brief(&e.to_peer, pre).to_string();
        if self.1.len() > 1 {
            b.push_str(&format!(" and {} more", self.1.len() - 1));
        }
        let mut text = if e.text.is_empty() {
            e.message.as_deref().unwrap_or_default()
        } else {
            &e.text
        }
        .trim();
        let job = text
            .strip_prefix("job job-")
            .and_then(|s| s.split_once(": "))
            .filter(|(id, _)| !id.is_empty() && !id.contains(char::is_whitespace));
        let marked = text.strip_prefix("[failed]");
        let (title, kind, mark, meta) = match e.kind.as_str() {
            "ask" => {
                if let Some((_, body)) = job {
                    text = body;
                    (format!("{a} gave {b} a job"), Run, '●', "ASKED")
                } else {
                    (format!("{a} asked {b}"), Run, '●', "ASKED")
                }
            }
            "ack" if e.failed.unwrap_or(marked.is_some()) => {
                text = marked.unwrap_or(text).trim_start();
                text = text.strip_prefix("FAILED:").unwrap_or(text).trim_start();
                (format!("{a} could not finish"), Fail, '×', "FAILED")
            }
            "ack" => (format!("{a} answered {b}"), Done, '✓', "ANSWERED"),
            "broadcast" => (format!("{a} told everyone"), Next, '●', "TOLD"),
            "chat" | "chat_turn" => (format!("{a} said"), Next, '●', "TOLD"),
            _ => (format!("{a} told {b}"), Next, '●', "TOLD"),
        };
        Row {
            id: Pick::Event(self.key()),
            title,
            kind,
            mark,
            meta: meta.into(),
            note: text.to_owned(),
            at: e.at.unwrap_or_default(),
            word: "",
            behind: Vec::new(),
            flash: None,
            route: Default::default(),
        }
    }
}
impl Canvas {
    pub(super) fn event_hue(&self, kind: super::home::Kind) -> super::Color {
        match kind {
            Fail => self.theme.fail,
            Done => self.theme.done,
            Run => self.theme.run,
            _ => self.theme.near,
        }
    }
}
pub(super) fn trace(c: &mut Canvas, list: &[Row], now: u64) {
    let size = c.w - 3;
    let ago = |i: &Row| now.saturating_sub(i.at);
    let span = ago(list.last().unwrap()).min(86400);
    let each = [1, 2, 5, 10, 15, 30, 60, 120]
        .into_iter()
        .map(|m| m * 60)
        .find(|&d| d * size as u64 >= span)
        .unwrap_or(7200);
    let recent = list.iter().filter(|i| ago(i) < 3600).count();
    let fact = if recent > 0 {
        format!("{recent} in the last hour")
    } else {
        format!("quiet for {}", age(ago(&list[0])))
    };
    let right = format!("{} ago", age(each * size as u64));
    if c.ascii || c.rows < 14 {
        let fg = if c.stale.is_some() {
            c.theme.dim
        } else {
            c.theme.title
        };
        c.put(c.sub - 1, 1, &fact, |_| fg, true);
        c.facts("", "");
        return;
    }
    let mut bins = vec![0; size];
    for item in list {
        if let Some(b) = bins.get_mut((ago(item) / each) as usize) {
            *b += 1;
        }
    }
    let most = *bins.iter().max().unwrap();
    let mut prev = 0;
    let theme = c.theme.clone();
    let ink = if c.stale.is_some() {
        theme.dim
    } else {
        theme.done
    };
    c.put(3, 1, "┏", |_| ink, true);
    for x in 1..size {
        let count = bins[x - 1];
        let h = if count == 0 {
            0
        } else if count * 2 <= most {
            1
        } else {
            2
        };
        let pos = x as f64 / size as f64;
        let ray = list[0].flash.filter(|_| c.active).map_or(0., |at| {
            let gap = (c.t - at) * 42. - x as f64;
            if gap >= 0. {
                (-gap / 6.).exp()
            } else {
                0.
            }
        });
        let color = if c.stale.is_some() {
            theme.dim
        } else {
            mix(
                mix(mix(ink, theme.near, pos), c.back, 0.55 * pos),
                theme.title,
                ray,
            )
        };
        if h == prev {
            c.put(3 - h, x + 1, "━", |_| color, true)
        } else {
            c.put(
                3 - prev,
                x + 1,
                if h > prev { "┛" } else { "┓" },
                |_| color,
                true,
            );
            c.put(
                3 - h,
                x + 1,
                if h > prev { "┏" } else { "┗" },
                |_| color,
                true,
            );
            if h.abs_diff(prev) == 2 {
                c.put(2, x + 1, "┃", |_| color, true);
            }
        }
        for r in 0..h {
            c.glow(3 - r, x + 1, color, 0.16 * (1. - pos));
        }
        prev = h;
    }
    c.halo(20, (theme.done, theme.run), 0.12);
    c.facts(&fact, &right)
}
