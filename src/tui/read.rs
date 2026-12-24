use super::{
    home::{age, Kind::*},
    jobs::{begun, stamp},
    layout::{self, brief, fit, prefix, wrap},
    tube::{mix, Canvas},
    Act, App, KeyCode, Line, Pick,
};
use crate::wire::JobRelation;
use unicode_width::UnicodeWidthChar;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Ink {
    Body,
    Lead,
    Code,
    Quiet,
    Heading,
    Title,
    Part,
    Detail,
}
use Ink::*;
type Row = Vec<(char, Ink)>;

fn quiet(word: &str) -> bool {
    let hex = |w: &str| !w.is_empty() && w.bytes().all(|b| b.is_ascii_hexdigit());
    word == "sha256"
        || word.starts_with("http://")
        || word.starts_with("https://")
        || word.split('/').filter(|s| !s.is_empty()).count() >= 2
        || ["job-", "ask-", "kn-", "evt-", "notif-"]
            .iter()
            .any(|p| word.strip_prefix(p).is_some_and(|w| w.len() >= 6 && hex(w)))
        || word.len() >= 7 && hex(word) && word.bytes().any(|b| b.is_ascii_digit())
}

fn prose(text: &str, room: usize, mut lead: bool) -> Vec<Row> {
    let mut out = vec![];
    for raw in text.trim().lines() {
        let mut line = raw.trim();
        if line.is_empty() {
            if out.last().is_some_and(|r: &Row| !r.is_empty()) {
                out.push(vec![]);
            }
            lead = false;
            continue;
        }
        let bare = line.trim_end_matches(':');
        let heading = line
            .trim_start_matches('#')
            .strip_prefix(' ')
            .or_else(|| bare.strip_prefix("**")?.strip_suffix("**"))
            .or_else(|| {
                (line.ends_with(':')
                    && (3..=41).contains(&bare.len())
                    && bare.starts_with(|c: char| c.is_ascii_uppercase())
                    && bare
                        .chars()
                        .all(|c| c.is_alphanumeric() || " /()-".contains(c)))
                .then_some(bare)
            });
        if let Some(h) = heading {
            line = h;
        }
        let mut pad = String::new();
        if let Some((mark, rest)) = line.split_once(' ') {
            if matches!(mark, "-" | "*" | "•") {
                pad = "• ".into();
            } else if mark
                .strip_suffix(['.', ')'])
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            {
                pad = format!("{mark} ");
            }
            if !pad.is_empty() {
                line = rest.trim_start();
            }
        }
        let indent = pad.chars().count().min(4);
        let mut row: Row = pad.chars().take(indent).map(|ch| (ch, Heading)).collect();
        let (mut code, mut bold, mut position) = (false, false, 0);
        for token in line.split_whitespace() {
            let raw = token.trim_matches(['*', '`']);
            let core = raw.trim_matches(|ch: char| !ch.is_alphanumeric() && !"/~".contains(ch));
            let muted = quiet(core);
            let start = token.find(core).unwrap_or_default();
            let mut chars = token.char_indices().peekable();
            let mut word = Vec::new();
            while let Some((pos, ch)) = chars.next() {
                position += 1;
                if ch == '`' {
                    code = !code;
                    continue;
                }
                if ch == '*' && chars.next_if(|(_, c)| *c == '*').is_some() {
                    bold = !bold;
                    continue;
                }
                let inside = pos >= start && pos < start + core.len();
                let ink = if heading.is_some() {
                    Heading
                } else if code {
                    Code
                } else if muted && inside {
                    Quiet
                } else if lead || bold {
                    Lead
                } else {
                    Body
                };
                word.push((ch, ink));
                if position >= 24
                    && (matches!(ch, '。' | '；')
                        || matches!(ch, '.' | ';') && chars.peek().is_none())
                {
                    lead = false;
                }
            }
            position += 1;
            let mut used = row
                .iter()
                .map(|(c, _)| c.width().unwrap_or(0))
                .sum::<usize>();
            let len = word
                .iter()
                .map(|(c, _)| c.width().unwrap_or(0))
                .sum::<usize>();
            if used > indent && (used + 1 + len > room && len <= room - indent || used + 1 >= room)
            {
                out.push(row);
                row = vec![(' ', Body); indent];
                used = indent;
            }
            if used > indent && !word.is_empty() {
                row.push((' ', Body));
                used += 1;
            }
            for (ch, ink) in word {
                let w = ch.width().unwrap_or(0);
                if used + w > room {
                    out.push(row);
                    row = vec![(' ', Body); indent];
                    used = indent;
                }
                row.push((ch, ink));
                used += w;
            }
        }
        if !row.is_empty() {
            out.push(row);
        }
        lead = false;
    }
    out
}

