use std::time::Duration;

use axum::http::StatusCode;
use axum::Json;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::{database_error as internal, Peer};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS knowledge (
  id TEXT PRIMARY KEY NOT NULL,
  circle TEXT NOT NULL,
  title TEXT NOT NULL,
  body TEXT NOT NULL,
  applies_to TEXT NOT NULL,
  evidence TEXT NOT NULL,
  publisher_peer TEXT NOT NULL,
  publisher_session TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL,
  revoked_at INTEGER,
  revoke_reason TEXT,
  revoked_by_peer TEXT,
  revoked_by_session TEXT,
  CHECK (expires_at > created_at),
  CHECK ((revoked_at IS NULL) = (revoke_reason IS NULL)
    AND (revoked_at IS NULL) = (revoked_by_peer IS NULL)
    AND (revoked_at IS NULL) = (revoked_by_session IS NULL)),
  CHECK (revoked_at IS NULL OR revoked_at >= created_at)
);
CREATE INDEX IF NOT EXISTS knowledge_circle_expires ON knowledge(circle, expires_at);
";

const COLUMNS: &str = "id,circle,title,body,applies_to,evidence,publisher_peer,publisher_session,created_at,expires_at,revoked_at,revoke_reason,revoked_by_peer,revoked_by_session";
pub(crate) const TTL_DEFAULT: u64 = 14 * 86400;
pub(crate) const TTL_MAX: u64 = 30 * 86400;
/* how long an expired or revoked entry stays readable by id before purge deletes it */
const KEEP_SECS: u64 = 7 * 86400;

pub(crate) fn ttl_days(secs: u64) -> u64 {
    secs / 86400
}

pub(crate) fn publish_tool_description() -> String {
    format!(
        "Publish reusable knowledge you have verified, with applicability and evidence. Same-circle only. Evidence is publisher-reported, not independently certified. Nothing is captured automatically. Skipping publication is normal. Publish only useful findings when your search missed and checked evidence later answered it, a blocker took substantial investigation, a measurement contradicted an assumption or an existing entry proved wrong. Skip status, progress, conversation summaries, single-lookup facts and unverified causes. Put lasting repository instructions in its documentation. Before publishing, search and get candidates to compare scope and evidence. Keep duplicates unchanged, use replaces for verified corrections or additions in the same scope, and retain distinct scopes or versions. After success rerun the original query or one or two realistic search terms. If searchable fields lack relevant words, add the missing terms with replaces. Otherwise check status and result limits. Keep the query realistic and never publish a second copy to pass the check. Default lifetime {} days, maximum {}; replaces atomically publishes a new entry and revokes the old one.",
        ttl_days(TTL_DEFAULT),
        ttl_days(TTL_MAX),
    )
}

pub(crate) fn ttl_seconds_description() -> String {
    format!(
        "Default {} ({} days), max {} ({} days). Shorten it when earlier revalidation is expected; go past the default only for findings expected to stay applicable with an explicit version or scope and replayable evidence. A pin or URL is not proof of stability, and a TTL never replaces checks before reuse.",
        TTL_DEFAULT,
        ttl_days(TTL_DEFAULT),
        TTL_MAX,
        ttl_days(TTL_MAX),
    )
}

const SEARCH_LIMIT: u64 = 5;
/* a delete waits this long for another connection before it reports the bytes as left behind */
const ERASE_BUSY_MS: u64 = 500;
/* the terminal page: one screenful, and the total says what the rest is */
pub(super) const KNOWLEDGE_PAGE: u64 = 50;
const QUERY_BYTES: usize = 256;
const QUERY_TERMS: usize = 8;
const EXCERPT_CHARS: usize = 300;

