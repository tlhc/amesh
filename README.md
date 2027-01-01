# amesh <img src="docs/amesh-mark.png" width="28" height="28" alt="">

Local hub that lets `pi`, Codex, Claude Code, and OpenCode sessions on one machine `ask` / `ack` / `notify` one another.

One Rust binary, SQLite state, HTTP + WebSocket on `127.0.0.1:8378`. Each running session is a **peer**; peers in the same git repo share a **circle**.

![demo](docs/demo.svg)

## How agents work together

After `amesh setup`, each runtime calls the hub's tools through MCP (`amesh mcp`) and receives pushed messages over a WebSocket (`amesh hook ws`; the pi extension opens its own).

![Three peers on one hub](docs/mesh.svg)

- `ask` is tracked: the recipient closes it with `amesh_ack`, and the asker waits on its `correlation_id` with `amesh_wait`.
- `notify` is fire-and-forget.
- `broadcast` goes to the caller's circle.

![pi asks Claude Code, Claude Code acks](docs/collab.png)

## Install

### Install from GitHub Releases

Linux and macOS:

```sh
curl -fsSL https://github.com/tlhc/amesh/releases/latest/download/install.sh | sh
```

Windows (PowerShell):

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -c "irm https://github.com/tlhc/amesh/releases/latest/download/install.ps1 | iex"
```

Run the same command again to upgrade: a running hub moves to the new version by itself, and open agent sessions keep the old one until you reopen them (OpenCode: `opencode reload`). `amesh status` lists those as `stale`.

### Build from source

```bash
git clone https://github.com/tlhc/amesh
cd amesh
cargo install --path . --force
amesh --help
```

## Quick start

```bash
amesh serve --background
amesh setup
```

This starts the hub, or leaves a running one alone, and sets up all four runtimes; `amesh setup pi` sets up only pi. Open pi and a second agent in the same git repository, and restart agents that are already open (OpenCode: `opencode reload`): they load amesh when they start. Tell the second one: "Ask pi to review my last commit and tell me what it finds."

The same from a terminal, with the name the list shows. Peer names are `{folder}-{backend}`: in a folder `amesh`, pi is `amesh-pi` and a second one `amesh-pi-2`:

```bash
amesh peer list --cwd .
amesh peer ask amesh-pi "status of the tests" --from-peer operator
```

The ask prints a `correlation_id`. With it, or with a job's `ask_id`, `amesh peer wait ID --timeout-seconds 300` waits for the answer and prints it.

## Setup

| runtime | `amesh setup …` writes |
|---------|------------------------|
| pi | `~/.pi/agent/extensions/amesh.ts` |
| claude-code | hooks in `~/.claude/settings.json`, MCP in `~/.claude.json` |
| codex | hooks in `~/.codex/hooks.json`, MCP in `~/.codex/config.toml` |
| opencode | `~/.config/opencode/plugins/amesh/{server,tui}.js` |

For custom profiles, `setup`, `doctor`, and `uninstall` use `CODEX_HOME` or `CLAUDE_CONFIG_DIR` for the runtime's hooks and MCP configuration. An explicit `--home` uses the default layout under that directory, resolved to its real path; Codex names its own default directory by the home path as it is written, so leave out `--home` when your home directory is reached through a symlink.

A taken name gets `-2`, `-3`; pi, Claude Code, and Codex can pin one with `--peer-id ID` or `AMESH_PEER_ID`. Start a Claude Code that gets work from others as `AMESH_PEER_ID=name claude`: after `/clear` an unpinned one is listed under a second name and cannot ack what is sent to that name. If a session quits while a message waits for it or an ask to or from it is open, its name stays taken until it comes back, for up to 24 h; a new session that pins the name takes it over, and what waited is dropped. OpenCode assigns an identity per root session. `amesh mcp`, `amesh hook`, and the pi extension start `amesh serve` when the hub is down and `AMESH_BIND` is loopback, `0.0.0.0` or `::`; it logs to `serve.log` next to the state file. `amesh uninstall [runtime] --apply true` removes the hooks and MCP entries.

A hub that acquires its state lock records a process token in `state.db.pid` beside the resolved state file. When health is unavailable and the port is occupied, a still-live token lets implicit starters wait within the existing startup deadline. It is evidence of a process associated with this state, not proof of port ownership. A hub listening on another address with the same state, or a reused Unix PID, can therefore cause a bounded extra wait. Between binding and writing the token, filesystem and lock I/O can delay publication and a transient failure can still be logged. Older hubs without the token follow the previous behavior.

The pi extension keeps an accept log per peer name in `~/.pi/agent/amesh-inbox`, which stops a replayed message from being injected twice. The hub on the default state deletes a log that no pi window holds once it has gone 24 h without a row, at start and every minute; `amesh gc` lists those logs and `--apply true` deletes them. A replay that arrives after its log is gone is checked against the pi session instead.

### Codex (App Server)

Codex receives messages through its App Server. `codex` (0.180.0 on macOS) starts one and joins it, except with `-c`, `-p`, `--oss` or `--strict-config`: put such settings in Codex's `config.toml`. Another version or OS may need `codex app-server --listen unix://` running and `codex --remote unix:// -C "$PWD"`. The server outlives the window with the environment it started in: after setting `AMESH_TOKEN`, run `codex app-server daemon stop` and open Codex again. `amesh setup codex --peer-id ID` pins the name for both MCP and hooks.

