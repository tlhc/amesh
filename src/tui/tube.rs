use super::home::{Item, Kind, Kind::*};
use super::jobs::Bar;
use super::{ascii, layout, App, Color, Frame, Line, Mode, Modifier, Span, Style, Theme};
use layout::{fit, width, wrap};
use unicode_width::UnicodeWidthChar;
pub(super) fn glyph(c: char) -> [&'static str; 3] {
    match c {
        '0' => ["┏━┓", "┃ ┃", "┗━┛"],
        '1' => ["╺┓ ", " ┃ ", "┏┻╸"],
        '2' => ["┏━┓", "┏━┛", "┗━╸"],
        '3' => ["┏━┓", " ━┫", "┗━┛"],
        '4' => ["╻ ╻", "┗━┫", "  ┃"],
        '5' => ["┏━╸", "┗━┓", "┗━┛"],
        '6' => ["┏━╸", "┣━┓", "┗━┛"],
        '7' => ["┏━┓", "  ┃", "  ┃"],
        '8' => ["┏━┓", "┣━┫", "┗━┛"],
        '9' => ["┏━┓", "┗━┫", "┗━┛"],
        ' ' => ["  ", "  ", "  "],
        'A' => ["┏━┓", "┣━┫", "╹ ╹"],
        'D' => ["╺┳┓", " ┃┃", "╺┻┛"],
        'E' => ["┏━╸", "┣╸ ", "┗━╸"],
        'G' => ["┏━╸", "┃╺┓", "┗━┛"],
        'I' => ["╻", "┃", "╹"],
        'L' => ["╻  ", "┃  ", "┗━╸"],
        'N' => ["┏┓╻", "┃┃┃", "╹┗┛"],
        'O' => ["┏━┓", "┃ ┃", "┗━┛"],
        'Q' => ["┏━┓", "┃┓┃", "┗┻┛"],
        'R' => ["┏━┓", "┣┳┛", "╹┗╸"],
        'S' => ["┏━┓", "┗━┓", "┗━┛"],
        'T' => ["╺┳╸", " ┃ ", " ╹ "],
        'U' => ["╻ ╻", "┃ ┃", "┗━┛"],
        'Y' => ["╻ ╻", "┗┳┛", " ╹ "],
        'B' => ["┏┓ ", "┣┻┓", "┗━┛"],
        'J' => ["  ╻", "  ┃", "┗━┛"],
        'P' => ["┏━┓", "┣━┛", "╹  "],
        'X' => ["╻ ╻", "┗┳┛", "┏┻┓"],
        '-' => ["  ", "╺╸", "  "],
        '.' => [" ", " ", "╹"],
        'Z' => ["╺━┓", "┏━┛", "┗━╸"],
        'C' => ["┏━╸", "┃  ", "┗━╸"],
        'F' => ["┏━╸", "┣╸ ", "╹  "],
        'H' => ["╻ ╻", "┣━┫", "╹ ╹"],
        'K' => ["╻┏╸", "┣┻┓", "╹ ╹"],
        'M' => ["┏┳┓", "┃┃┃", "╹ ╹"],
        'V' => ["╻ ╻", "┃┏┛", "┗┛ "],
        'W' => ["╻ ╻", "┃╻┃", "┗┻┛"],
        _ => unreachable!(),
    }
}

pub(super) fn mix(a: Color, b: Color, t: f64) -> Color {
    let (Color::Rgb(r, g, b1), Color::Rgb(x, y, z)) = (a, b) else {
        return a;
    };
    let channel = |a: u8, b: u8| (a as f64 + (b as f64 - a as f64) * t.clamp(0., 1.)).round() as u8;
    Color::Rgb(channel(r, x), channel(g, y), channel(b1, z))
}

pub(super) struct Canvas {
    pub w: usize,
    pub rows: usize,
    pub top: usize,
    pub sub: usize,
    pub stale: Option<String>,
    pub t: f64,
    pub active: bool,
    pub motion: bool,
    pub rgb: bool,
    pub theme: Theme,
    pub ends: (Color, Color),
    pub bend: bool,

