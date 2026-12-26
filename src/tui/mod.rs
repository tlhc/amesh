mod asks;
mod feed;
mod home;
mod input;
mod jobs;
mod knowledge;
mod layout;
mod model;
mod read;
#[cfg(test)]
mod tests;
mod theme;
mod tube;

use crate::cli::http::HubError;
use home::Pick;
use input::{Act, Input, Mode};
mod lists;
use model::{Chain, Snapshot};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::crossterm::SynchronizedUpdate;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use theme::Theme;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(crate) struct Opts {
    pub circle: Option<String>,
    pub ascii: bool,
    pub color: bool,
    pub anim: bool,
    pub theme: Theme,
}

#[derive(Default)]
enum Background {
    #[default]
    Waiting,
    Escape,
    Reply(String),
    Terminator,
    Done,
}

enum Screen {
    Home(tube::Canvas, Line<'static>),
    Lines(Vec<Line<'static>>),
}
pub(crate) struct App {
    opts: Opts,
    snap: Option<Snapshot>,
    error: Option<String>,
    last_ok: Option<f64>,
    groups: Vec<Chain>,
    reading: Option<Pick>,
    changed: Option<f64>,
    preview: bool,
    can_preview: bool,
    moving_now: bool,
    sel: Option<String>,
    input: Input,
    copied: Option<(Option<f64>, String)>,
    /* the reading view's first shown line, and how many lines a page is */
    scroll: usize,
    page: usize,
    snaps: u64,
    asks: bool,
    ask_sel: Option<String>,
    events: bool,
    /* time view of the selected group */
    timeline: bool,
    feed: Vec<feed::Held>,
    ring: u64,
    ev_sel: Option<(u64, u64)>,
    ev_error: Option<String>,
    epoch: String,
    home: bool,
    home_view: home::Home,
    /* the knowledge screen: the fetched page, its own error, the list selection and order,
    and the detail the reading view holds */
    knowledge: bool,
    kn: Option<knowledge::Page>,
    kn_error: Option<String>,
    kn_sel: Option<String>,
    list: Vec<home::Item>,
    ev_loaded: bool,
    kn_detail: Option<knowledge::Detail>,
    kn_detail_stale: bool,
}

fn hub_trouble(error: &str) -> Option<&'static str> {
    if error.starts_with(crate::cli::HUB_RESPONSE_INCOMPLETE) {
        Some("hub response incomplete")
    } else if error.starts_with(crate::cli::HUB_CONNECT_FAILED) {
        Some("hub unreachable")
    } else {
        None
    }
}

fn snapshot_error(error: Box<dyn std::error::Error>) -> String {
    match error.downcast_ref::<HubError>() {
        Some(HubError::Status { code: 404, .. }) => {
            "this hub has no /snapshot; restart it on the current amesh".into()
        }
        Some(HubError::Status { code: 401, .. }) => {
            "the hub refused the token; check AMESH_TOKEN".into()
        }
        _ => error.to_string(),
    }
}

impl App {
    fn copy_command(&mut self, index: usize, tmux: bool, out: &mut impl std::io::Write) {
        if self.events || self.knowledge {
            return;
        }
        let snap = self.snap.as_ref();
        let (ask, job) = match (
            self.home || self.reading.is_some(),
            self.reading.as_ref().or_else(|| self.home_view.pick()),
        ) {
            (true, Some(Pick::Ask(cid))) => (Some(cid.as_str()), None),
            (true, Some(Pick::Job(id))) => (None, Some(id.as_str())),
            (true, _) => (None, None),
            (false, _) if self.asks => (self.ask_sel.as_deref(), None),
            (false, _) => (None, self.sel.as_deref()),
        };
        let commands = match ask {
            Some(_) => snap.and_then(|s| s.ask(ask)).map(asks::commands),
            None => snap.and_then(|s| s.job(job?)).map(layout::job_commands),
        };
        let Some((_, command)) = commands.into_iter().flatten().nth(index) else {
            return;
        };
        let notice = match send_clipboard(&command, tmux, out) {
            Ok(()) => format!(
                "{}sent to clipboard (OSC 52): {command}",
                if tmux {
                    "tmux: set-clipboard on · "
                } else {
                    ""
                }
            ),
            Err(error) => format!("copy failed: {error}"),
        };
        self.copied = Some((None, notice));
    }

