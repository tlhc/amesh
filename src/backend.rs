use std::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Backend {
    Pi,
    ClaudeCode,
    Codex,
    OpenCode,
}

impl Backend {
    pub(crate) const ALL: [Self; 4] = [Self::Pi, Self::ClaudeCode, Self::Codex, Self::OpenCode];

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pi" => Some(Self::Pi),
            "claude-code" | "claude" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            "opencode" => Some(Self::OpenCode),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
        }
    }
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