impl App {
    pub(super) fn read_key(&mut self, code: KeyCode) -> Act {
        let act = self.input.key(code);
        self.input.mode = super::Mode::Normal;
        match act {
            Act::Move(n) => self.scroll = self.scroll.saturating_add_signed(n as isize),
            Act::Page(n) => {
                self.scroll = self
                    .scroll
                    .saturating_add_signed(n as isize * self.page as isize)
            }
            Act::Edge(n) => self.scroll = if n < 0 { 0 } else { usize::MAX },
            Act::Open(false) => {
                self.reading = None;
                self.scroll = 0;
            }
            Act::Jobs | Act::Asks | Act::Events | Act::Knowledge => self.open_tab(act),
            _ => (),
        }
        act
    }
    pub(super) fn read_screen(&mut self, cols: usize, rows: usize) -> Vec<Line<'static>> {
        let mut c = Canvas::new(self, cols, rows);
        let t = c.theme.clone();
        let room = c.w - 6;
        let s = self.snap.as_ref().unwrap();
        let now = s.captured_at;
        let id = self.reading.as_ref().unwrap();
        let item = self.home_view.items.iter().find(|i| i.id == *id);
        let mut parts = vec![];
        let mut details = vec![];
        let time = |label: &str, at: Option<u64>| {
            format!(
                "{label} {}",
                at.map_or_else(|| "unknown".into(), |v| stamp(v, now))
            )
        };
        let delivery = |id: &str| {
            s.peer_by_id(id)
                .map(|p| layout::delivery(s, p))
                .unwrap_or_default()
        };
        let mut event = None;
        let (words, title, meta) = match id {
            Pick::Job(id) => {
                let j = s.job(id).unwrap();
                let i = item.unwrap();
                let d = s.detail.as_ref().filter(|d| d.job_id == *id);
                let result = d.and_then(|d| d.result.as_ref()).or(j.result.as_ref());
                if let Some(r) = result.filter(|r| !r.is_empty()) {
                    parts.push(("", r.clone()));
                }
                parts.push(("the task", d.map_or(&j.prompt, |d| &d.prompt).clone()));
                details.push(format!("job {id}"));
                if let Some(cid) = &j.ask_id {
                    details.push(format!("ask {cid}"));
                    match j.relation {
                        Some(JobRelation::Missing { will_fail: true }) => details.push(
                            "ask is missing: the hub fails this job at its next check".into(),
                        ),
                        Some(JobRelation::Missing { will_fail: false }) => {
                            details.push("ask is missing; automatic settlement is disabled".into())
                        }
                        Some(JobRelation::CleanedUp) => details.push("ask was cleaned up".into()),
                        Some(JobRelation::Closed) if j.state == "running" => {
                            details.push("automatic settlement is disabled".into())
                        }
                        _ => (),
                    }
                }
                let pre = prefix(s);
                let from = brief(super::home::peer_name(s, &j.from_peer), pre);
                let worker = brief(super::home::worker(s, j), pre);
                details.push(format!("{from} to {worker}"));
                let ask = s.ask(j.ask_id.as_deref());
                details.push(time("sent", ask.and_then(|a| a.opened_at).or(j.created_at)));
                if let Some(end) = j.finished_at {
                    details.push(time("ended", Some(end)));
                    details.push(format!("took {}", age(end.saturating_sub(begun(j, s)))));
                }
                if let Some(a) = ask.filter(|a| a.open) {
                    details.push(delivery(&a.to_peer_id));
                }
                for dep in &j.depends_on {
                    details.push(match s.job(dep) {
                        Some(j) if j.state != "done" => format!("after {}, {}", j.title, j.state),
                        Some(j) => format!("after {}", j.title),
                        None => format!("after {dep}"),
                    });
                }
                for j in s.jobs.iter().filter(|j| j.depends_on.contains(id)) {
                    details.push(format!("before {}", j.title));
                }
                if self.opts.circle.is_none() {
                    details.push(format!("circle {}", j.circle));
                }
                let words = match i.kind {
                    _ if i.mark == '?' => "JOB",
                    _ if i.failed() => "FAILED",
                    Wait => "STUCK",
                    Run => "RUNNING",
                    Next => "QUEUED",
                    Done if j.state == "cancelled" => "CANCELLED",
                    _ => "DONE",
                };
                (words, wrap(&i.title, room), i.meta.clone())
            }
            Pick::Ask(id) => {
                let a = s.ask(Some(id)).unwrap();
                let d = s.ask_detail.as_ref().filter(|d| d.correlation_id == *id);
                let q = d.map_or(&a.text, |d| &d.text).trim();
                let first = q.lines().next().unwrap_or("");
                let mut title = wrap(first, room);
                let reply = d.and_then(|d| d.reply.as_ref()).or(a.reply.as_ref());
                if let Some(r) = reply.filter(|r| !r.is_empty()) {
                    parts.push(("", r.clone()));
                }
                if q != first || title.len() > 3 {
                    if title.len() > 3 {
                        title.truncate(3);
                        title[2] = layout::ellipsis(&title[2], room);
                    }
                    parts.push((if a.open { "" } else { "the question" }, q.to_owned()));
                }
                details.push(format!("ask {id}"));
                details.push(time("sent", a.opened_at));
                if let Some(end) = a.closed_at {
                    details.push(time("ended", Some(end)));
                    if let Some(start) = a.opened_at {
                        details.push(format!("took {}", age(end.saturating_sub(start))));
                    }
                }
                if a.open {
                    details.push(delivery(&a.to_peer_id));
                }
                if self.opts.circle.is_none() {
                    if let Some(p) = s.peer_by_id(&a.to_peer_id) {
                        details.push(format!("circle {}", p.circle));
                    }
                }
                let pre = prefix(s);
                let words = if super::asks::failed(a) {
                    "FAILED"
                } else if !a.open {
                    "ANSWERED"
                } else if item.is_some_and(|i| i.kind == Wait) {
                    "STUCK"
                } else {
                    "OPEN"
                };
                (
                    words,
                    title,
                    format!(
                        "{} to {}, {} ago",
                        super::asks::sender(a, pre),
                        brief(&a.to_peer, pre),
                        age(now.saturating_sub(a.opened_at.unwrap_or(now)))
                    ),
                )
            }
            Pick::Event(_) => {
                let row = self.list.iter().find(|i| i.id == *id).unwrap();
                parts.push(("", row.note.clone()));
                event = Some(c.event_hue(row.kind));
                (
                    row.meta.as_str(),
                    wrap(&row.title, room),
                    stamp(row.at, now),
                )
            }
            Pick::Note(key) => {
                use super::knowledge::{stamp as written, who};
                let page = self.kn.as_ref().unwrap();
                let n = page.items.iter().find(|n| n.id == *key).unwrap();
                let mut meta = Vec::new();
                details.push(format!("note {key}"));
                if let Some(d) = self.kn_detail.as_ref().filter(|d| d.id == *key) {
                    parts.extend([
                        ("", d.body.clone()),
                        ("holds for", d.applies_to.clone()),
                        ("evidence", d.evidence.clone()),
                    ]);
                    meta.push(d.publisher_peer.clone());
                    details.push(format!(
                        "by {}",
                        who(&d.publisher_peer, Some(&d.publisher_session))
                    ));
                    if let Some(at) = d.revoked_at {
                        details.push(format!(
                            "withdrawn {} by {}",
                            written(at),
                            who(
                                d.revoked_by_peer.as_deref().unwrap_or("-"),
                                d.revoked_by_session.as_deref()
                            )
                        ));
                        details.extend(d.revoke_reason.clone());
                    }
                }
                let (_, m, day) = super::knowledge::civil(
                    (n.created_at
                        .saturating_add(layout::utc_offset(n.created_at.max(0) as u64)))
                    .div_euclid(86400),
                );
                meta.push(format!("{} {day}", super::jobs::MONTH[m as usize - 1]));
                let ended = n.ended(page.captured_at);
                if !ended.is_empty() {
                    meta.push(ended.to_owned());
                }
                details.push(format!("written {}", written(n.created_at)));
                details.push(format!("ends {}", written(n.expires_at)));
                if self.opts.circle.is_none() {
                    details.push(format!("circle {}", n.circle))
                }
                details.push("The author reports this. The hub does not check it.".into());
                ("NOTE", wrap(&n.title, room), meta.join(", "))
            }
            Pick::Peer(_) => unreachable!(),
        };
        let warm = item.is_some_and(|i| matches!(i.kind, Wait | Fail))
            || words == "FAILED" && item.is_none();
        c.stale = c.stale.or_else(|| self.list_problem());
        if c.stale.is_some() {
            c.t = 0.;
            c.active = false;
        }
        self.moving_now = warm && c.stale.is_none();
        if let Some(ink) = event {
            c.letters(words, warm, true, (ink, ink));
        } else {
            c.header(words, warm, item.is_some_and(|i| i.kind == Run), true);
        }
        c.facts(&meta, "");
        let mut lines: Vec<Row> = Vec::new();
        let mut secondary = usize::MAX;
        let plain = |s: &str, style| s.chars().map(|ch| (ch, style)).collect::<Row>();
        for line in title {
            lines.push(plain(&line, Title));
        }
        for (n, (name, text)) in parts.into_iter().enumerate() {
            if text.is_empty() {
                continue;
            }
            lines.push(vec![]);
            if n > 0 {
                secondary = secondary.min(lines.len());
            }
            if !name.is_empty() {
                lines.push(plain(name, Part));
            }
            lines.extend(prose(&text, room, n == 0));
        }
        let commands = id.commands(s);
        if !commands.is_empty() {
            lines.push(vec![]);
            lines.push(plain("you can", Part));
            for (key, (_, cmd)) in ["y", "Y"].into_iter().zip(commands) {
                for line in wrap(&format!("{key} {cmd}"), room) {
                    lines.push(plain(&line, Code));
                }
            }
        }
        if !details.is_empty() {
            lines.push(vec![]);
            lines.push(plain("details", Part));
        }
        for d in details.iter().filter(|d| !d.is_empty()) {
            for line in wrap(d, room) {
                lines.push(plain(&line, Detail));
            }
        }
        let bottom = rows - 3;
        self.page = bottom + 1 - c.top;
        self.scroll = self.scroll.min(lines.len().saturating_sub(self.page));
        let a = self.scroll as f64 / lines.len() as f64;
        let b = ((self.scroll + self.page) as f64 / lines.len() as f64).min(1.);
        for y in c.sub..=bottom {
            if c.bend && y == c.sub {
                continue;
            }
            let here = (y - c.sub) as f64 / (bottom - c.sub).max(1) as f64;
            let on = here >= a && here <= b;
            let fg = if c.stale.is_some() {
                t.dim
            } else if on {
                mix(mix(c.ends.0, c.ends.1, here), t.title, 0.25)
            } else {
                mix(t.dim, c.back, 0.55)
            };
            c.put(y, 1, if on { "┃" } else { "│" }, |_| fg, true);
            if on {
                for x in 0..4 {
                    c.glow(
                        y,
                        x,
                        mix(c.ends.0, c.ends.1, here),
                        0.16 * (1. - x.abs_diff(1) as f64 / 3.),
                    );
                }
            }
        }
        for (n, row) in lines.iter().skip(self.scroll).take(self.page).enumerate() {
            let y = c.top + n;
            let mut x = 5;
            if row.first().is_some_and(|(_, k)| *k == Part) {
                let fg = mix(c.ends.1, t.title, 0.2);
                c.put(y, 1, "┣━", |_| fg, true);
            }
            for &(ch, ink) in row {
                let fg = match ink {
                    Body => mix(t.title, t.dim, 0.38),
                    Lead | Title => t.title,
                    Heading => mix(c.ends.0, t.title, 0.2),
                    Code => mix(t.run, t.title, 0.2),
                    Quiet => mix(t.dim, c.back, 0.25),
                    Detail => t.dim,
                    Part => mix(c.ends.1, t.title, 0.2),
                };
                let fg = if n + self.scroll >= secondary
                    && !matches!(ink, Quiet | Part | Code | Detail)
                {
                    mix(fg, t.dim, 0.55)
                } else {
                    fg
                };
                c.put(
                    y,
                    x,
                    &ch.to_string(),
                    |_| fg,
                    matches!(ink, Lead | Heading | Title | Part),
                );
                x += ch.width().unwrap_or(0);
            }
        }
        let pct = format!("{}%", (100. * b).round() as usize);
        let fg = mix(t.dim, c.back, 0.2);
        c.put(
            rows - 1,
            1,
            if c.w >= 40 {
                "esc back  j k line  space b page"
            } else {
                "esc back  j k line"
            },
            |_| fg,
            false,
        );
        c.put(rows - 1, c.w - 1 - pct.len(), &pct, |_| t.dim, false);
        if let Some(message) = self.copy_notice() {
            c.clear_footer();
            c.put(rows - 1, 0, &fit(&message, c.w), |_| t.dim, false);
        }
        c.lines()
    }
}