    fn copy_notice(&self) -> Option<String> {
        self.copied
            .as_ref()
            .filter(|(shown, _)| shown.is_none_or(|at| self.home_view.seconds - at < 2.))
            .map(|(_, notice)| notice.clone())
    }

    pub fn new(opts: Opts) -> Self {
        Self {
            opts,
            snap: None,
            error: None,
            last_ok: None,
            groups: Vec::new(),
            reading: None,
            changed: None,
            preview: false,
            can_preview: true,
            moving_now: false,
            sel: None,
            input: Input::new(),
            copied: None,
            scroll: 0,
            page: 10,
            snaps: 0,
            asks: false,
            ask_sel: None,
            events: false,
            timeline: false,
            feed: Vec::new(),
            ring: 0,
            ev_sel: None,
            ev_error: None,
            epoch: String::new(),
            home: true,
            home_view: home::Home::default(),
            knowledge: false,
            kn: None,
            kn_error: None,
            kn_sel: None,
            list: Vec::new(),
            ev_loaded: false,
            kn_detail: None,
            kn_detail_stale: false,
        }
    }

    #[cfg(test)]
    pub fn apply(&mut self, fetched: std::result::Result<Snapshot, String>) {
        self.receive(fetched.map(|snap| {
            let mode = match snap.schema_version {
                v if v > crate::wire::SNAPSHOT_VERSION => model::HubMode::Unsupported(v),
                crate::wire::SNAPSHOT_VERSION => model::HubMode::V2,
                _ => model::HubMode::Neutral,
            };
            (mode, snap)
        }));
    }

    /* an error keeps the last frame */
    pub fn receive(&mut self, got: std::result::Result<(model::HubMode, Snapshot), String>) {
        match got {
            Ok((mode, frame)) => {
                /* a newer hub: one notice, nothing from the last frame */
                if matches!(mode, model::HubMode::Unsupported(_)) {
                    self.snap = None;
                    self.list.clear();
                    self.home_view.clear();
                    self.groups.clear();
                    self.reading = None;
                    self.preview = false;
                    self.error = Some("unsupported hub".into());
                    return;
                }
                self.snaps += 1;
                self.mark_restart(&frame);
                let lit = self.snaps > 1 && (self.home || self.on_jobs()) && self.reading.is_none();
                self.groups = model::chains(&frame);
                self.home_view.update(&frame, &self.groups, lit);
                jobs::sort_groups(&mut self.groups, &frame, &self.home_view);
                if self.reading.as_ref().is_some_and(|p| !p.exists(&frame)) {
                    self.reading = None;
                    self.scroll = 0;
                    self.changed = Some(self.home_view.seconds);
                }
                if self.sel.as_ref().is_some_and(|id| frame.job(id).is_none()) {
                    self.sel = None;
                    if self.on_jobs() {
                        self.preview = false;
                    }
                }

                self.snap = Some(frame);
                self.refresh_list();
                self.error = None;
                self.last_ok = Some(self.home_view.seconds);
            }
            Err(error) => {
                self.error = Some(hub_trouble(&error).map(str::to_owned).unwrap_or(error))
            }
        }
    }

    /* another hub_epoch means the hub restarted and its ring started over: what is held went
    with the old one, and so does a selection on it */
    fn mark_restart(&mut self, snap: &Snapshot) {
        if snap.hub_epoch.is_empty() {
            return;
        }
        let before = std::mem::replace(&mut self.epoch, snap.hub_epoch.clone());
        if !before.is_empty() && before != snap.hub_epoch {
            self.ring += 1;
            self.feed.clear();
            self.ev_loaded = false;
            self.ev_sel = None;
        }
    }