type Failure = (StatusCode, Json<Value>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishArgs {
    title: String,
    body: String,
    applies_to: String,
    evidence: String,
    ttl_seconds: Option<u64>,
    replaces: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    query: String,
    limit: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdArgs {
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeArgs {
    id: String,
    reason: String,
}

pub(super) fn call(
    db: &mut Connection,
    action: &str,
    args: Value,
    peer: &Peer,
    now: u64,
) -> Result<Value, Failure> {
    match action {
        "publish" => publish(db, parse(args)?, peer, now),
        "search" => search(db, parse(args)?, peer, now),
        "get" => {
            let args: IdArgs = parse(args)?;
            Ok(json!({"knowledge": read(db, &args.id, &peer.circle, now)?}))
        }
        "revoke" => {
            let args: RevokeArgs = parse(args)?;
            let reason = text("reason", &args.reason, 1024)?;
            mark_revoked(db, &args.id, &reason, peer, now)?;
            Ok(json!({"ok": true, "id": args.id}))
        }
        "delete" => erase(db, &parse::<IdArgs>(args)?.id, peer),
        _ => Err(fail(StatusCode::NOT_FOUND, "unknown knowledge action")),
    }
}

/* the row goes first, outside a transaction: VACUUM cannot run in one */
fn erase(db: &Connection, id: &str, peer: &Peer) -> Result<Value, Failure> {
    let changed = db
        .execute(
            "DELETE FROM knowledge WHERE id = ?1 AND circle = ?2",
            params![id, peer.circle],
        )
        .map_err(internal)?;
    if changed != 1 {
        return Err(not_found());
    }
    let _ = db.busy_timeout(Duration::from_millis(ERASE_BUSY_MS));
    let compacted = super::compact(db).and_then(|()| super::cut_back_log(db));
    let _ = db.busy_timeout(Duration::from_millis(super::BUSY_MS));
    let error = compacted
        .as_ref()
        .err()
        .map(|error| format!(" error={error:?}"))
        .unwrap_or_default();
    eprintln!(
        "amesh: knowledge deleted id={:?} circle={:?} peer={:?} session={:?} compacted={}{error}",
        id,
        peer.circle,
        peer.peer_id,
        peer.session_id,
        compacted.is_ok()
    );
    Ok(json!({"ok": true, "id": id, "compacted": compacted.is_ok()}))
}

/* an unrevoked row goes a week after its expiry; a revoked one goes a week after the stored
revocation, even when that came long after the expiry */
pub(super) fn purge(db: &Connection, now: u64) -> Result<usize, String> {
    db.execute(
        "DELETE FROM knowledge WHERE (revoked_at IS NULL AND expires_at < ?1) OR revoked_at < ?1",
        [secs(now.saturating_sub(KEEP_SECS))],
    )
    .map_err(|e| e.to_string())
}

/* the new row goes in first: when the entry it replaces is missing, foreign or already revoked,
the error drops the transaction and takes the insert with it */
fn publish(
    db: &mut Connection,
    args: PublishArgs,
    peer: &Peer,
    now: u64,
) -> Result<Value, Failure> {
    let title = text("title", &args.title, 200)?;
    let body = body_text(&args.body, 8192)?;
    let applies_to = text("applies_to", &args.applies_to, 2048)?;
    let evidence = text("evidence", &args.evidence, 2048)?;
    let ttl = args.ttl_seconds.unwrap_or(TTL_DEFAULT);
    if ttl == 0 || ttl > TTL_MAX {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            format!("ttl_seconds must be 1 to {TTL_MAX}"),
        ));
    }
    let id = format!("kn-{}", Uuid::new_v4().simple());
    let tx = db.transaction().map_err(internal)?;
    tx.execute(
        "INSERT INTO knowledge(id,circle,title,body,applies_to,evidence,publisher_peer,publisher_session,created_at,expires_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![
            id,
            peer.circle,
            title,
            body,
            applies_to,
            evidence,
            peer.peer_id,
            peer.session_id,
            secs(now),
            secs(now.saturating_add(ttl))
        ],
    )
    .map_err(internal)?;
    if let Some(old) = &args.replaces {
        mark_revoked(&tx, old, "replaced", peer, now)?;
    }
    let knowledge = load(&tx, &id, &peer.circle, now)?;
    tx.commit().map_err(internal)?;
    Ok(json!({"ok": true, "knowledge": knowledge}))
}

