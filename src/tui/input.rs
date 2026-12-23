use ratatui::crossterm::event::KeyCode;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Normal,
    Search(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Act {
    None,
    Move(i32),
    /* a page, or to the first or last line, of the reading view */
    Page(i32),
    Edge(i32),
    Chain(i32),
    Open(bool),
    Find(i32),
    /* the jobs screen, or HOME from it */
    Jobs,
    /* the asks screen and back */
    Asks,
    /* the events screen and back */
    Events,
    /* the knowledge screen and back */
    Knowledge,
    /* the jobs-screen body: list or time view */
    Timeline,
    Copy(usize),
    Refresh,
    Quit,
}

pub(crate) struct Input {
    pub mode: Mode,
    pub query: String,
}

impl Input {
    pub fn new() -> Self {
        Self {
            mode: Mode::Normal,
            query: String::new(),
        }
    }

    pub fn key(&mut self, code: KeyCode) -> Act {
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Search(mut query) => match code {
                KeyCode::Char(c) => {
                    query.push(c);
                    self.mode = Mode::Search(query);
                    Act::None
                }
                KeyCode::Backspace => {
                    query.pop();
                    self.mode = Mode::Search(query);
                    Act::None
                }
                KeyCode::Enter => {
                    self.query = query;
                    Act::Find(0)
                }
                _ => Act::None,
            },
            Mode::Normal => match code {
                KeyCode::Char('j') | KeyCode::Down | KeyCode::Right => Act::Move(1),
                KeyCode::Char('k') | KeyCode::Up | KeyCode::Left => Act::Move(-1),
                KeyCode::Tab => Act::Chain(1),
                KeyCode::BackTab => Act::Chain(-1),
                KeyCode::Enter => Act::Open(true),
                KeyCode::Esc => Act::Open(false),
                KeyCode::Char('/') => {
                    self.mode = Mode::Search(String::new());
                    Act::None
                }
                KeyCode::Char(' ') | KeyCode::PageDown => Act::Page(1),
                KeyCode::Char('b') | KeyCode::PageUp => Act::Page(-1),
                KeyCode::Char('g') | KeyCode::Home => Act::Edge(-1),
                KeyCode::Char('G') | KeyCode::End => Act::Edge(1),
                KeyCode::Char('n') => Act::Find(1),
                KeyCode::Char('N') => Act::Find(-1),
                KeyCode::Char('c') => Act::Jobs,
                KeyCode::Char('a') => Act::Asks,
                KeyCode::Char('e') => Act::Events,
                KeyCode::Char('i') => Act::Knowledge,
                KeyCode::Char('t') => Act::Timeline,
                KeyCode::Char('y') => Act::Copy(0),
                KeyCode::Char('Y') => Act::Copy(1),
                KeyCode::Char('r') => Act::Refresh,
                KeyCode::Char('q') => Act::Quit,
                _ => Act::None,
            },
        }
    }
}