    cells: Vec<Vec<(char, Style)>>,
    pub ascii: bool,
    color: bool,
    pub back: Color,
}

impl Canvas {
    pub fn put(
        &mut self,
        y: usize,
        mut x: usize,
        text: &str,
        fg: impl Fn(usize) -> Color,
        bold: bool,
    ) {
        let Some(row) = self.cells.get_mut(y) else {
            return;
        };
        for ch in text.chars().map(layout::expand_tab) {
            let ch = if self.ascii { ascii(ch) } else { ch };
            let w = ch.width().unwrap_or(0);
            if w == 0 {
                continue;
            }
            if x + w > row.len() {
                break;
            }
            let style = &mut row[x].1;
            if self.color {
                style.fg = Some(fg(x));
            }
            style.add_modifier.set(Modifier::BOLD, bold);
            row[x].0 = ch;
            if w == 2 {
                row[x + 1].0 = '\0';
            }
            x += w;
        }
    }

    pub fn glow(&mut self, y: usize, x: usize, hue: Color, amount: f64) {
        if self.rgb && self.stale.is_none() && amount > 0.012 && y < self.rows && x < self.w {
            let bg = &mut self.cells[y][x].1.bg;
            *bg = Some(mix(bg.unwrap_or(self.back), hue, amount));
        }
    }

    pub fn empty_at(&self, y: usize, x: usize) -> bool {
        self.cells[y][x].0 == ' '
    }
    /* HOME already has one cell per column. Reflowing the entire pane through
    Paragraph repeats width and grapheme work on every animation frame. */
    pub fn paint(self, frame: &mut Frame, footer: &Line<'_>) {
        let area = frame.area();
        let buffer = frame.buffer_mut();
        for (dst, row) in buffer
            .content
            .chunks_exact_mut(self.w)
            .zip(self.cells)
            .take(self.rows - 1)
        {
            for (cell, (ch, style)) in dst.iter_mut().zip(row) {
                if ch != '\0' {
                    if ch != ' ' {
                        cell.set_char(ch);
                    }
                    cell.set_style(style);
                }
            }
        }
        buffer.set_line(area.x, area.bottom() - 1, footer, area.width);
    }

    pub fn lines(self) -> Vec<Line<'static>> {
        self.cells
            .into_iter()
            .map(|row| {
                let mut spans = Vec::new();
                let mut text = String::new();
                let mut style = Style::default();
                for (ch, next) in row {
                    if ch == '\0' {
                        continue;
                    }
                    if next != style && !text.is_empty() {
                        spans.push(Span::styled(std::mem::take(&mut text), style));
                    }
                    style = next;
                    text.push(ch);
                }
                spans.push(Span::styled(text, style));
                Line::from(spans)
            })
            .collect()
    }
}

pub(super) fn capped(text: &str, room: usize, max: usize) -> Vec<String> {
    let mut lines: Vec<_> = text
        .trim()
        .lines()
        .flat_map(|line| wrap(line, room))
        .take(max + 1)
        .collect();
    if lines.len() > max {
        lines.truncate(max);
        lines[max - 1] = layout::ellipsis(&lines[max - 1], room);
    }
    lines
}

#[derive(Default)]
pub(super) struct Body {
    pub arm: &'static str,
    pub dark: bool,
    pub lead: String,
    pub bar: Option<Bar>,
    pub band: Option<super::lists::Band>,

    pub title: Vec<String>,
    pub meta: Vec<String>,
    pub side: Vec<String>,
    pub extra: Vec<String>,
    pub gap: usize,
}

impl Body {
    pub fn height(&self) -> usize {
        self.title.len().max(self.side.len())
            + self.meta.len()
            + usize::from(self.bar.is_some() || self.band.is_some())
            + self.extra.len()
    }
}