#[cfg(test)]
#[test]
fn prose_keeps_punctuation_and_wraps_long_words() {
    let rows=prose("## Heading\n\n- `literal` **strong** (job-a0b1c2), 123abcd sha256 x/y https://example.org\n2. 计算结果 verylongwordwithoutspaces",14,false);
    assert!(rows.iter().all(|r| r
        .iter()
        .map(|(ch, _)| ch.width().unwrap_or(0))
        .sum::<usize>()
        <= 14));
    assert_eq!(rows[0][0], ('H', Heading));
    assert!(rows[1].is_empty());
    assert_eq!(rows[2][0].0, '•');
    let all = rows
        .into_iter()
        .flatten()
        .filter(|(c, _)| !c.is_whitespace())
        .collect::<Vec<_>>();
    let text = all.iter().map(|(ch, _)| *ch).collect::<String>();
    for (needle, style) in [
        ("literal", Code),
        ("strong", Lead),
        ("job-a0b1c2", Quiet),
        ("),", Body),
        ("123abcd", Quiet),
        ("sha256", Quiet),
        ("x/y", Quiet),
        ("https://example.org", Quiet),
        ("2.", Heading),
        ("计算结果", Body),
        ("verylongwordwithoutspaces", Body),
    ] {
        let start = text[..text.find(needle).unwrap()].chars().count();
        assert!(
            all[start..start + needle.chars().count()]
                .iter()
                .all(|(_, ink)| *ink == style),
            "{needle}"
        );
    }
    assert!(!quiet("ask-a") && !quiet("job-bad") && !quiet("kn-abcdefg") && !quiet("evt-12345"));
    assert!(!quiet("deadbeef"));
}