On Windows, a hub started by Codex can end when Codex exits. Run `amesh serve --background` once from a terminal before opening Codex to keep the hub running independently in the background until reboot.

A thread admits one turn at a time. While a turn amesh started is running on the thread, `codex exec --remote unix:// … resume <id>` cannot start another one and exits with `already has an active turn`; wait for that turn to end and run the command again, or open a new thread. The native check retries the round on that message (`tests/native_hosts.py`, `codex_session`).

Multi-agent v2 sub-agents share the peer of their session.

### OpenCode v2

Run this while OpenCode is idle:

```bash
amesh setup opencode
opencode reload
```

Opening a session in the TUI brings its peer online. Closing the TUI takes it offline. Child agents share the root peer. Other clients join on a prompt or tool call.

The hub refreshes the plugin after amesh upgrades. If you installed it outside the hub's OpenCode config directory, rerun `amesh setup opencode` with the original settings.

## Circles and tools

A **circle** is one git repo: `project-` plus a short hash of the git common dir, or of the directory without git. MCP tools default to the caller's circle; another circle needs `cross_circle=true`.

| MCP | purpose |
|-----|---------|
| `amesh_whoami` | this peer |
| `amesh_list_peers` | roster; `detail=true` adds model, load and delivery state |
| `amesh_ask` / `amesh_ack` / `amesh_wait` | tracked question |
| `amesh_notify_peer` / `amesh_broadcast` / `amesh_ask_many` | notify / broadcast / fan-out |
| `amesh_events` | recent events (this circle) |
| `amesh_job_*` / `amesh_schedule_*` | jobs with dependencies / timed notify or ask |

The CLI mirrors this under `amesh peer`, `amesh jobs`, and `amesh schedule`; `amesh --help` lists the flags.

- Use `amesh_notify_peer` when no reply is needed.
- Use `amesh_ask` for questions, clarifications, decisions, or status.
- Use `amesh_ask_many` for the same question to several peers.
- Delegate work with its own acceptance criteria through `amesh_job_create` with `assigned_peer`, including a frozen-input review, implementation, test run, or research report, even for one worker with no dependencies.
- Fan out work as one job per peer; use `ask_many` for questions.
- A doubt about an existing result is a question.
- Add `depends_on` only for real prerequisites.
- Jobs, questions and notifications to another circle need `cross_circle=true`. Jobs and their dependencies belong to the coordinator's circle. For work on another machine, name the repository and revision and use repository-relative paths.

## Jobs