/* Reserve both counts even when an opened item alone fills a short pane. */
pub(super) fn window(
    plan: &mut [Body],
    sel: usize,
    space: usize,
    room: usize,
) -> std::ops::Range<usize> {
    let n = plan.len();
    for (idx, b) in plan.iter_mut().enumerate() {
        let available = space - usize::from(idx > 0) - usize::from(idx + 1 < n);
        if b.height() > available {
            b.gap = 0;
            b.title.truncate(1);
            b.side.truncate(available);
            b.meta
                .truncate(available - 1 - usize::from(b.band.is_some()));
            let left = available.saturating_sub(
                b.title.len().max(b.side.len())
                    + b.meta.len()
                    + usize::from(b.bar.is_some() || b.band.is_some()),
            );
            b.extra.truncate(left);
            if let Some(last) = b.extra.last_mut() {
                *last = layout::ellipsis(last, room);
            }
        }
    }
    let mut start = 0;
    let mut used = 0;
    for (i, b) in plan.iter().enumerate() {
        let end = space - usize::from(i + 1 < n);
        while used + b.height() + usize::from(start > 0) > end {
            if start == sel || i > sel {
                return start..i;
            }
            used -= plan[start].height() + plan[start].gap;
            start += 1;
        }
        used += b.height() + b.gap;
    }
    start..n
}

impl Canvas {
    pub fn new(a: &App, cols: usize, rows: usize) -> Self {
        let stale = a
            .error
            .as_ref()
            .map(|e| a.stale(e))
            .or_else(|| (!a.fresh()).then(|| format!("○ {}", a.age())));
        let home = a.home && a.reading.is_none();
        let rgb = a.home_view.rgb && a.opts.color && !a.opts.ascii;
        let active = stale.is_none() && a.opts.anim && (!home || rgb);
        let w = if home { cols } else { cols.min(92) };
        Self {
            cells: vec![vec![(' ', Style::default()); w]; rows],
            ascii: a.opts.ascii,
            color: a.opts.color,
            back: a.home_view.back,
            rows,
            w,
            stale,
            active,
            motion: false,
            rgb,
            t: if active { a.home_view.seconds } else { 0. },
            theme: a.opts.theme.clone(),
            top: if rows < 14 { 2 } else { 6 },
            sub: if rows < 14 { 1 } else { 4 },
            ends: (Color::Reset, Color::Reset),
            bend: false,
        }
    }
    pub fn header(&mut self, words: &str, warm: bool, running: bool, line: bool) -> usize {
        let theme = &self.theme;
        let ends = if warm {
            (theme.fail, theme.wait)
        } else if words.ends_with("NOTE") || words.ends_with("NOTES") {
            (theme.near, theme.run)
        } else if running {
            (theme.run, theme.near)
        } else {
            (theme.done, theme.run)
        };
        self.letters(words, warm, line, ends)
    }

    pub fn sign(
        &mut self,
        y: usize,
        mut x: usize,
        text: &str,
        shade: impl Fn(usize) -> Color,
    ) -> usize {
        for ch in text.chars() {
            let font = glyph(ch);
            for (r, line) in font.iter().enumerate() {
                self.put(y + r, x, line, &shade, true);
            }
            x += font[0].chars().count() + 1;
        }
        x
    }