fn search(db: &Connection, args: SearchArgs, peer: &Peer, now: u64) -> Result<Value, Failure> {
    let query = args.query.trim();
    let mut terms: Vec<&str> = query.split_whitespace().collect();
    if terms.is_empty() || terms.len() > QUERY_TERMS || query.len() > QUERY_BYTES {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            format!("query must be 1 to {QUERY_TERMS} terms within {QUERY_BYTES} UTF-8 bytes"),
        ));
    }
    no_nul("query", query)?;
    let limit = args.limit.unwrap_or(SEARCH_LIMIT);
    if !(1..=SEARCH_LIMIT).contains(&limit) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            format!("limit must be 1 to {SEARCH_LIMIT}"),
        ));
    }
    /* LIKE folds ASCII case only, so a term repeated in another ASCII case is one condition
    and must count once toward the fallback below */
    let mut seen = std::collections::HashSet::new();
    terms.retain(|term| seen.insert(term.to_ascii_lowercase()));
    /* every term is literal: LIKE's wildcards and its escape character are escaped, and the
    fields are joined by a newline no term can hold, so a term never matches across two.
    Evidence stays out: it is only checked for shape, never for truth */
    let mut values: Vec<rusqlite::types::Value> =
        vec![peer.circle.clone().into(), secs(now).into()];
    let mut hits = Vec::new();
    for (index, term) in terms.iter().enumerate() {
        let pattern = term
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        values.push(format!("%{pattern}%").into());
        hits.push(format!(
            "((title || char(10) || body || char(10) || applies_to) LIKE ?{} ESCAPE '\\') AS hit_{index}",
            values.len()
        ));
    }
    let matched: Vec<String> = (0..terms.len())
        .map(|index| format!("hit_{index}"))
        .collect();
    let matched = matched.join(" + ");
    let sql = format!(
        "SELECT * FROM (SELECT {COLUMNS}, {} FROM knowledge \
         WHERE circle = ?1 AND revoked_at IS NULL AND expires_at > ?2) \
         WHERE {matched} >= ?{} ORDER BY {matched} DESC, created_at DESC, id ASC LIMIT ?{}",
        hits.join(", "),
        values.len() + 1,
        values.len() + 2
    );
    let run = |need: usize| -> Result<Vec<Value>, Failure> {
        let mut bound = values.clone();
        bound.push((need as i64).into());
        bound.push(secs(limit).into());
        let mut statement = db.prepare(&sql).map_err(internal)?;
        let items = statement
            .query_map(params_from_iter(bound), |row| {
                let entry = entry(row, now)?;
                let excerpt: String = entry["body"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(EXCERPT_CHARS)
                    .collect();
                let mut item = json!({
                    "id": entry["id"],
                    "title": entry["title"],
                    "excerpt": excerpt,
                    "applies_to": entry["applies_to"],
                    "publisher_peer": entry["publisher_peer"],
                    "publisher_session": entry["publisher_session"],
                    "created_at": entry["created_at"],
                    "expires_at": entry["expires_at"],
                    "status": entry["status"],
                });
                let mut missing = Vec::new();
                for (index, term) in terms.iter().enumerate() {
                    if row.get::<_, i64>(format!("hit_{index}").as_str())? == 0 {
                        missing.push(*term);
                    }
                }
                if !missing.is_empty() {
                    item["missing_terms"] = json!(missing);
                }
                Ok(item)
            })
            .map_err(internal)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(internal)?;
        Ok(items)
    };
    let mut items = run(terms.len())?;
    /* a query of three or more terms that misses by a word still names its entry; one or two
    terms stay strict, since half of two is any one common word */
    let fallback = terms.len().div_ceil(2).max(2);
    if items.is_empty() && fallback < terms.len() {
        items = run(fallback)?;
    }
    Ok(json!({"items": items}))
}

