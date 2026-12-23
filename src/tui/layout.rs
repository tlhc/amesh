use super::model::{Job, Peer, Snapshot};
use crate::wire::{DeliveryCondition, JobAction};

use unicode_width::UnicodeWidthChar;
pub(super) fn expand_tab(ch: char) -> char {
    if ch == '\t' {
        ' '
    } else {
        ch
    }
}
pub(crate) fn width(text: &str) -> usize {
    text.chars()
        .map(|ch| expand_tab(ch).width().unwrap_or(0))
        .sum()
}

/* cut to at most `max` columns, ending in … when anything was dropped */
pub(crate) fn fit(text: &str, max: usize) -> String {
    if width(text) <= max {
        return text.to_string();
    }
    ellipsis(text, max)
}

pub(super) fn shown(peer: &Peer) -> &str {
    if peer.name.is_empty() {
        &peer.peer_id
    } else {
        &peer.name
    }
}

/* the prefix every peer in the view shares up to a '-': the {folder}- of {folder}-{backend}
names, which tells nothing apart inside a circle */
pub(crate) fn prefix(snap: &Snapshot) -> &str {
    let mut names: Vec<&str> = snap
        .roster
        .iter()
        .map(shown)
        .filter(|name| !name.is_empty() && *name != "anonymous")
        .collect();
    names.sort_unstable();
    names.dedup();
    let [first, .., last] = names.as_slice() else {
        return "";
    };
    let same = first
        .char_indices()
        .zip(last.chars())
        .take_while(|((_, a), b)| a == b)
        .last()
        .map_or(0, |((at, ch), _)| at + ch.len_utf8());
    let prefix = first[..same].rfind('-').map_or("", |cut| &first[..=cut]);
    match names.iter().all(|name| name.len() > prefix.len()) {
        true => prefix,
        false => "",
    }
}

/* a name without the view's prefix; a peer that left or another circle's peer from the same
folder loses it too */
pub(crate) fn brief<'a>(name: &'a str, prefix: &str) -> &'a str {
    match name.strip_prefix(prefix) {
        Some(rest) if !rest.is_empty() => rest,
        _ => name,
    }
}
pub(crate) fn delivery(snap: &Snapshot, peer: &Peer) -> String {
    let Some(delivery) = peer.delivery.as_ref().filter(|d| d.condition.is_online()) else {
        return String::new();
    };
    let mut out = String::new();
    if delivery.condition == DeliveryCondition::NoPush {
        out.push_str("no push");
    } else if peer.delivery_issue == Some(crate::wire::DeliveryIssue::CodexThreadNotLoaded) {
        out.push_str("thread-not-loaded");
    }
    if let Some(stuck) = delivery.stuck.as_ref() {
        if !out.is_empty() {
            out.push_str(" · ");
        }
        let age = ago(snap.captured_at, Some(stuck.since));
        out.push_str(&format!("{} queued for {age}", stuck.count));
    }
    if delivery.awaiting_confirmation != 0 {
        if !out.is_empty() {
            out.push_str(" · ");
        }
        out.push_str(&format!(
            "{} awaiting confirmation",
            delivery.awaiting_confirmation
        ));
    }
    out
}
/* local wall-clock time; tests read UTC so their clocks do not depend on TZ */
pub(crate) fn clock(t: Option<u64>) -> String {
    let Some(t) = t else {
        return "--:--".into();
    };
    let local = t as i64 + utc_offset(t);
    format!(
        "{:02}:{:02}",
        local.rem_euclid(86_400) / 3600,
        local.rem_euclid(3600) / 60
    )
}
#[cfg(not(test))]
pub(crate) use crate::sys::utc_offset;

#[cfg(test)]
pub(crate) fn utc_offset(_: u64) -> i64 {
    0
}

/* the part of an ask id a person tells apart at a glance */
pub(crate) fn short(id: &str) -> &str {
    let id = id.strip_prefix("ask-").unwrap_or(id);
    id.char_indices().nth(4).map_or(id, |(at, _)| &id[..at])
}

pub(crate) fn ago(now: u64, then: Option<u64>) -> String {
    let Some(then) = then else {
        return "--".into();
    };
    let s = now.saturating_sub(then);
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        _ => format!("{}h", s / 3600),
    }
}