    /* a successful read replaces what is held with the hub's ring, deletions included */
    pub fn take_events(&mut self, got: std::result::Result<Vec<model::Event>, String>) {
        let list = match got {
            Ok(list) => list,
            Err(error) => {
                self.ev_error = Some(error);
                return;
            }
        };
        self.ev_loaded = true;
        self.ev_error = None;
        self.feed = list
            .into_iter()
            .filter(|e| e.kind != "chat_turn_delta")
            .map(|e| feed::Held(self.ring, Box::new(e)))
            .collect();
        feed::trim(&mut self.feed, feed::KEEP);
        if self.events {
            self.refresh_list();
        }
    }
    /* a page answers only while the screen is open */
    pub fn take_knowledge(&mut self, got: std::result::Result<knowledge::Page, String>) {
        if !self.knowledge {
            return;
        }
        let mut page = match got {
            Ok(page) => page,
            Err(error) => {
                self.kn_error = Some(error);
                return;
            }
        };

        page.items
            .sort_by_key(|n| std::cmp::Reverse(n.left(page.captured_at)));
        self.kn = Some(page);
        self.kn_error = None;
        self.refresh_list();
    }
    /* a 404 after leaving the page must not close another reading view */
    pub fn take_knowledge_detail(
        &mut self,
        id: &str,
        got: std::result::Result<Option<knowledge::Detail>, String>,
    ) {
        if !self.knowledge || self.kn_sel.as_deref() != Some(id) {
            return;
        }
        match got {
            Ok(Some(detail)) => {
                self.kn_detail = Some(detail);
                self.kn_detail_stale = false;
            }
            Ok(None) => {
                self.kn_detail = None;
                self.preview = false;
                self.kn_detail_stale = false;
                if self.reading.take().is_some() {
                    self.changed = Some(self.home_view.seconds);
                    self.scroll = 0;
                }
            }
            Err(_) => self.kn_detail_stale = true,
        }
    }

    fn on_jobs(&self) -> bool {
        !self.home && !self.events && !self.knowledge && !self.asks
    }

    fn view_key(&self) -> (bool, bool, bool, bool, bool, bool) {
        (
            self.home,
            self.events,
            self.asks,
            self.knowledge,
            self.timeline,
            self.reading.is_some(),
        )
    }

    pub fn key(&mut self, code: KeyCode) -> Act {
        let before = self.view_key();
        let act = if self.reading.is_some() {
            self.read_key(code)
        } else if self.home {
            self.home_key(code)
        } else if !self.on_jobs() {
            self.list_key(code)
        } else {
            self.jobs_key(code)
        };
        if before != self.view_key() {
            for item in &mut self.home_view.items {
                item.flash = None;
            }
            self.changed = Some(self.home_view.seconds);
            if act != Act::Timeline {
                self.preview = false;
            }
            self.home_view.opened = false;
            self.refresh_list();
            for i in &mut self.list {
                i.flash = None;
            }
        }
        act
    }

    fn open_tab(&mut self, act: Act) {
        let again = self.reading.is_none()
            && match act {
                Act::Jobs => self.on_jobs(),
                Act::Events => self.events,
                Act::Knowledge => self.knowledge,
                Act::Asks => self.asks,
                _ => false,
            };
        let id = self
            .reading
            .take()
            .or_else(|| self.home.then(|| self.home_view.pick().cloned()).flatten());
        if self.events && act == Act::Asks {
            let pos = self.list_pos();
            self.ask_sel = self
                .snap
                .as_ref()
                .and_then(|s| feed::opens(feed::items(&self.feed).iter().rev().nth(pos)?, s))
                .map(|a| a.correlation_id.clone());
        }
        if act == Act::Events && !self.events {
            self.ev_sel = None
        }
        self.go_home();
        if again {
            return;
        }
        self.home = false;
        self.events = act == Act::Events;
        self.knowledge = act == Act::Knowledge;
        self.asks = act == Act::Asks;
        match (act, id) {
            (Act::Jobs, Some(Pick::Job(id))) => self.sel = Some(id),
            (Act::Asks, Some(Pick::Ask(id))) => self.ask_sel = Some(id),
            _ => (),
        }
    }

    fn go_home(&mut self) {
        self.home = true;
        self.asks = false;
        self.events = false;
        self.knowledge = false;
        self.scroll = 0;
    }