    pub fn letters(&mut self, words: &str, warm: bool, line: bool, ends: (Color, Color)) -> usize {
        let canvas = self;
        let theme = &canvas.theme.clone();
        let (w, rows) = (canvas.w, canvas.rows);
        let stale = canvas.stale.clone();
        let beat = 0.5 + 0.5 * (canvas.t * 2.4).sin();
        canvas.ends = ends;
        let span = words
            .chars()
            .map(|ch| glyph(ch)[0].chars().count() + 1)
            .sum::<usize>();
        let shade = |x: usize| {
            if stale.is_some() {
                theme.dim
            } else if ends.0 == ends.1 {
                ends.0
            } else {
                mix(
                    mix(ends.0, ends.1, x.saturating_sub(1) as f64 / span as f64),
                    theme.title,
                    0.16 + if warm { 0.12 * beat } else { 0. },
                )
            }
        };
        let compact = rows < 14;

        let sub = canvas.sub;
        let big = !canvas.ascii && !compact && span < w;
        if big {
            canvas.sign(1, 1, words, shade);
            if line {
                let join = match canvas.cells[3][1].0 {
                    '┗' => "┣",
                    '╹' => "┃",
                    '╺' => "┏",
                    _ => "",
                };
                canvas.put(3, 1, join, shade, true);
            }
        } else {
            let lead = if !line {
                ""
            } else if canvas.ascii {
                "+ "
            } else {
                "┏ "
            };
            canvas.put(
                sub - 1,
                1,
                &format!("{lead}{}", words.to_lowercase()),
                shade,
                true,
            );
        }
        canvas.bend = big && line && words.starts_with(['4', '7']);
        if canvas.bend {
            canvas.put(4, 1, "┏━┛", shade, true);
        }
        if !compact {
            canvas.halo(span, ends, if warm { 0.17 + 0.06 * beat } else { 0.12 });
        }
        if big {
            span
        } else {
            w
        }
    }
    pub fn halo(&mut self, span: usize, ends: (Color, Color), strength: f64) {
        if self.rgb && self.stale.is_none() {
            for (y, soft) in [0.30, 0.75, 1., 0.80, 0.42, 0.16].into_iter().enumerate() {
                for x in 0..self.w.min(span + 12) {
                    let fall = soft * ((span + 12 - x) as f64 / 16.).min(1.).powf(1.4);
                    self.glow(
                        y,
                        x,
                        mix(ends.0, ends.1, x as f64 / span as f64),
                        strength * fall,
                    );
                }
            }
        }
    }
    pub fn facts(&mut self, left: &str, right: &str) {
        let (w, r) = (self.w, self.sub);
        let dim = self.theme.dim;
        if let Some(error) = &self.stale {
            let wait = self.theme.wait;
            self.put(r, 5, &fit(error, w - 6), |_| wait, false);
            return;
        }
        self.put(r, 5, &fit(left, w - 6), |_| dim, false);
        if 5 + width(left) + 2 + width(right) < w {
            self.put(r, w - 1 - width(right), right, |_| dim, false);
        }
    }
    pub fn message(&mut self, text: &str) {
        let dim = self.theme.dim;
        for (k, line) in wrap(text, self.w - 6)
            .iter()
            .take(self.rows - 1 - self.top)
            .enumerate()
        {
            self.put(self.top + k, 5, line, |_| dim, false);
        }
    }
    pub fn hue(&self, kind: Kind, n: usize, span: usize) -> Color {
        let t = &self.theme;
        match kind {
            Fail => t.fail,
            Wait => t.wait,
            Next | Done => t.dim,
            Run => mix(t.run, t.near, n as f64 / span.max(8) as f64),
        }
    }
    pub fn hang(
        &mut self,
        items: &[&Item],
        plan: &mut [Body],
        sel: usize,
        opened: bool,
        rows: usize,
        jobs: bool,
    ) -> (usize, bool) {
        let canvas = self;
        let theme = &canvas.theme.clone();
        let (w, top, sub, t, back) = (canvas.w, canvas.top, canvas.sub, canvas.t, canvas.back);
        let stale = canvas.stale.is_some();
        let active = canvas.active;
        let glow = canvas.rgb && !stale;
        let beat = 0.5 + 0.5 * (t * 2.4).sin();
        let visible = window(plan, sel, rows - 1 - top, w - 6);
        let mut y = top;
        if visible.start > 0 {
            canvas.put(
                y,
                5,
                &format!("{} more above", visible.start),
                |_| theme.dim,
                false,
            );
            y += 1;
        }
        let more = visible.end < plan.len();
        if more {
            canvas.put(
                rows - 2,
                5,
                &format!("{} more below", plan.len() - visible.end),
                |_| theme.dim,
                false,
            );
        }
        /* Record the visible branches so light can run down to each running title. */
        let mut heads = Vec::new();
        let mut order = 0usize;
        let first = visible.start;
        for n in visible {
            let i = items[n];
            let b = &plan[n];
            canvas.motion |= i.lit(t);
            let col = if b.arm.is_empty() { 5 } else { 7 };
            let event = matches!(i.id, super::Pick::Event(_));
            let tone = if event {
                canvas.event_hue(i.kind)
            } else if let Some(super::lists::Band::Fuse(left)) = b.band {
                canvas.fuse_hue(left)
            } else if jobs && i.failed() {
                theme.fail
            } else if jobs && i.kind == Done {
                theme.done
            } else {
                canvas.hue(i.kind, y - top, rows - 2 - top)
            };
            let hot = !event && (i.kind == Wait || i.kind == Fail && b.band.is_none());
            let pulse = (t * 15. + order as f64 * 11.) % 58.;
            heads.push((y, i, tone, pulse));
            if i.kind == Run {
                order += 1;
            }
            if glow && !i.seen() {
                let flash = i
                    .flash
                    .filter(|_| active)
                    .map_or(0., |at| (1. - (t - at) / 0.9).max(0.));
                let amount = if hot { 0.30 + 0.07 * beat } else { 0. } + 0.5 * flash;
                if amount > 0. {
                    for x in 0..w {
                        let fall = if x == 0 {
                            0.7
                        } else {
                            (1. - (x - 1) as f64 / (w as f64 * 0.9)).max(0.).powf(1.5)
                        };
                        for row in y..y + b.height() {
                            canvas.glow(row, x, tone, amount * fall);
                        }
                    }
                }
            }
            if b.band.is_some() || matches!(i.id, super::Pick::Note(_)) {
                canvas.paint_row(b, i, y, n, n == sel, tone);
                y += b.height() + b.gap;
                continue;
            }
            let gone = pulse - y as f64 - 1.;
            let title = |x: usize| {
                if b.bar.is_some() {
                    return if n == sel || hot {
                        theme.title
                    } else {
                        mix(
                            theme.title,
                            theme.dim,
                            if i.kind == Next { 0.9 } else { 0.6 },
                        )
                    };
                }
                if i.kind == Run {
                    let soft = if n == sel {
                        theme.title
                    } else {
                        mix(theme.title, theme.dim, 0.42)
                    };
                    let wave = 1.25 * (-((gone - (x - 5) as f64) / 4.5).powi(2)).exp();
                    mix(soft, mix(tone, theme.title, 0.55), wave)
                } else if hot || n == sel {
                    theme.title
                } else {
                    theme.dim
                }
            };
            if !b.lead.is_empty() {
                canvas.put(y, col, &b.lead, |_| mix(theme.dim, back, 0.2), false);
            }
            for line in &b.title {
                canvas.put(y, col + b.lead.len(), line, title, hot);
                y += 1;
            }
            if let Some(bar) = &b.bar {
                bar.draw(canvas, y, i, tone, order.saturating_sub(1));
                y += 1;
            }
            for meta in &b.meta {
                let fg = if i.quiet() {
                    mix(theme.dim, back, 0.25)
                } else {
                    mix(tone, theme.title, 0.25)
                };
                canvas.put(y, col, meta, |_| fg, false);
                y += 1;
            }
            let fg = if n == sel && opened {
                mix(theme.title, theme.dim, 0.6)
            } else if hot {
                mix(theme.title, theme.dim, 0.45)
            } else {
                mix(theme.dim, back, 0.35)
            };
            for line in &b.extra {
                let ink = if line.starts_with("y copies the command") {
                    theme.dim
                } else {
                    fg
                };
                canvas.put(y, col, line, |_| ink, false);
                y += 1;
            }
            y += b.gap;
        }

        let mut turn = 0;
        let mut turns = Vec::new();
        for (p, (row, ..)) in heads.iter().enumerate() {
            if !plan[first + p].arm.starts_with('┃') || p == 0 {
                turn = *row;
            }
            turns.push(turn);
        }
        let last = turn;
        let ray = |r: usize, row: usize, pulse: f64| {
            let d = pulse - r as f64 + 3.;
            if d >= 0. && r <= row {
                (-d / 2.6).exp()
            } else {
                0.
            }
        };
        let mut trunk = sub;
        for (pos, &(row, i, tone, pulse)) in heads.iter().enumerate() {
            let block = &plan[first + pos];
            let thin = !jobs
                && i.quiet()
                && !matches!(i.id, super::Pick::Event(_))
                && !matches!(block.band, Some(super::lists::Band::Fuse(_)));
            let prev = heads[pos.saturating_sub(1)].2;
            for r in trunk..row {
                if canvas.bend && r == 4 {
                    continue;
                }
                let light = |second: bool| {
                    heads
                        .iter()
                        .enumerate()
                        .filter(|(k, (_, j, ..))| {
                            j.kind == Run
                                && !matches!(j.id, super::Pick::Event(_))
                                && (!second || turns[*k] == turns[pos])
                        })
                        .map(|(k, (rr, _, _, p))| ray(r, if second { *rr } else { turns[k] }, *p))
                        .fold(0., f64::max)
                };
                if r <= last {
                    let fg = if stale {
                        theme.dim
                    } else {
                        mix(
                            if block.dark {
                                mix(theme.dim, back, 0.45)
                            } else {
                                mix(prev, back, 0.25)
                            },
                            theme.title,
                            light(false),
                        )
                    };
                    canvas.put(
                        r,
                        1,
                        if thin {
                            "│"
                        } else if block.dark {
                            "┇"
                        } else {
                            "┃"
                        },
                        |_| fg,
                        true,
                    );
                }
                if pos > 0 && block.arm.starts_with('┃') {
                    let fg = if stale {
                        theme.dim
                    } else {
                        mix(
                            if block.dark {
                                mix(theme.dim, back, 0.5)
                            } else {
                                mix(prev, back, 0.35)
                            },
                            theme.title,
                            light(true),
                        )
                    };
                    canvas.put(r, 3, if block.dark { "╏" } else { "┃" }, |_| fg, true);
                }
            }
            trunk = row + 1;
            let d = pulse - row as f64 + 2.;
            let light = match i.kind {
                _ if matches!(i.id, super::Pick::Event(_))
                    || i.failed() && block.band.is_some() =>
                {
                    0.
                }
                Run if d >= 0. => (-d / 3.2).exp(),
                Fail | Wait => 0.35 * beat,
                _ => 0.,
            };
            let arm = if stale {
                theme.dim
            } else {
                mix(tone, theme.title, light)
            };
            let end = row >= last;
            let branch = if block.arm.is_empty() {
                match (thin, end) {
                    (true, true) => "└─",
                    (true, false) => "├─",
                    (false, true) => "┗━",
                    _ => "┣━",
                }
            } else {
                block.arm
            };
            let mut branch = branch.to_string();
            if pos == 0 && block.arm.starts_with('┃') {
                branch = if end {
                    "┗━━━".into()
                } else {
                    "┣━━━".into()
                };
            } else if end && jobs {
                branch = branch.replacen('┣', "┗", 1);
                if block.arm.starts_with('┃') {
                    branch = block.arm.replacen('┃', " ", 1);
                }
            }
            if canvas.ascii {
                branch = branch.replace('━', "-");
            }
            canvas.put(
                row,
                1,
                &branch,
                |_| {
                    if block.dark && !stale {
                        mix(theme.dim, back, 0.35)
                    } else {
                        arm
                    }
                },
                true,
            );
            if matches!(block.band, Some(super::lists::Band::Fuse(_))) {
                canvas.put(row, 3, "━━", |_| arm, true);
                if sel != pos + first {
                    continue;
                }
            }
            let chosen = sel == pos + first;
            canvas.put(
                row,
                if block.arm.is_empty() { 3 } else { 5 },
                &if chosen { '▶' } else { i.mark }.to_string(),
                |_| if chosen { theme.title } else { arm },
                true,
            );
        }
        (y, more)
    }
}

