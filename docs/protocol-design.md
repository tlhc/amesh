# Protocol (v0.1)

One-page snapshot of the hub in `src/hub/mod.rs`. CLI flags: `amesh --help`. MCP tool list: README.

- This is the v0.1-stable surface. Jobs, schedules, attachments, per-peer MCP registry, and timeline/transcript may change.
- Request bodies name the session field `session_id`.

## Auth

- If `AMESH_TOKEN` is set at `serve` start, HTTP needs `Authorization: Bearer <token>` (`check_auth`):
  - a mismatch is 401
  - an empty token means no check
- A request with an `Origin` header, which a browser sends with a web page's WebSocket or POST but not with its plain GET, gets 403 on every route, `/ws` and `/health` included.
- `GET /health` is always open. `version` is the package version and `revision` is the Git commit available at compile time, or null for builds without Git metadata. `build` identifies the running hub binary (`dev:ino:size:mtime` on Unix), or is null when unavailable.

## Roster

- `POST /peers` registers (alias `POST /peer/register`):
  - `peer_id`, `name` and `circle` must be 1-128 characters of `[A-Za-z0-9._-]`; anything else is 400
  - an omitted `name` keeps the stored one, else defaults to `peer_id`
  - supported backends are `pi`, `codex`, `claude-code` (alias `claude`) and `opencode`
  - `model` is optional; without one a session keeps the last model it named. The Claude, Codex and Pi hooks send it, OpenCode does not yet
- `GET /peers` probes sockets, then drops peers with no live WebSocket and `last_seen` older than 30s (`PEER_ONLINE_SECS`), and may persist.
- `GET /peers?detail=true` adds `build`, `stale`, `delivery` and `queued`. HTTP also accepts a bare `detail` or `1`, `yes`, and `on` as true, and `0`, `no`, and `off` as false. Values are case-insensitive and authentication precedes query validation. HTTP and MCP peer details and the `/snapshot` roster include `delivery_issue: "codex_thread_not_loaded"` when the active Codex drainer reports that its registered thread is unloaded.

## Ask

- `POST /ask` → `{"ok":true,"correlation_id":"ask-…"}`. Cross-circle needs `cross_circle: true` (`require_cross_circle`). A sender given by name is recorded as its peer id. The ack goes to that peer id only: to its row, or to the backlog kept for its session while it is away, never to a peer that later holds that id as its name; a job's reminders to its creator follow the same id.
- `POST /ask-many` checks every recipient and the cross-circle rule before it opens any ask; one that still fails after others went out returns its error with `parent_id` and the `asks` already opened. Batches live in memory: after a restart `GET /ask-many/{id}` is 404, and the asks are waited on by id.
- The hub closes an open ask, failed and `closed_by: "hub"`, when its recipient's session is replaced under the same name, did not come back within 24 h, or its recipient left with no session to come back for; the asker's copy reads `[failed] <reason>`.
- `GET /asks/pending?peer_id=` returns open asks for that peer. With an acknowledging WebSocket attached, the inbox is empty here; only WS `recv` retires those copies.
  - Otherwise, inbox records are returned with a `lease` id, held out of later reads for 60 s (`AMESH_LEASE_SECS`); an empty inbox has `lease: null`. A backlog reserved for an absent session also stays out of this response.
  - After accepting the records, `POST /asks/pending/settle` with `{"peer_id":"…","lease":"…"}` removes them and releases the lease. An unknown, expired or another peer's lease changes nothing. Leases live in memory; expiry or hub restart permits redelivery, so delivery is at least once.