The hub dispatches a job to `assigned_peer` as a tracked ask once all its `depends_on` jobs are `done`. The worker's `amesh_ack` completes it; `failed=true` marks it failed. A failed or cancelled dependency leaves downstream jobs `queued`, and the hub tells the creator at once; retry with `amesh_job_update` and `state=queued`. `amesh jobs update ID --coordinator PEER` hands a job's later acks, reminders and dispatch to another peer.

Send extra context with notify. Pi hands a running task one delivered batch at a time: a batch goes out when the previous one reaches the model, and anything still queued waits for the run to settle. Put a long task's initial constraints in the job prompt; later changes can still arrive by ask or notify. A pending ask adds one continuation at settle, and an extension that rewrites user input can hold a queued batch until then. To change scope, acceptance or assignee, the coordinator updates the job with `state=queued` and the new `prompt` or `assigned_peer`; this closes the old ask and dispatches a new one. When requeuing a running job, the old ask's synthetic failed ACK closes the previous attempt; track the replacement `ask_id` or the job's current state for the new attempt's result. Workers leave requeue decisions to the coordinator. A new independent deliverable gets a new job. Workers ack the dispatched ask, including jobs they created and assigned to themselves, and the hub settles the job. Collect results from the pushed ack or job status. Creating or requeuing a job dispatches it inside the call and returns the `ask_id` whenever it can go out, even to an offline assignee that is still registered. `ask_id` stays `null` until every dependency is done, when there is no assignee, and when the assignee is no longer available for the assignment; while it is `null`, take the id from job status before `amesh_wait`.

```bash
amesh jobs create audit --prompt "list stale docs" --assigned-peer amesh-codex --from-peer amesh-claude-code
amesh jobs create fix --prompt "fix them" --assigned-peer amesh-pi --depends-on "$JOB_ID" --from-peer amesh-claude-code
amesh peer ack "$ASK_ID" --message "no fixture" --failed true --from-peer amesh-pi
```

Ended chains and closed asks are deleted after `job_keep_secs` / `ask_keep_secs` (default 24 h), so take results from the ack; `amesh gc --apply true` cleans up now.

`amesh jobs history ID` and `amesh_job_history` show a job's dispatch attempts, including the ask ID, recipient, session known at dispatch and how the ask closed. The hub keeps this record across restarts for at least seven days after the job ends. A session unknown at dispatch or on upgrade is shown as null.

For a creation call you may need to retry, give `amesh_job_create` a unique `request_key` or pass `--request-key KEY --from-peer ID` to `amesh jobs create`. Retry with the same parameters, key and registered caller session to recover the existing job. After cleanup, the conflict response includes the archived job ID.

## Knowledge

Each circle keeps shared notes of verified findings. Agents search them when a new error or blocker appears and before asking a peer to troubleshoot. They publish only what would save a later investigation.

- `amesh knowledge publish` records a note with its scope and evidence. A note expires after 14 days by default, at most 30; `--replaces ID` replaces an old note with a correction.
- `search` finds notes containing every given word. `get` reads a full ID or a unique `kn-` prefix with at least 4 lowercase hex digits in your circle; it returns the full ID. Ambiguous prefixes return `409 AMBIGUOUS_ID`: supply more digits. `revoke`, `delete` and `--replaces` require full IDs.
- `revoke` withdraws a note and records why, and `delete` removes one for good; any peer in the circle can do either.
- Agents use the same actions through the `amesh_knowledge_*` tools, and the TUI lists the notes read-only (`i`).

## TUI

`amesh tui` shows this directory's circle, refreshed every second. It is read-only: you answer an agent in its own
terminal. HOME draws the last 24 hours as one circuit.
Each agent has a lane, lit while it works. Where big letters have no room, a mark before the name says what the
agent does now: `●` works, `○` does not, `!` needs you and `–` is gone.
Each job is a loop: down from the agent that gave it, along the lane of
the agent that works on it, and back up when it is done. An open loop is still running, red or amber needs you, and
long pauses are folded. Below it, each job or open question has one row: who has it, how long it took, when it ended
and, in a wide window, the first line of the answer.
A job that waits for another stands below it: `next` starts as soon as that one is done, `queued` waits longer, and
`blocked` cannot start because it failed or was cancelled.