    #[cfg(test)]
    fn screen(&mut self, cols: usize, rows: usize) -> Vec<Line<'static>> {
        match self.render(cols, rows) {
            Screen::Home(canvas, footer) => {
                let mut lines = canvas.lines();
                lines[rows - 1] = footer;
                lines
            }
            Screen::Lines(lines) => lines,
        }
    }
    fn render(&mut self, cols: usize, rows: usize) -> Screen {
        self.moving_now = false;
        if cols < 30 || rows < 8 {
            return Screen::Lines(vec![Line::raw(layout::fit("pane too small", cols))]);
        }
        /* a notice's two seconds start with the first frame that has room for it: a terminal that
        is stuck or too small does not use them up */
        if let Some((shown, _)) = &mut self.copied {
            shown.get_or_insert(self.home_view.seconds);
        }
        let mut lines = if self.reading.is_some() {
            self.read_screen(cols, rows)
        } else if self.home {
            return Screen::Home(self.home_screen(cols, rows), self.footer(cols));
        } else if self.on_jobs() {
            self.jobs_screen(cols, rows)
        } else {
            self.list_screen(cols, rows)
        };
        lines.resize(rows, Line::default());
        if self.reading.is_none() {
            lines[rows - 1] = self.footer(cols);
        }
        Screen::Lines(lines)
    }

    fn wanted(&self) -> Want {
        let detail = if let Some(id) = &self.reading {
            id.detail()
        } else {
            match (
                self.home,
                self.home_view.open_pick(),
                self.events,
                self.asks,
            ) {
                (true, Some(Pick::Ask(cid)), ..) => Some(format!("ask={cid}")),
                (true, Some(Pick::Job(id)), ..) => Some(format!("detail={id}")),
                (true, ..) | (false, _, true, _) => None,
                (false, _, false, true) => self.ask_sel.as_ref().map(|cid| format!("ask={cid}")),
                (false, _, false, false) => self.sel.as_ref().map(|id| format!("detail={id}")),
            }
        };
        Want {
            detail: detail.filter(|_| !self.knowledge),
            events: self.events,
            knowledge: self.knowledge,
            kdetail: match self.knowledge {
                true => self.kn_sel.clone(),
                false => None,
            },
        }
    }

    fn fresh(&self) -> bool {
        self.last_ok
            .is_some_and(|t| self.home_view.seconds - t <= 2.)
    }

    fn delay(&self) -> u64 {
        if self.moving_now && self.moving() && self.opts.color && self.home_view.rgb {
            66
        } else {
            125
        }
    }

    /* Crossterm can deliver the OSC prefix as Alt-] or as two separate keys.
    Esc still acts immediately when it arrives on its own. */
    fn background_key(
        &mut self,
        reply: &mut Background,
        key: event::KeyEvent,
        colors: &HashMap<String, Color>,
    ) -> bool {
        use Background::*;
        if matches!(reply, Terminator) {
            *reply = Done;
            return key.code == KeyCode::Char('\\');
        }
        if matches!(reply, Done) {
            return false;
        }
        if key.code == KeyCode::Char(']')
            && (matches!(reply, Escape) || key.modifiers.contains(KeyModifiers::ALT))
        {
            *reply = Reply(String::new());
            return true;
        }
        let Reply(text) = reply else {
            *reply = if key.code == KeyCode::Esc {
                Escape
            } else {
                Waiting
            };
            return false;
        };
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('\\'))
            || (key.code == KeyCode::Char('g') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            if let Some(rgb) = text.strip_prefix("11;rgb:") {
                let values: Vec<_> = rgb
                    .split('/')
                    .map(|part| {
                        if matches!(part.len(), 2 | 4)
                            && part.bytes().all(|b| b.is_ascii_hexdigit())
                        {
                            u8::from_str_radix(&part[..2], 16).ok()
                        } else {
                            None
                        }
                    })
                    .collect();
                if let [Some(r), Some(g), Some(b)] = values[..] {
                    self.home_view.back = Color::Rgb(r, g, b);
                    self.opts.theme = Theme::base([r, g, b]).with(colors.clone());
                    *reply = if key.code == KeyCode::Esc {
                        Terminator
                    } else {
                        Done
                    };
                    return true;
                }
            }
            *reply = Waiting;
            return true;
        }
        if let KeyCode::Char(ch) = key.code {
            if text.len() < 32
                && ch.is_ascii()
                && (text.len() >= 3 || b"11;"[text.len()] == ch as u8)
            {
                text.push(ch);
                return true;
            }
        }
        *reply = Waiting;
        false
    }

    fn moving(&self) -> bool {
        self.opts.anim && self.fresh() && self.error.is_none()
    }

    /* whole seconds rounded up, so a snapshot past the fresh two seconds reads at least 3s */
    fn age(&self) -> String {
        self.last_ok.map_or("--".to_string(), |t| {
            format!("{}s", (self.home_view.seconds - t).ceil() as u64)
        })
    }

    /* the hub did not answer: say so, and how old the snapshot on screen is */
    fn stale(&self, error: &str) -> String {
        if self.snap.is_none() {
            return format!("! {error}");
        }
        format!("! {error} · showing the snapshot from {} ago", self.age())
    }
}
fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    let (w, h) = (area.width as usize, area.height as usize);
    match app.render(w, h) {
        Screen::Home(canvas, footer) => canvas.paint(frame, &footer),
        Screen::Lines(lines) => frame.render_widget(Paragraph::new(lines), area),
    }
    app.strike(frame);
}