impl Canvas {
    pub fn clear_footer(&mut self) {
        self.cells[self.rows - 1].fill((' ', Style::default()));
    }
    pub fn waiting(&mut self, a: &App) {
        let wait = self.theme.wait;
        for (i, l) in wrap(a.error.as_deref().unwrap_or("waiting for the hub"), self.w)
            .iter()
            .take(self.rows - 2)
            .enumerate()
        {
            self.put(i + 1, 0, l, |_| wait, false);
        }
    }
}
impl App {
    pub(super) fn footer(&self, cols: usize) -> Line<'static> {
        let w = cols.min(92);
        let t = &self.opts.theme;
        let dim = mix(t.dim, self.home_view.back, 0.2);
        let mut spans = vec![Span::raw(" ")];
        let mut x = 1;
        let mut add = |text: &str, chosen: bool| {
            if x + text.len() <= w {
                let mut style = Style::default();
                if self.opts.color {
                    style = style.fg(if chosen { t.title } else { dim });
                }
                if chosen {
                    style = style.add_modifier(Modifier::BOLD);
                }
                spans.push(Span::styled(text.to_owned(), style));
                spans.push(Span::raw("  "));
                x += text.len() + 2;
            }
        };
        let notice = match &self.input.mode {
            Mode::Search(q) => Some(format!("/{q}_")),

            _ => self.copy_notice(),
        };
        if let Some(text) = notice {
            return Line::styled(
                fit(&text, cols),
                if self.opts.color {
                    Style::default().fg(dim)
                } else {
                    Style::default()
                },
            );
        }
        {
            let tabs = [
                ("esc home", false),
                ("c jobs", self.on_jobs()),
                ("a asks", self.asks && !self.events),
                ("e events", self.events),
                ("i notes", self.knowledge),
            ];
            let tabs = &tabs[usize::from(self.home)..];
            let narrow = tabs.iter().map(|(label, _)| label.len() + 2).sum::<usize>() > w + 1;
            for &(text, chosen) in tabs {
                add(
                    if narrow && !chosen {
                        text.split_whitespace().next().unwrap()
                    } else {
                        text
                    },
                    chosen,
                );
            }
            if !narrow {
                if self.home && self.home_view.unseen() {
                    add("x seen", false);
                }
                if self.on_jobs() {
                    add("tab next", false);
                    add(if self.timeline { "t jobs" } else { "t time" }, false);
                }
                add("enter open", false);
                add("q quit", false);
            }
        }
        spans.pop();
        Line::from(spans)
    }
    pub(super) fn strike(&mut self, frame: &mut Frame) {
        let Some(since) = self.changed else {
            return;
        };
        let age = self.home_view.seconds - since;
        if age >= 0.4
            || !self.moving()
            || self.error.is_some()
            || !self.opts.color
            || !self.home_view.rgb
            || self.opts.ascii
        {
            return;
        }
        self.moving_now = true;
        let area = frame.area();
        let front = age / 0.4 * (area.width as f64 + 2. * area.height as f64);
        for y in 0..area.height {
            for x in 0..area.width {
                let d = front - x as f64 - 2. * y as f64;
                let cell = &mut frame.buffer_mut()[(area.x + x, area.y + y)];
                if d < 0. {
                    cell.reset();
                } else if d < 9. {
                    cell.fg = mix(self.opts.theme.title, cell.fg, d / 9.);
                }
            }
        }
    }
}