/* the pieces a line may break between: a run of narrow characters, or one wide character,
since CJK text breaks between any two characters; each says whether a space came first */
fn pieces(text: &str) -> Vec<(bool, String)> {
    let mut out = Vec::new();
    let (mut space, mut word) = (false, String::new());
    for ch in text.chars() {
        let wide = ch.width() == Some(2);
        if (ch.is_whitespace() || wide) && !word.is_empty() {
            out.push((space, std::mem::take(&mut word)));
            space = false;
        }
        if ch.is_whitespace() {
            space = true;
        } else if wide {
            out.push((space, ch.to_string()));
            space = false;
        } else {
            word.push(ch);
        }
    }
    if !word.is_empty() {
        out.push((space, word));
    }
    out
}

/* a long text, the width it was wrapped at, and its lines */
type Wrapped = (String, usize, Vec<String>);

thread_local! {
    /* the last long texts wrapped: a screen is drawn eight times a second, and wrapping a
    100 KB prompt each time costs a core. A text is matched whole, so a hit is always the
    same text */
    static WRAPPED: std::cell::RefCell<Vec<Wrapped>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub(crate) fn wrap(text: &str, max: usize) -> Vec<String> {
    if text.len() < 2048 {
        return wrap_now(text, max);
    }
    WRAPPED.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some((.., lines)) = cache.iter().find(|(t, m, _)| *m == max && t == text) {
            return lines.clone();
        }
        let lines = wrap_now(text, max);
        if cache.len() >= 4 {
            cache.remove(0);
        }
        cache.push((text.to_string(), max, lines.clone()));
        lines
    })
}

/* every character is kept when a line can hold the widest: a piece wider than the line is
split across lines, and a character wider than a whole line becomes … */
fn wrap_now(text: &str, max: usize) -> Vec<String> {
    let max = max.max(1);
    let mut lines = vec![String::new()];
    let mut used = 0;
    for (space, piece) in pieces(text) {
        let gap = usize::from(space && used > 0);
        if used > 0 && used + gap + width(&piece) > max {
            lines.push(String::new());
            used = 0;
        } else if gap == 1 {
            lines.last_mut().expect("starts with one line").push(' ');
            used += 1;
        }
        for ch in piece.chars() {
            let (ch, w) = match ch.width().unwrap_or(0) {
                w if w > max => ('…', 1),
                w => (ch, w),
            };
            if used > 0 && used + w > max {
                lines.push(String::new());
                used = 0;
            }
            lines.last_mut().expect("starts with one line").push(ch);
            used += w;
        }
    }
    lines
}

/* cut to `max` columns ending in …, which always shows */
pub(crate) fn ellipsis(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = expand_tab(ch).width().unwrap_or(0);
        if used + w + 1 > max {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

/* single quotes unless the word is plainly safe, so a pasted command never runs part of a
title as shell */
pub(crate) fn quote(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:@".contains(c))
    {
        return word.to_string();
    }
    format!("'{}'", word.replace('\'', r"'\''"))
}
pub(crate) fn job_commands(job: &Job) -> Vec<(&'static str, String)> {
    let mut commands = Vec::new();
    let id = &job.job_id;
    for action in job.actions.iter().flatten() {
        let peer = job.assigned_peer.as_deref().unwrap_or("PEER");
        let mut command = match action {
            JobAction::Retry {
                needs_assignee: false,
            } => {
                format!("amesh jobs update {} --state queued", quote(id))
            }
            JobAction::Retry {
                needs_assignee: true,
            }
            | JobAction::Send => format!(
                "amesh jobs update {} --state queued --assigned-peer {}",
                quote(id),
                quote(peer)
            ),
            JobAction::Nudge { to } => format!(
                "amesh peer notify {} {}",
                quote(to),
                quote(&format!("{}?", job.title))
            ),
            JobAction::Resend => format!(
                "amesh jobs update {} --state queued --assigned-peer PEER",
                quote(id)
            ),
            JobAction::Unknown => continue,
        };
        let key_name = match action {
            JobAction::Retry { .. } => "retry",
            JobAction::Send => "send",
            JobAction::Nudge { .. } => "nudge",
            JobAction::Resend => "resend",
            JobAction::Unknown => continue,
        };
        command.retain(|c| !c.is_control());
        commands.push((key_name, command));
    }
    commands
}