fn send_clipboard(command: &str, tmux: bool, out: &mut impl std::io::Write) -> std::io::Result<()> {
    if command.chars().any(char::is_control) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "command contains control characters",
        ));
    }
    let osc = format!("\x1b]52;c;{}\x07", crate::wire::base64(command.as_bytes()));
    let sequence = if tmux {
        format!("{osc}\x1bPtmux;\x1b{osc}\x1b\\")
    } else {
        osc
    };
    out.write_all(sequence.as_bytes())?;
    out.flush()
}

fn ascii(ch: char) -> char {
    match ch {
        '─' => '-',
        '╸' | '╺' | '━' => '=',
        '╌' => '~',
        '│' | '┃' | '┇' | '╏' => '|',
        '┣' | '┗' | '┏' | '┳' | '┰' | '┸' | '┻' | '╋' | '┛' | '┓' | '┫' => {
            '+'
        }
        '┌' | '┐' | '└' | '┘' | '┬' | '┴' | '┼' | '├' | '┤' => '+',
        '●' => '*',
        '↓' => 'v',
        '×' => 'x',
        '○' => 'o',
        '–' => '-',
        '·' => '|',
        '…' => '~',
        '↑' => '^',
        '→' | '▸' | '▶' => '>',
        '✓' => '+',
        '•' => '.',
        other => other,
    }
}

fn parse(args: &[String]) -> Result<Opts> {
    let mut opts = Opts {
        circle: None,
        ascii: false,
        color: std::env::var_os("NO_COLOR").is_none(),
        anim: true,
        theme: Theme::default(),
    };
    let mut all = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--circle" => opts.circle = Some(it.next().ok_or("--circle needs a name")?.clone()),
            "--all" => all = true,
            "--ascii" => opts.ascii = true,
            "--no-color" => opts.color = false,
            "--no-anim" => opts.anim = false,
            other => return Err(format!("unknown tui option {other}").into()),
        }
    }
    if opts.circle.is_none() && !all {
        opts.circle = Some(crate::cli::project_circle(&std::env::current_dir()?)?);
    }
    Ok(opts)
}

/* what the fetch thread reads besides the snapshot: the full text the reading view wants, and the
events while their screen is up */
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Want {
    pub detail: Option<String>,
    pub events: bool,
    pub knowledge: bool,
    pub kdetail: Option<String>,
}

/* what the fetch thread sends: a snapshot, or the events read after it */
enum Got {
    Snap(Box<std::result::Result<(model::HubMode, Snapshot), String>>),
    Events(std::result::Result<Vec<model::Event>, String>),
    Knowledge(Box<std::result::Result<knowledge::Page, String>>),
    KnowledgeDetail {
        id: String,
        got: Box<std::result::Result<Option<knowledge::Detail>, String>>,
    },
}