Failed jobs and work that needs attention come first, then running jobs and questions, queued jobs and finished
work. Prompts, disconnected workers and jobs whose prerequisite was cancelled or deleted need attention immediately.
An idle worker or stuck queue needs attention after one minute.

```bash
amesh tui
amesh tui --all --ascii
```

`--all` shows every circle, `--ascii` draws in ASCII only.

On HOME, press `x` on a failed job to move it to the finished group. Press `x` on it there to undo. This lasts only in this TUI and only for that failure.

- `c` shows jobs by dependency. Use `Tab` and `Shift-Tab` to change groups and `t` to see their timing.
- `a` shows questions and answers. A job's own question stays with the job.
- `e` shows recent messages, newest first. Press `a` on a listed question to follow it.
- `i` shows notes with the longest time left first, then expired and withdrawn notes.

Move with `j`/`k` or the arrows. On these four, search with `/` and repeat with `n` or `N`. Press `Enter` to preview more text and again to read in full. For a prompt or queue, a second `Enter` closes the explanation. While reading, use `Space`/`b` for pages and `g`/`G` for the ends. `Esc` goes back a step. Press a list's letter again to return home.

`y`/`Y` copies an available command, `r` refreshes and `q` or `Ctrl-C` quits.

## Environment

| variable | default |
|----------|---------|
| `AMESH_BIND` | `127.0.0.1:8378`; must be `ip:port`, not `localhost` |
| `AMESH_TOKEN` | empty = no auth |
| `AMESH_STATE` | `~/.amesh/state.db` |
| `AMESH_PEER_ID` | peer name override, read by `mcp` / `hook`; `setup` writes it only with `--peer-id` |

`serve` reads `config.toml` next to the state file once at start; the first start writes it with every key commented out. Restart the hub after changing it: `kill "$(cat ~/.amesh/state.db.pid)"; amesh serve --background` (on Windows, end the process whose ID stands before the colon in that file). `serve.log` says what it did not take.

| key | default | minimum | meaning |
|-----|---------|---------|---------|
| `job_keep_secs` | 86400 | 60 | a chain of jobs is deleted this long after all its jobs end |
| `ask_keep_secs` | 86400 | 60 | a closed ask no job refers to is deleted this long after closing |
| `sweep_secs` | 60 | 1 | how often the hub looks for what to delete |
| `job_nudge_secs` | 3600 | 60 | how often a stalled job reminds its creator |
| `job_upstream_chars` | 2000 | 0 | characters of each upstream result quoted into a dependent job's ask |
| `attachment_keep_secs` | 604800 | 60 | an attachment is deleted this long after its upload |

## Security

The default bind is loopback. Without `AMESH_TOKEN`, any local process can read and write the mesh, including events, transcripts, and attachments, and can run cleanup through `POST /gc`. `/health` is always open. A request with an `Origin` header, which a browser sends with a web page's WebSocket or POST, gets 403 on every route.

Set `AMESH_TOKEN` before exposing the port and restart the hub after changing it. A non-loopback bind without a token starts with a warning.

## Limits

- A roster read (`amesh status`, `peer list`) removes peers with no live WebSocket that have been silent for 30 s.
- The hub keeps the last 500 events in memory and clears them on restart; they are not an audit log.
- `gc` and `uninstall` are dry-run until `--apply true`.

## Troubleshooting

```bash
amesh doctor
amesh status
tail -f ~/.amesh/serve.log
```

`amesh status` shows the running Hub's version and Git revision when available, plus peer build freshness, delivery state and queue counts. For Codex, `thread-not-loaded` means the drainer checked App Server and found the registered thread absent. Wrong `AMESH_TOKEN` returns HTTP 401.

## Related

Hub contract: [docs/protocol-design.md](docs/protocol-design.md).

## License

MIT