- `POST /asks/{id}/wait` waits on that id, and returns early when the recipient stops at a prompt or ends its turn during the wait. While the ask is open the answer also carries `schema_version`, `captured_at`, its `state`, `from_peer_id`, `actions` and `for_secs` (seconds since the ask opened while it awaits pickup, otherwise since the recipient's current activity began; null when gone, offline or unstamped), all read at the final check; a closed ask's answer is unchanged. MCP `amesh_wait` adds the same fields.
- `POST /ack` with `correlation_id` closes the ask:
  - omitting `message` still closes
  - a body that names `from_peer` must name the recipient, otherwise 403; MCP always names the caller
  - an ack that names nobody is accepted, for operators
  - `failed: true` marks the ask failed, and the asker's copy reads `[failed] <message>`
  - a second ack whose message or `failed` differs from the first is 409

## Reminders

How a host is reminded of an ask it has not answered yet. The host-side rendering lives in `src/cli/mod.rs` (`hook`, `pending_reminder`); the pi extension is `src/cli/pi_hook.js`.

- An ask's text is given whole once, where it is delivered: the hook lists it with `text`, the inbox record carries it, or the host's own transport hands it to the model. Every later reminder names it as `{correlation_id, from_peer}` only, and a list that names asks that way adds one shared instruction (`OPEN_ASK_REMINDER`). There is no length threshold, no preview and no second full copy.
- `shown` is evidence that the text reached the host's current input or a native entry. It is not an acknowledgement: it neither closes the ask nor retires its transport, and the record is settled, acked and expired exactly as before. The hub keeps it in memory per peer (`shown: HashMap<String, HashSet<String>>`), only for the peer's current `session_id`, and reports it on each pending row as `shown`.
  - `POST /asks/shown` with `{peer_id, session_id, correlation_ids}` records the ids that are still open and belong to that peer and session; anything else is ignored and the reply lists what was `accepted` (`shown_asks`).
  - Claude Code and Codex report it from their hook: the ids this output printed whole, plus the ones the prompt carried (`hook` in `src/cli/mod.rs`, `printed` and `carried`).
  - Pi reports it from the extension once native evidence exists: a steered record whose marker is in the session's current branch (`Verify`, `MarkerIn` over `buildContextEntries`), or a custom message whose own entry landed (the presentation id in its `details`, never sent to the model).
- A compaction or a clear that continues the session drops what the model held, so a reminder then carries the text whole once more with a restore annotation (`status`: `still-open old ask: context restored after compaction or clear; not a new assignment`). A clear that starts a new session instead is a session replacement, and the ask is closed before any hook could restore it (see below).
  - Claude Code and Codex restore on `SessionStart` whose `source` is `compact` or `clear` (`hook`). Codex only runs that hook for the sources its group's matcher names, so `amesh setup codex` writes `startup|resume|clear|compact` (`CODEX_SESSION_START_MATCHER`). `setup codex --from` moves a group to that matcher only when every handler in it belongs to the installation being moved; a group another program or another installation shares, and a matcher amesh did not write, keep what they had and print a note (`take_compact_source`, `Absent` and `Shared`).
  - Claude Code's `/clear` starts a new session, which is not shown the old one's asks, so this restore branch never runs for it; nothing is claimed here about a Codex `clear`, which has not been measured.
  - Pi restores on `session_compact`. A compaction inside a running chain steers the restored context into it (`deliverAs: "steer"`); the primer and the restored asks are sent as one native message when the primer is missing, because pi's queue drains one steer at a time and a separate primer would reach the model alone.
- Claude Code gives the model only a 2 kB preview of a hook text over 10,000 characters, so a session that resumes to waiting messages gets them without the primer, which its transcript holds. What a `Notification` hook prints it drops, so that hook takes no messages: it reports the activity, and starts the session's drainer when the window has none.
- An ask belongs to a session. When a peer registers again under the same name with another session (a new Claude session or `/clear` under a pinned name, pi `new_session`), the hub closes the asks the old session still owed, failed and `closed_by: "hub"`, and the asker's copy reads `[failed] amesh: recipient's session was replaced under the same name` (the `replaced` branch in `src/hub/mod.rs`, `close_open_asks`). A new session is therefore not shown the old one's asks. In a Claude window without a pinned name, the session that `/clear`, `/resume` or `/branch` brings takes the window's name only if nothing waits for the one before: no message, no open ask to or from it, no queued job it assigned. Otherwise the one before keeps its name. A running MCP server is not told of the change: it speaks as the peer whose drainer feeds the window's inbox, the last one started. Every start and prompt stops the others once it has registered, and waits up to a second for the session's own to start. A `Stop` takes no messages while the last drainer started in the window is another peer's: it comes late, about a session that left.
- A hook line runs in the host's own shell. On Windows that is Codex's session shell, usually PowerShell, invoked as `-NoProfile -Command` (Codex `core/src/session/mod.rs` `build_hooks_config`, `core/src/shell.rs` `derive_exec_args`). amesh writes the program part in one of three forms (`windows_program_word` in `src/sys/mod.rs`, the short path from `GetShortPathNameW` in `src/sys/windows.rs`): a bare path when it holds only Unicode alphanumerics and `\ / : . _ - ~` and does not begin with `~`; else the 8.3 short path when that is safe in the same way; else PowerShell's `& '<path>'`, with each of the five characters PowerShell reads as a single quote (`'`, U+2018, U+2019, U+201A, U+201B) doubled. The first two run under both PowerShell and cmd.exe; the third needs PowerShell, and setup says so once. While the old executable is still on disk, `setup codex --from` recognises a hook written with its short path; once it is gone, a plain `setup` rebuilds the hook by name.
- Accepted costs and edges:
  - `shown` lives in hub memory, so a hub restart forgets it and the next reminder gives the text once more.
  - A host that kept an ask's own message through a compaction shows the original and the restored copy side by side.
  - On Pi, a steer the user had already queued can make the restored context arrive one sampling after the compaction retry.

## Jobs

- `POST /jobs` with `assigned_peer` creates a dispatched job:
  - the assignee must resolve (404). Assigning outside the coordinator's circle requires `cross_circle: true` (403) and a registered coordinator as `from_peer`. The hub records the target peer ID, circle and session for retries. The job stays in the coordinator's circle.
  - every id in `depends_on` must exist in the same circle (400)
- Optional `request_key` uses 1-128 characters from `A-Z a-z 0-9 . _ -` and requires a registered `from_peer` with a session ID. The key is scoped to that peer, session and circle. Repeat equivalent creation parameters to return the current job. Explicit defaults and backend aliases are canonicalized. Keys recorded before normalization still accept an exact retry of the original parameters. Reusing the key with other parameters or after the live job was swept returns 409 with the original `job_id`.
- Once a second the hub:
  - settles running jobs whose ask closed: `done`, or `failed` when the ask is failed
  - tells the creator of a queued job that cannot start (a dependency failed, was cancelled or deleted, or the assignee is gone), at once and then every `job_nudge_secs`
  - sends each queued job whose dependencies are all `done` as an ask from its creator
- That ask quotes each dependency's `result_summary`, up to `job_upstream_chars` (default 2000), after the job's own text:
  - every line starts with `| `
  - any other line break (`\r`, `\v`, `\f`, NEL, U+2028, U+2029) starts a quoted line too
  - control characters are dropped
- `PATCH /jobs/{id}`:
  - first settles a running job whose ask already closed, then applies the change
  - taking a running job out of `running` closes its still-open ask; its worker is told to stop, unless the same call sends it the job again
  - `state=queued` clears `result_summary` unless the call gives one; the closed ask keeps its reply
  - `assigned_peer` reassigns and `prompt` rewrites the next attempt; both are refused (409) while the new state is `running`. Retrying the same binding carries it forward. A new cross-circle binding requires `cross_circle: true`.
  - a dispatched job enters `running` only by being sent (409 otherwise)
- `GET /jobs` and `amesh_job_list` list jobs by creation second, then id; jobs that are ready together are sent in that order too.
- `GET /jobs/{id}/history` returns job metadata and dispatch attempts in order, with `ask_id`, `peer_id`, `session_id`, `opened_at`, `closed_at`, `closed_by` and `failed`. The session is the registered session at dispatch, when known. An upgrade can only backfill attempts still referenced by live jobs. History and request keys expire after the job has both left the live list and ended at least seven days ago.
- `DELETE /jobs/{id}` is 409 while a queued or running job depends on it. Deleting a live job also removes its history and request key.
- Jobs record `created_at` and asks `opened_at` and `closed_by` (`recipient`, `hand` or `hub`: who closed it); rows written before these fields existed leave them empty. Asks also store `from_circle` and `to_circle`; a row without `to_circle`, written by an older binary or rewritten by one after a downgrade, takes both from the stored peers and jobs when the hub starts.
- MCP job tools that name a caller act only on jobs in the caller's circle unless `cross_circle` is set. The bound cross-circle assignee can call `amesh_job_status` by ID and replies through the job's ask.
- Cleanup, with both periods set in `config.toml` (default 24 hours):
  - a chain of jobs whose jobs all ended at least `job_keep_secs` ago is deleted
  - a closed ask is deleted once it has been closed `ask_keep_secs` and no job refers to it
  - copies of closed or deleted asks are never delivered; a nudge still in the hub's queue is dropped with its ask
- `POST /gc`: `{"apply": false}` lists what would go; `{"apply": true}` cleans up now.

A legacy `state.json` is imported only into an empty SQLite state. The database records the import in the same transaction and retains the JSON as a backup. Existing SQLite data takes precedence when both are present.

## Notify and broadcast

- `POST /notify` is fire-and-forget. Same `cross_circle` rule.
- `POST /broadcast` goes to every other peer in the sender's circle:
  - a different `circle` needs `cross_circle: true`
  - do not ack a broadcast
- Sends by ask, ask-many, notify and chat return 429 `inbox full` when they would take a target without known recv support past 50 queued records, including leased ones. Broadcast reports each rejected target in `failed` and continues. Hub-generated replies, jobs and reminders can exceed this cap.

## Knowledge IDs

- `POST /knowledge/get` takes `from_peer` and `id`: a full `kn-` ID (32 lowercase hex digits) or a unique prefix with 4-31 digits after `kn-`. It matches retained entries in the caller's circle, including expired/revoked ones, and returns the full `knowledge.id` and status.
- No match: 404 `unknown knowledge`. Ambiguous: 409 with `code: "AMBIGUOUS_ID"`; supply more digits or a full ID from search.
- `revoke`, `delete` and `replaces` require full IDs.

## Events

- `GET /events` is the in-memory ring (last 500, cleared on restart). Each entry carries `seq` (rising by one per entry, starting at the clock in microseconds, so a restart on a clock that moves forward starts above every earlier entry), `at` (unix seconds) and, when it concerns an ask or a job, `topic` (that id):
  - `?since=<seq>` returns the entries after that seq; an event id is taken too and stands for its entry. An id the ring no longer holds, or a seq above the last issued seq, returns everything held. A seq inside the current run's own range is read as this run's: a clock set back to the previous start, within as many microseconds as the two runs pushed entries, can hide the entries up to it.
  - `?circle=NAME` keeps events whose `from_circle` or `to_circle` matches
- An ask's or job's events leave the ring when the hub deletes it, at the cleanup pass that deletes it.
- The MCP tool `amesh_events` without `since` lists the last 24 hours; it shows `seq` as text and takes a string or a number for `since`.

## Snapshot

- `GET /snapshot` is the read-only view for monitors such as `amesh tui`: the jobs, the asks they point at, the asks no job points at and the peers they name, as the last change to the hub left them. It is read without the hub lock: a request that is still changing the hub does not delay it, and it shows the state before that request.
  - `?circle=NAME` filters the jobs, and keeps the asks no job points at whose stored sender or recipient circle matches (every such ask without `circle`); `?detail=JOB_ID` also returns that job's title, prompt and result in full, `?ask=ASK_ID` that ask's `text` and `reply` in full as `ask_detail`.
  - Text fields, titles included, are cut to 400 characters, with `*_len` giving the full length; references that no longer resolve are listed under `missing` by kind: `asks`, `peers`, and `jobs` for a dependency the hub no longer has.
  - An ask's `to_peer_id` is matched by peer id only, so a recipient that left is listed under `missing` even when another peer has taken its name since. Assignees and senders are names, resolved the way the hub resolves them next.
  - Each peer carries its `activity` (below), or null while unknown, and `running`: its running jobs in every circle, counted by recipient (a job run by hand, which has no ask, by its assignee), so a filtered view can tell whether a job is its only one.
  - Each peer also says how the hub reaches it: `push` (a live WebSocket now), `acks` (that connection confirms each frame with recv) and `queued` (the records in its inbox it has not taken; for a peer that confirms, everything sent and not yet confirmed). `capabilities.delivery` marks hubs that send them.
  - It never probes peers, settles jobs, drains inboxes, writes the state file or records an event.
  - `roster` lists every peer in the requested circle (every peer without `circle`), sorted by `peer_id`, in the shape of `peers`; a monitor judges who is online from it.
  - `event_count` is the number of events `GET /events` would list for the same `circle`.
  - `hub_epoch` changes when the hub restarts; `capabilities` says which optional fields are filled (`roster`, `event_count`, `peer_activity`, ...); `ask_list` marks hubs that send the asks no job points at and each ask's `text`.
  - `schema_version` 2: every row also carries what the hub decides once for every reader, with one clock reading per snapshot. An ask has `state` (open with its recipient's `progress`, or closed with `outcome` and `failed_effective`), `actions`, `closed_just_now`, `opened_just_now` and `from_peer_id`. A job has `relation` to its ask, `progress` while it runs, `dispatch_state` while it is queued (the scheduler uses the same assessment), `worker`, `assignee_id` and `actions`. A peer has `liveness` and `delivery` (`condition`, and `stuck` once the oldest queued record has waited two seconds). The rules live in `src/hub/derive.rs`, the types in `src/wire.rs`; a version 1 reader ignores them, and `wire::decode_snapshot` reads a version 1 snapshot as neutral and a later one as unsupported.
- `GET /jobs`, `GET /jobs/{id}`, `GET /events` and `GET /peers/{name}/timeline` (also `/transcript`) read the same published state without taking the hub lock.

## Activity

- A runtime reports what it is doing: `work`, `idle`, or `wait` (a permission prompt, or a Claude Code or pi turn that its quota, its login or the like ended). The hub keeps it in memory only; after a restart every peer is unknown until it reports again.
- `POST /activity` takes `{"session_id", "state", "source"?, "reason"?}` and finds the peer by its session; a `peer_id` names the peer directly.
  - A report from a session that is not the peer's current one gets 409; an unknown peer 404; any other state 400.
  - A repeated state keeps its `since`; `reason` and `source` are cut to 120 and 32 characters and lose control characters.
  - `"check": true` marks a runtime's own look at its state; it yields to another state reported in the last 15 seconds, since a turn that has just reported work may not have started yet. The pi extension and the OpenCode plugin send their state this way every 10 seconds, so a report that a slow hub lost is made good.
- `POST /peers` may carry `"activity": {"state", "source"?, "reason"?}`, applied with the registration.
- Activity is cleared when a registration replaces the peer's session, when its socket closes, and when the peer is pruned; a failed Claude turn also when its session starts again (`"session_start": true` in the registration, sent by Claude's `SessionStart` hook). A registration's activity applies only once the registration is on disk.
- The hooks report:
  - Claude Code: `UserPromptSubmit` work; `Notification` `permission_prompt` wait with its message, `idle_prompt` idle; `PostToolUse` (async, so Claude never waits for it) work; `Stop` idle unless the hook blocks the stop. `StopFailure` wait with Claude's own text, when the quota, the login, the bill or the model is what ended the turn, since the next turn would end the same way; a subagent's failure does not count. It stays until the next prompt or session start: `idle_prompt` and the check below repeat it instead of an idle. A turn that Esc or any other API error ends runs no `Stop`, so every 10 seconds the drainer reads the state Claude keeps in `sessions/<CLAUDE_PID>.json` of its config directory (`CLAUDE_PID` comes with Claude Code 2.1.214) and, if the file names the peer's session, reports `idle` or `shell`, idle with a background command still running, as an idle check.
  - Codex: `UserPromptSubmit` work; `Stop` idle unless the hook blocks it. A failed or interrupted turn runs no `Stop`, so the drainer reads its thread every 10 seconds and reports one that is `idle` or in `systemError` (a turn the server failed) as an idle check. The drainer also starts a turn for the next message on such a thread, as on an idle one.
  - pi: `before_agent_start` and `agent_start` work. `agent_settled` reports idle a second later if pi's context still says idle with nothing pending, looking again each second while it does not, then every ten seconds after thirty tries; a run that starts meanwhile cancels it. pi clears its run flag just before `agent_settled` and may start a queued prompt right after it, so the settle alone does not mean idle. `agent_end` reports nothing. A run that its provider's error ended, after pi's own retries, is reported as wait with that error instead of idle, by the settle and by every check until the next good answer.

## WebSocket

- `GET /ws`. The first text frame must be `{"type":"connect","peer_id":"…"}` (or `name`), with optional `auth_token`, `recv`, `mark_replay` and `build`. The hub replies `{"type":"connected","peer_id":"…","name":"…"}`.
- Attachment waits for that peer's pending-read leases to end. Once attached, each outgoing greeting or event has a 30 s write deadline (`AMESH_WS_WRITE_SECS`); a failed write closes the connection and returns undelivered records to the inbox.
- If `recv` is true, the peer promises `{"type":"recv","id":"…"}` for each event with an id:
  - the hub drops the durable inbox row on a recv from the active socket (`acknowledge_event`). A recv with `session_id` must match the current owner.
  - each inbox row keeps the time its delivery was first owed (`queued_at`), through replay, requeue, transfer and restart; rows from before this field count from the upgrade
  - The Claude Code drainer sends `recv` after writing the runtime inbox. The Codex drainer confirms only a persisted `userMessage` with `clientId` equal to `amesh:<record ID>`. This requires indexed (`paginated`) thread history and the App Server history API in Codex 0.170.0. Other threads keep their messages queued.
  - For connections that request `mark_replay:true`, the hub marks fresh acknowledging deliveries with `replay:false` and inbox replays with `replay:true`. The Codex drainer treats an absent marker from an older hub as a possible replay. In-flight deliveries keep their Codex tail anchors in drainer memory. A cold replay immediately searches the latest eight turns for the ID, newest first. It stays at the head of its owner's queue until the search completes. An unavailable page leaves it queued for another delivery pass. A match confirms the record. A complete search of that window without a match allows a fresh submission. A crash before the input becomes visible in history, or an earlier receipt outside the window, can lead to duplicate input under the same ID.
  - The Pi extension writes each record to an accept log, `amesh-inbox/<peer>.jsonl` under the pi agent directory, before its `recv`. A record a crash caught before injection is injected on the next start within 24 h, and an ID the log holds is acknowledged again without injection. The extension requests `mark_replay:true`. A replay whose ID the log no longer holds, or a record without the marker, as an HTTP drain hands out, is looked up for its `record-id` attribute in the user messages of the whole session file; a match is acknowledged and logged as done without injection. So an ID gone from the log, after cleanup, pruning or a change of peer name, still reaches the session only once. A session tree pi cannot read gets the record again. The hub on the default state removes an accept log that no pi window holds once it has gone 24 h without a row, at start and every minute; `amesh gc` lists those logs and `--apply true` removes them.
  - The hub accepts the older `confirm` flag on `recv` as an unused member. The durable inbox is retired by the same `recv` rule.
  - Directed and broadcast messages use the same path. A receipt poll examines at most eight turn headers and four scoped item pages at a time and advances from its item cursors. For submissions tracked in memory, if the origin falls outside that window, the drainer checks the original turn for a positive receipt and keeps the message owed when the relevant range cannot be verified.
  - After an interrupted or failed turn closes and its related receipt range is complete, the drainer can retry into a running successor. Completed turns and uncertain submissions also require an idle check over a stable recent range. Until one heartbeat interval has passed after submission (10 seconds by default), checks may confirm a receipt but cannot decide absence or retain negative scan progress. Three automatic retries are allowed per drainer. Retries can reorder deliveries. A failure between acceptance and persistence, or an item index still missing a receipt after the grace interval, can result in repeated input under the same ID.
  - Codex pings may include `session_id` and `awaiting_confirmation` (record IDs accepted by App Server). The hub uses the matching session and current acknowledging socket. Detailed HTTP, MCP, and snapshots expose a nonzero count at `delivery.awaiting_confirmation`, which status and TUI also show. `queued` still counts all records. Only IDs awaiting confirmation are excluded from the stuck count and age.

## MCP

`POST /mcp` is JSON-RPC (`initialize`, `tools/list`, `tools/call`). `amesh mcp` is a stdio shim onto that HTTP route (`src/cli/mod.rs` `mcp()`).

Argument type errors for `assigned_peer`, `to_peers`, and job metadata (`backend`, `path`), type errors from the shared MCP boolean/integer readers, and malformed `depends_on` return HTTP 200 with `result.isError: true`. The text content is a JSON object with `code: "INVALID_ARGUMENT"`, `field`, `error`, and a correction `hint`. Whole-object validation in `amesh_ack` and `amesh_job_update` keeps HTTP 400. Other errors retain their existing HTTP status; omitted and null optional values keep their defaults.

`amesh_job_create` and `amesh_job_update` return the job without `prompt`; `amesh_job_status`, `amesh_job_list` with `detail=true` and the HTTP routes return it. `amesh_knowledge_publish` returns the entry without `body` and `evidence`; `amesh_knowledge_get` returns them.

## Aliases

Same handlers, no extra semantics:

| path | same as |
|------|---------|
| `POST /answer` | `POST /ack` |
| `GET /deliveries/pending` | `GET /asks/pending` |
| `POST /questions/ask-blocking` | blocking ask |
| `POST /sessions/resume` | `session_id` in body, then `session_notify` |
| `POST /sessions/{id}/controls/notify` | `session_notify` |
| `POST /sessions/{id}/controls/resume` | `session_notify` |

## Detailed peer discovery

- `amesh_list_peers(detail=true)` returns a JSON array of the same `PeerView` rows used by the snapshot roster, after the usual peer probe and circle check.
- Rows are sorted by peer ID. The default response keeps its five tab-separated columns.
- `running` counts jobs; `queued` counts retained inbox records; `activity: null` means unknown. `push` and `acks` describe the current transport.
- `build` is the identity the connected client reports, or null. Codex and Claude Code report the amesh binary they run, OpenCode reports the binary that generated its plugin, and Pi reports the hash of its `pi_hook.js` template.
- `stale` is true when a connected client's `build` differs from what the hub expects or is missing, false when it matches, and null otherwise.