/* only an unrevoked row changes, so the first revocation's audit stands; MAX keeps revoked_at
from falling before created_at when the clock moved back */
fn mark_revoked(
    db: &Connection,
    id: &str,
    reason: &str,
    peer: &Peer,
    now: u64,
) -> Result<(), Failure> {
    let changed = db
        .execute(
            "UPDATE knowledge SET revoked_at = MAX(?1, created_at), revoke_reason = ?2, revoked_by_peer = ?3, revoked_by_session = ?4 WHERE id = ?5 AND circle = ?6 AND revoked_at IS NULL",
            params![secs(now), reason, peer.peer_id, peer.session_id, id, peer.circle],
        )
        .map_err(internal)?;
    if changed == 1 {
        return Ok(());
    }
    let exists: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM knowledge WHERE id = ?1 AND circle = ?2)",
            params![id, peer.circle],
            |r| r.get(0),
        )
        .map_err(internal)?;
    Err(if exists {
        fail(StatusCode::CONFLICT, "knowledge already revoked")
    } else {
        not_found()
    })
}

fn read(db: &Connection, id: &str, circle: &str, now: u64) -> Result<Value, Failure> {
    let prefix = id.strip_prefix("kn-").is_some_and(|suffix| {
        (4..32).contains(&suffix.len())
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    });
    if !prefix {
        return load(db, id, circle, now);
    }
    let mut query = db
        .prepare("SELECT id FROM knowledge WHERE circle = ?1 AND id GLOB ?2 LIMIT 2")
        .map_err(internal)?;
    let mut matches = query
        .query_map(params![circle, format!("{id}*")], |row| {
            row.get::<_, String>(0)
        })
        .map_err(internal)?;
    let full_id = matches
        .next()
        .transpose()
        .map_err(internal)?
        .ok_or_else(not_found)?;
    if matches.next().transpose().map_err(internal)?.is_some() {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({
                "error": "ambiguous knowledge id",
                "code": "AMBIGUOUS_ID",
                "hint": "Use a longer prefix or the full id from amesh_knowledge_search."
            })),
        ));
    }
    load(db, &full_id, circle, now)
}

fn load(db: &Connection, id: &str, circle: &str, now: u64) -> Result<Value, Failure> {
    db.query_row(
        &format!("SELECT {COLUMNS} FROM knowledge WHERE id = ?1 AND circle = ?2"),
        params![id, circle],
        |row| entry(row, now),
    )
    .optional()
    .map_err(internal)?
    .ok_or_else(not_found)
}

fn entry(row: &Row, now: u64) -> rusqlite::Result<Value> {
    let expires_at: i64 = row.get(9)?;
    let revoked_at: Option<i64> = row.get(10)?;
    let status = status(revoked_at, expires_at, now);
    Ok(json!({
        "id": row.get::<_, String>(0)?,
        "circle": row.get::<_, String>(1)?,
        "title": row.get::<_, String>(2)?,
        "body": row.get::<_, String>(3)?,
        "applies_to": row.get::<_, String>(4)?,
        "evidence": row.get::<_, String>(5)?,
        "publisher_peer": row.get::<_, String>(6)?,
        "publisher_session": row.get::<_, String>(7)?,
        "created_at": row.get::<_, i64>(8)?,
        "expires_at": expires_at,
        "revoked_at": revoked_at,
        "revoke_reason": row.get::<_, Option<String>>(11)?,
        "revoked_by_peer": row.get::<_, Option<String>>(12)?,
        "revoked_by_session": row.get::<_, Option<String>>(13)?,
        "status": status,
    }))
}

/* a row's state from its two timestamps; the operator list and every card use this one rule */
fn status(revoked_at: Option<i64>, expires_at: i64, now: u64) -> &'static str {
    if revoked_at.is_some() {
        "revoked"
    } else if expires_at <= secs(now) {
        "expired"
    } else {
        "active"
    }
}

