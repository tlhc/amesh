/* How an amesh hook looks in a host's hooks file: written, recognised, and moved to another
amesh. Every host runs a handler's command through a POSIX shell today, so the line is the
program quoted for that shell, " hook ", and the words for amesh. No other file knows this */
use super::*;

/* one word of a command line, for the shell that runs the hook */
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

/* the handler that runs amesh's hook for one event */
pub(super) fn handler(
    executable: &str,
    subcommand: &str,
    backend: Backend,
    peer_id: Option<&str>,
) -> Value {
    let mut command = format!(
        "{} hook {subcommand} --backend={backend}",
        shell_quote(executable)
    );
    if let Some(id) = peer_id.filter(|id| !id.is_empty()) {
        command.push_str(&format!(" --peer-id={}", shell_quote(id)));
    }
    json!({"type": "command", "command": command})
}

/* the command a handler runs from now on, when it is amesh's hook for this event as the
amesh at `from` wrote it, and `executable` is another program */
pub(super) fn moved(
    handler: &Value,
    subcommand: &str,
    backend: Backend,
    from: &str,
    owned: impl Fn(&str) -> bool,
    executable: &str,
) -> Option<String> {
    let command = handler["command"].as_str()?;
    let (binary, tail) = command.split_once(" hook ")?;
    let matches_binary =
        binary == shell_quote(from) || owned(binary.trim_matches(|c| c == '\'' || c == '"'));
    let prefix = format!("{subcommand} --backend={backend}");
    if handler["type"] != "command"
        || !matches_binary
        || !(tail == prefix
            || tail
                .strip_prefix(&prefix)
                .is_some_and(|rest| rest.starts_with(" --peer-id=")))
    {
        return None;
    }
    let replacement = format!("{} hook {tail}", shell_quote(executable));
    (replacement != command).then_some(replacement)
}

/* whether a handler runs a program named amesh, quoted or bare, with " hook " after it */
pub(super) fn is_amesh(handler: &Value) -> bool {
    let command = handler["command"].as_str().unwrap_or("");
    let Some((binary, _)) = command.rsplit_once(" hook ") else {
        return false;
    };
    let path = if let Some(quoted) = binary
        .strip_prefix('\'')
        .and_then(|text| text.strip_suffix('\''))
    {
        quoted
    } else if let Some(quoted) = binary
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
    {
        quoted
    } else if !binary.chars().any(char::is_whitespace) {
        binary
    } else {
        return false;
    };
    Path::new(path)
        .file_name()
        .is_some_and(|name| name == "amesh")
}
