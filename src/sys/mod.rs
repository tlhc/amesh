/* Everything that names the operating system lives below this module. Each platform file
offers the same functions, and the rest of the program calls them without knowing which
one it got. What is the same on every platform so far stays in this file until a platform
needs its own. */
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) fn path_env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn path_text<'a>(path: &'a Path, name: &str) -> Result<&'a str, String> {
    path.to_str()
        .ok_or_else(|| format!("{name} is not valid UTF-8"))
}

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::*;

#[cfg(test)]
mod tests;

/* a program found by its name on PATH, ready for its arguments */
pub(crate) fn program(name: &str) -> Command {
    Command::new(name)
}

/* the path with every link and relative step resolved: the form paths are compared in */
pub(crate) fn canonical(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    fs::canonicalize(path)
}

/* puts a file in another's place in one step */
pub(crate) fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

/* PowerShell's CharTraits.cs IsSingleQuote treats all five as single quote delimiters. */
#[cfg(any(windows, test))]
fn powershell_quote(c: char) -> bool {
    matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}')
}

#[cfg(any(windows, test))]
fn windows_bare_word(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with('~')
        && text
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '\\' | '/' | ':' | '.' | '_' | '-' | '~'))
}

/* Codex uses the session's shell on Windows, usually PowerShell. A bare path works in
both it and cmd.exe; a literal PowerShell invocation is needed only when there is no
safe bare spelling of the same program. */
#[cfg(any(windows, test))]
pub(crate) fn windows_program_word(
    text: &str,
    short_path: impl FnOnce(&str) -> Option<String>,
) -> Option<String> {
    if text.is_empty() || text.starts_with('~') || text.chars().any(|c| c == '"' || c.is_control())
    {
        return None;
    }
    if windows_bare_word(text) {
        return Some(text.into());
    }
    if let Some(short) = short_path(text).filter(|short| windows_bare_word(short)) {
        return Some(short);
    }
    let mut quoted = String::from("& '");
    for c in text.chars() {
        if powershell_quote(c) {
            quoted.push(c);
        }
        quoted.push(c);
    }
    quoted.push('\'');
    Some(quoted)
}

/* the single-quoted literal after PowerShell's call operator, with doubled quote
characters read back as one */
#[cfg(any(windows, test))]
pub(crate) fn powershell_program(line: &str) -> Option<(String, &str)> {
    let mut rest = line.strip_prefix("& '")?;
    let mut program = String::new();
    loop {
        let split = rest.find(powershell_quote)?;
        program.push_str(&rest[..split]);
        let quote = rest[split..].chars().next()?;
        let after = &rest[split + quote.len_utf8()..];
        if let Some(next) = after.strip_prefix(quote) {
            program.push(quote);
            rest = next;
        } else if quote == '\'' {
            return Some((program, after));
        } else {
            return None;
        }
    }
}