/* Read the full ring so deletion and an empty ring reach the view. */
fn read_events(circle: Option<&str>) -> std::result::Result<Vec<model::Event>, String> {
    let mut query: Vec<String> = Vec::new();
    if let Some(c) = circle {
        query.push(format!("circle={c}"));
    }
    let path = match query.is_empty() {
        true => "/events".to_string(),
        false => format!("/events?{}", query.join("&")),
    };
    crate::cli::request("GET", &path, None)
        .map_err(|e| e.to_string())
        .and_then(decode_events)
}

fn decode_events(v: serde_json::Value) -> std::result::Result<Vec<model::Event>, String> {
    let serde_json::Value::Array(rows) = v else {
        return Err("expected an array of events".into());
    };
    Ok(rows
        .into_iter()
        .filter_map(|row| serde_json::from_value(row).ok())
        .collect())
}

/* the terminal's reads: one page of the circle's rows, and the selected row's record */
fn read_knowledge(circle: Option<&str>) -> std::result::Result<knowledge::Page, String> {
    let path = match circle {
        Some(circle) => format!("/knowledge?circle={circle}"),
        None => "/knowledge".to_string(),
    };
    crate::cli::request("GET", &path, None)
        .map_err(|error| error.to_string())
        .and_then(|value| serde_json::from_value(value).map_err(|error| error.to_string()))
}

fn read_knowledge_detail(
    circle: Option<&str>,
    id: &str,
) -> std::result::Result<Option<knowledge::Detail>, String> {
    let mut path = format!("/knowledge?id={id}");
    if let Some(circle) = circle {
        path.push_str(&format!("&circle={circle}"));
    }
    match crate::cli::request("GET", &path, None) {
        Ok(value) => serde_json::from_value(value)
            .map(Some)
            .map_err(|error| error.to_string()),
        Err(error)
            if matches!(
                error.downcast_ref::<HubError>(),
                Some(HubError::Status { code: 404, .. })
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.to_string()),
    }
}

fn decoded(value: serde_json::Value) -> std::result::Result<(model::HubMode, Snapshot), String> {
    match crate::wire::decode_snapshot(value)? {
        crate::wire::Decoded::V2(snap) => Ok((model::HubMode::V2, snap)),
        crate::wire::Decoded::V1Neutral(snap) => Ok((model::HubMode::Neutral, snap)),
        crate::wire::Decoded::Unsupported(version) => {
            Ok((model::HubMode::Unsupported(version), Snapshot::default()))
        }
    }
}

