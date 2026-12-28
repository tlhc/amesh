/* How an amesh hook looks in a host's hooks file: written, recognised, and moved to another
amesh. A hook is the amesh program and the words after it. Claude Code takes the two apart
where crate::sys::CLAUDE_HOOK_USES_ARGS says so; every other hook is one line for the
platform's shell, with the program and the peer id quoted for that shell. No other file
knows this */
use super::*;

/* the words after the program in amesh's hook for one event and host */
fn amesh_words(subcommand: &str, backend: Backend, peer_id: Option<&str>) -> Vec<String> {
    let mut words = vec![
        "hook".to_owned(),
        subcommand.to_owned(),
        format!("--backend={backend}"),
    ];
    words.extend(
        peer_id
            .filter(|id| !id.is_empty())
            .map(|id| format!("--peer-id={id}")),
    );
    words
}

/* the executable word of a hook line */
fn program_word(text: &str) -> Result<String> {
    crate::sys::shell_word(text).ok_or_else(|| {
        format!("{text}: the shell that runs hook lines here would read part of this as something else; install amesh at a path without it").into()
    })
}

/* the program and its words as one line for the platform's shell */
pub(super) fn line(program: &str, words: &[String]) -> Result<String> {
    let mut line = program_word(program)?;
    for word in words {
        line.push(' ');
        match word.strip_prefix("--peer-id=") {
            Some(id) => {
                line.push_str("--peer-id=");
                if !crate::hub::valid_peer_id(id) {
                    return Err("invalid hook peer id".into());
                }
                line.push_str(&crate::sys::shell_arg_word(id).ok_or("invalid hook peer id")?);
            }
            None => line.push_str(word),
        }
    }
    Ok(line)
}

/* the handler that runs amesh's hook for one event */
pub(super) fn handler(
    executable: &str,
    subcommand: &str,
    backend: Backend,
    peer_id: Option<&str>,
) -> Result<Value> {
    let words = amesh_words(subcommand, backend, peer_id);
    Ok(
        if crate::sys::CLAUDE_HOOK_USES_ARGS && backend == Backend::ClaudeCode {
            json!({"type": "command", "command": executable, "args": words})
        } else {
            json!({"type": "command", "command": line(executable, &words)?})
        },
    )
}

/* an error, before setup writes anything, when a hook line could not name this program */
pub(super) fn line_names(executable: &str) -> Result<()> {
    let word = program_word(executable)?;
    if word.starts_with("& ") {
        eprintln!("amesh: Codex hooks for this path require PowerShell; they will not run with cmd.exe as Codex's shell");
    }
    Ok(())
}

/* The word at the start of a line, bare or quoted as amesh quotes one for a POSIX shell, a
quote inside written '"'"', or for cmd.exe; and the rest of the line */
fn first_word(line: &str) -> Option<(String, &str)> {
    if let Some(rest) = line.strip_prefix('"') {
        let (word, rest) = rest.split_once('"')?;
        return Some((word.to_owned(), rest));
    }
    let Some(mut rest) = line.strip_prefix('\'') else {
        let (word, rest) = line.split_at(line.find(' ').unwrap_or(line.len()));
        return Some((word.to_owned(), rest));
    };
    let mut word = String::new();
    loop {
        let (part, after) = rest.split_once('\'')?;
        word.push_str(part);
        match after.strip_prefix("\"'\"'") {
            Some(next) => {
                word.push('\'');
                rest = next;
            }
            None => return Some((word, after)),
        }
    }
}

/* A handler's program and the words after it, in a form amesh writes for this host: Claude
Code's program and words apart, or one line whose program and peer id are bare or quoted. A
handler that also names a command for Windows alone runs something else there, and Codex
takes no words apart, so neither reads as a program and words */
fn parts(handler: &Value, backend: Backend) -> Option<(String, Vec<String>)> {
    if handler["type"] != "command"
        || handler.get("commandWindows").is_some()
        || handler.get("command_windows").is_some()
    {
        return None;
    }
    let command = handler["command"].as_str()?;
    if let Some(args) = handler.get("args") {
        if backend != Backend::ClaudeCode {
            return None;
        }
        let words = args
            .as_array()?
            .iter()
            .map(|word| word.as_str().map(str::to_owned))
            .collect::<Option<_>>()?;
        return Some((command.to_owned(), words));
    }
    let (program, rest) = if backend == Backend::Codex {
        crate::sys::codex_program(command).or_else(|| first_word(command))?
    } else {
        first_word(command)?
    };
    let words = rest
        .strip_prefix(' ')?
        .split(' ')
        .map(|word| match word.strip_prefix("--peer-id=") {
            Some(id) => first_word(id)
                .filter(|(_, rest)| rest.is_empty())
                .map(|(id, _)| format!("--peer-id={id}")),
            None => Some(word.to_owned()),
        })
        .collect::<Option<_>>()?;
    Some((program, words))
}

/* whether the words are the ones amesh writes for this event and host, peer id or none */
fn fits(words: &[String], subcommand: &str, backend: Backend) -> bool {
    let peer_id = words
        .get(3)
        .and_then(|word| word.strip_prefix("--peer-id="));
    peer_id.is_none_or(crate::hub::valid_peer_id)
        && words == amesh_words(subcommand, backend, peer_id).as_slice()
}

/* the program an amesh handler for this event and host runs, as some amesh wrote it */
pub(super) fn amesh_program(handler: &Value, subcommand: &str, backend: Backend) -> Option<String> {
    parts(handler, backend).and_then(|(program, words)| {
        (is_amesh_program(&program) && fits(&words, subcommand, backend)).then_some(program)
    })
}

/* whether a handler is amesh's hook for this event and host, as some amesh wrote it */
pub(super) fn is_amesh(handler: &Value, subcommand: &str, backend: Backend) -> bool {
    amesh_program(handler, subcommand, backend).is_some()
}

/* The handler an owned hook becomes when it moves to this executable, and to another event when
`to` is not its own subcommand, its other fields kept: a shell line stays a shell line, and the
program-and-words form stays where Claude Code takes it (crate::sys::CLAUDE_HOOK_USES_ARGS) and
becomes the shell line elsewhere. None when it is not amesh's hook for this event as `owned`
names it, or is that handler already */
pub(super) fn moved(
    handler: &Value,
    subcommand: &str,
    to: &str,
    backend: Backend,
    owned: impl Fn(&str) -> bool,
    executable: &str,
) -> Result<Option<Value>> {
    let Some((program, mut words)) = parts(handler, backend) else {
        return Ok(None);
    };
    if !owned(&program) || !fits(&words, subcommand, backend) {
        return Ok(None);
    }
    words[1] = to.to_owned();
    let mut next = handler.clone();
    if handler.get("args").is_some() && crate::sys::CLAUDE_HOOK_USES_ARGS {
        next["command"] = json!(executable);
        next["args"] = json!(words);
    } else {
        next["command"] = json!(line(executable, &words)?);
        if let Some(fields) = next.as_object_mut() {
            fields.remove("args");
        }
    }
    Ok((next != *handler).then_some(next))
}