/* the operator's reads: token and circle only, no peer identity, so a terminal can show the
table without claiming to be a peer. Active rows come first and history follows, each newest
first, and the limit is applied after that order so history never crowds out a live row */
pub(super) fn monitor_list(
    db: &Connection,
    circle: Option<&str>,
    now: u64,
) -> Result<Value, Failure> {
    let total: i64 = db
        .query_row(
            "SELECT count(*) FROM knowledge WHERE (?1 IS NULL OR circle = ?1)",
            params![circle],
            |row| row.get(0),
        )
        .map_err(internal)?;
    let mut statement = db
        .prepare(
            "SELECT id,circle,title,created_at,expires_at,revoked_at FROM knowledge
             WHERE (?1 IS NULL OR circle = ?1)
             ORDER BY (revoked_at IS NOT NULL OR expires_at <= ?2), created_at DESC, id ASC
             LIMIT ?3",
        )
        .map_err(internal)?;
    let items = statement
        .query_map(params![circle, secs(now), KNOWLEDGE_PAGE as i64], |row| {
            let expires_at: i64 = row.get(4)?;
            let revoked_at: Option<i64> = row.get(5)?;
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "circle": row.get::<_, String>(1)?,
                "title": row.get::<_, String>(2)?,
                "created_at": row.get::<_, i64>(3)?,
                "expires_at": expires_at,
                "revoked_at": revoked_at,
                "status": status(revoked_at, expires_at, now),
            }))
        })
        .map_err(internal)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(internal)?;
    Ok(json!({"captured_at": now, "total": total, "items": items}))
}

/* the selected row's full text, with the same circle scoping as the list */
pub(super) fn monitor_detail(
    db: &Connection,
    id: &str,
    circle: Option<&str>,
    now: u64,
) -> Result<Value, Failure> {
    db.query_row(
        &format!("SELECT {COLUMNS} FROM knowledge WHERE id = ?1 AND (?2 IS NULL OR circle = ?2)"),
        params![id, circle],
        |row| entry(row, now),
    )
    .optional()
    .map_err(internal)?
    .ok_or_else(not_found)
}

/* a derived struct also deserializes from an array, filling fields by position */
fn parse<T: DeserializeOwned>(args: Value) -> Result<T, Failure> {
    if !args.is_object() {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "knowledge arguments must be an object",
        ));
    }
    serde_json::from_value(args).map_err(|e| fail(StatusCode::BAD_REQUEST, e))
}

/* metadata limits count UTF-8 bytes of the trimmed value, which is the value stored */
fn text(field: &str, value: &str, max: usize) -> Result<String, Failure> {
    let value = value.trim();
    if value.is_empty() || value.len() > max {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            format!("{field} must be 1 to {max} UTF-8 bytes after trimming"),
        ));
    }
    no_nul(field, value)?;
    Ok(value.to_string())
}

/* the body is stored as written — indentation and a trailing newline are part of a
procedure — so only the blank check trims, and the limit counts the bytes stored */
fn body_text(value: &str, max: usize) -> Result<String, Failure> {
    if value.trim().is_empty() || value.len() > max {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            format!("body must be 1 to {max} UTF-8 bytes as given"),
        ));
    }
    no_nul("body", value)?;
    Ok(value.to_string())
}

/* LIKE reads both its pattern and the text only up to a NUL: a query term is cut there (one
that starts with a NUL matches every entry), and stored text after one could never match */
fn no_nul(field: &str, value: &str) -> Result<(), Failure> {
    if value.contains('\0') {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            format!("{field} must not contain U+0000"),
        ));
    }
    Ok(())
}

fn secs(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn fail(status: StatusCode, error: impl std::fmt::Display) -> Failure {
    (status, Json(json!({"error": error.to_string()})))
}

fn not_found() -> Failure {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "error": "unknown knowledge",
            "hint": "Use the full id: kn- followed by 32 lowercase hexadecimal digits. Short ids in messages are abbreviations; copy the complete id from amesh_knowledge_search."
        })),
    )
}

#[cfg(test)]
mod tests;