/* a request a second on a background thread, so the screen never waits for the network;
a poke (r, or a new selection) asks sooner, at most five times a second. While the events
screen is up, the full event ring follows each snapshot */
fn fetch(
    circle: Option<String>,
    want: Arc<Mutex<Want>>,
    tx: mpsc::Sender<Got>,
    poke: mpsc::Receiver<()>,
) {
    std::thread::spawn(move || {
        loop {
            let started = Instant::now();
            let wanted = want.lock().map(|w| w.clone()).unwrap_or_default();
            let mut query: Vec<String> = Vec::new();
            if let Some(c) = &circle {
                query.push(format!("circle={c}"));
            }
            if let Some(d) = &wanted.detail {
                query.push(d.clone());
            }
            let path = if query.is_empty() {
                "/snapshot".to_string()
            } else {
                format!("/snapshot?{}", query.join("&"))
            };
            let got = crate::cli::request("GET", &path, None)
                .map_err(snapshot_error)
                .and_then(decoded);
            if tx.send(Got::Snap(Box::new(got))).is_err() {
                return;
            }
            if wanted.events {
                let events = read_events(circle.as_deref());
                if tx.send(Got::Events(events)).is_err() {
                    return;
                }
            }
            if wanted.knowledge {
                let page = read_knowledge(circle.as_deref());
                if tx.send(Got::Knowledge(Box::new(page))).is_err() {
                    return;
                }
                if let Some(id) = wanted.kdetail.as_deref() {
                    let got = read_knowledge_detail(circle.as_deref(), id);
                    if tx
                        .send(Got::KnowledgeDetail {
                            id: id.to_string(),
                            got: Box::new(got),
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            }
            let _ = poke.recv_timeout(Duration::from_secs(1));
            /* a held key pokes on every step; five fetches a second follow it well enough */
            std::thread::sleep(Duration::from_millis(200).saturating_sub(started.elapsed()));
            while poke.try_recv().is_ok() {}
        }
    });
}

pub(crate) fn run(args: &[String]) -> Result<()> {
    let opts = parse(args)?;
    let saved = crate::cli::state_file().with_file_name("tui-theme.json");
    let overrides = if saved.exists() {
        Theme::load(&saved)?
    } else {
        HashMap::new()
    };
    let want = Arc::new(Mutex::new(Want::default()));
    let (tx, rx) = mpsc::channel();
    let (poke_tx, poke_rx) = mpsc::channel();
    fetch(opts.circle.clone(), want.clone(), tx, poke_rx);
    let stop = Arc::new(AtomicBool::new(false));
    stop_on_signals(&stop);
    exit_on_hangup();
    let mut app = App::new(opts);
    let mut terminal = ratatui::try_init().inspect_err(|_| restore_terminal())?;
    let mut asked = Want::default();
    let result = (|| -> Result<()> {
        let rgb = std::env::var("COLORTERM").is_ok_and(|v| v == "truecolor" || v == "24bit");
        let query = crate::sys::ASKS_BACKGROUND && rgb && app.opts.color && !app.opts.ascii;
        if query {
            use std::io::Write;
            std::io::stdout().write_all(b"\x1b]11;?\x07")?;
            std::io::stdout().flush()?;
        }
        let mut reply = Background::default();
        app.home_view.back = Color::Rgb(0, 0, 0);
        app.home_view.rgb = rgb;
        let theme = Theme::default().with(overrides.clone());
        app.opts.theme = if rgb { theme } else { theme.indexed() };
        let start = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            app.home_view.seconds = start.elapsed().as_secs_f64();
            while let Ok(got) = rx.try_recv() {
                match got {
                    Got::Snap(snap) => app.receive(*snap),
                    Got::Events(events) => app.take_events(events),
                    Got::Knowledge(page) => app.take_knowledge(*page),
                    Got::KnowledgeDetail { id, got } => app.take_knowledge_detail(&id, *got),
                }
            }
            /* a new selection fetches its full text now instead of on the next second */
            let wanted = app.wanted();
            if wanted != asked {
                asked = wanted;
                if let Ok(mut w) = want.lock() {
                    *w = asked.clone();
                }
                let _ = poke_tx.send(());
            }
            std::io::stdout()
                .sync_update(|_| terminal.draw(|frame| draw(frame, &mut app)).map(|_| ()))??;
            let delay = app.delay();
            if !event::poll(Duration::from_millis(delay))? {
                continue;
            }
            let key = match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => key,
                _ => continue,
            };
            if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                return Ok(());
            }
            if query && app.background_key(&mut reply, key, &overrides) {
                continue;
            }
            match app.key(key.code) {
                Act::Quit => return Ok(()),
                Act::Copy(index) => app.copy_command(
                    index,
                    std::env::var_os("TMUX").is_some(),
                    &mut std::io::stdout(),
                ),
                Act::Refresh => {
                    let _ = poke_tx.send(());
                }
                _ => {}
            }
        }
        Ok(())
    })();
    restore_terminal();
    result
}

/* Stdin can be a closed pipe with a live terminal. If restore fails,
exit before Terminal::drop tries to print to a dead one. */
fn restore_terminal() {
    if ratatui::try_restore().is_err() {
        std::process::exit(0);
    }
}

/* Crossterm can stay inside event::poll forever on EOF. */
fn exit_on_hangup() {
    std::thread::spawn(|| loop {
        std::thread::sleep(Duration::from_millis(250));
        if crate::sys::stdin_hung_up() {
            let _ = ratatui::try_restore();
            std::process::exit(0);
        }
    });
}

fn stop_on_signals(stop: &Arc<AtomicBool>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let _context = runtime.enter();
    for asked in crate::sys::stop_requests() {
        let stop = stop.clone();
        runtime.spawn(async move {
            asked.await;
            stop.store(true, Ordering::Relaxed);
        });
    }
}
