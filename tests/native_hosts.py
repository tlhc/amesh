"""Real agent hosts in sessions against a scripted model, Windows above all.

usage: python tests/native_hosts.py <path to amesh or amesh.exe> [--lane=all|hosts|lifecycle] [claude] [codex] [codex-live] [pi] [opencode] [s3]
       [claude-life] [codex-compact] [pi-life] [boundaries] [pi-bound] [codex-bound] [hub-lifetime] [hub-lifetime2] [recovery] [pi-session]

Each host runs in a profile of its own (home, config, data and sessions under the run's root),
against tests/fake_model.py on a loopback port, with amesh set up for it the way a user sets it
up and a hub of the run's own. A scenario holds one session for many rounds, as a user does:
the model calls amesh_whoami, a peer of the run's own asks while the session is idle and while a
model call is held open, and the model acks each ask once with the nonce its sender made. s3 asks
from a Claude Code session to a Codex thread and back. The checks read what each host sent the
model, the host's own events and the hub's state. Exit status 0 when every check holds; after a
failure the run's directory stays for a look.

Rules a scenario follows, each of them something a review has had to catch:

- Take the window a reminder is looked for in (`last_seq`) before `send_ask`, never after: a host
  can run its whole turn, reminder and all, before the command that sends the ask returns.
- Decide that something never appeared after the last round, over the whole request body: what is
  new in a request (`latest_input`) starts after the last assistant message, so a message kept in
  history or a reminder that arrives a round later is not in it.
- Count an ask in every form a hook may hand it over: on the host's own transport as a
  `<peer-message>`, in a pending list as a row, or in the hook's own `Inbox:` array as a record.
  One ask shown once is one form; a second form in the same input is a second showing.
- Match a row field by field, with the values of `correlation_id` and `from_peer`: a row that only
  carries the right keys is not the same row.
- Read "one list" per `Pending asks` block, not per request. A request carries one instruction per
  list whose rows name an ask that way; Claude Code renders a Stop reason twice, so a request can
  hold the same list twice.
- Keep the host's behaviour apart from amesh's: a compaction keeps some messages, and a session
  replacement closes what the old session still owed. A hub restart is neither, and no check may
  pass because it looks like one.
- A script subclass that overrides `Script.shown` must not take `self.lock`: the call already runs
  under it. Serialize a whole call with a lock of its own (`HoldingScript.call_lock`).
- Name a scenario's own classes after its host (`CodexAutoCompactScript`, `ClaudeLifecycleScript`,
  `PiLifecycleScript`), so
  two scenarios that grow side by side keep their names.
- Wait for a host to be ready on the host's own report (`mcpServerStatus/list`, `hooks/list`, a
  socket it created), never on a sleep.
"""
import base64
import json
import os
import queue
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
import uuid

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from fake_model import ROUTES, Failure, FakeModel, Text, Tool, latest_input, offered_tools, strings, tool_outputs  # noqa: E402
from free_port import free_port  # noqa: E402

windows = os.name == "nt"
failures = []
# how long a check waits for what must happen: only a hang lasts this long, so the limit never
# measures the machine
STUCK = 120
# how long a held model call leaves a host for what nobody reports: what it does with an ask that
# reached its drainer or plugin
HANDOVER_SECS = 5
if __name__ == "__main__":
    for stream in (sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8", errors="backslashreplace")


def check(name, ok, detail=""):
    print(("ok   " if ok else "FAIL ") + name + (f": {detail}" if detail and not ok else ""), flush=True)
    if not ok:
        failures.append(name)


SCENARIOS = ["claude", "codex", "codex-live", "pi", "opencode", "s3",
             "claude-life", "codex-compact", "pi-life", "boundaries", "pi-bound", "codex-bound",
             "hub-lifetime", "hub-lifetime2", "recovery", "pi-session"]


def select_scenarios(args):
    if not args or args == ["--lane=all"]:
        return list(SCENARIOS)
    if args == ["--lane=hosts"]:
        return [name for name in SCENARIOS if not name.startswith("hub-lifetime")]
    if args == ["--lane=lifecycle"]:
        return [name for name in SCENARIOS if name.startswith("hub-lifetime")]
    if any(arg.startswith("--lane=") for arg in args):
        raise ValueError("choose one of --lane=all, --lane=hosts, --lane=lifecycle")
    return args


# short on purpose: Codex's App Server socket is CODEX_HOME + the 42 characters of
# app-server-control/app-server-control.sock, which an AF_UNIX address holds only up to 104
# bytes on macOS and 108 on Windows
# AMESH_NATIVE_ROOT names a directory the run's own one goes into, so a CI job can keep it when a
# check fails
if __name__ == "__main__":
    hosts = select_scenarios(sys.argv[2:])
    native_root = os.environ.get("AMESH_NATIVE_ROOT")
    if native_root:
        os.makedirs(native_root, exist_ok=True)
    root = tempfile.mkdtemp(prefix="amxh-", dir=native_root or (None if windows else "/tmp"))
    work = os.path.join(root, "工作区")
    os.makedirs(work)
    exe = os.path.join(root, "amesh 安装", os.path.basename(sys.argv[1]))
    os.makedirs(os.path.dirname(exe))
    shutil.copy2(sys.argv[1], exe)
    capture_hook = os.path.join(root, "capture_hook.py")
    with open(capture_hook, "w", encoding="utf-8") as f:
        f.write("import json, os, sys\nwith open(os.environ['HOOK_CAPTURE_FILE'], 'a', encoding='utf-8') as out:\n"
                "    out.write(json.dumps({'stdin': sys.stdin.read()}) + '\\n')\n")
    started = []
    profiles = []


# a slow machine must not use up amesh's own patience with a hub that starts, with git and with a request
PATIENCE = {"AMESH_HUB_START_SECS": "60", "AMESH_GIT_SECS": "60", "AMESH_REQUEST_SECS": "60"}


def let_codex_call(codex_home, tools):
    """amesh's MCP tools approved up front, for no one is there to approve a call, and nothing else.
    Codex hands an MCP server only the environment its entry names, the table setup ends the file with"""
    with open(os.path.join(codex_home, "config.toml"), "a", encoding="utf-8") as f:
        f.write("".join(f'{key} = "{value}"\n' for key, value in PATIENCE.items()))
        f.write("".join(f'\n[mcp_servers.amesh.tools.{tool}]\napproval_mode = "approve"\n' for tool in tools))


def profile_env(name):
    """an environment whose home, and everything a host keeps under it, is the run's own"""
    home = os.path.join(root, f"{name}-home")
    os.makedirs(home)
    prefixes = ("AMESH_", "CLAUDE_", "CODEX_", "PI_", "OPENCODE_", "ANTHROPIC_", "OPENAI_", "XDG_")
    env = {k: v for k, v in os.environ.items() if not k.startswith(prefixes)}
    env.pop("HOME" if windows else "USERPROFILE", None)
    env["USERPROFILE" if windows else "HOME"] = home
    if windows:
        env["APPDATA"] = os.path.join(home, "AppData", "Roaming")
        env["LOCALAPPDATA"] = os.path.join(home, "AppData", "Local")
        os.makedirs(env["APPDATA"])
        os.makedirs(env["LOCALAPPDATA"])
    env["AMESH_BIND"] = f"127.0.0.1:{free_port()}"
    env.update(PATIENCE)
    profiles.append(env)
    return home, env


def program(name):
    found = shutil.which(name, path=os.environ.get("PATH"))
    check(f"{name} is on PATH", found is not None)
    return found


def run(argv, env, timeout=STUCK):
    result = subprocess.run(argv, env=env, cwd=work, capture_output=True, timeout=timeout,
                            stdin=subprocess.DEVNULL)
    return result.returncode, result.stdout.decode(errors="replace"), result.stderr.decode(errors="replace")


def start(argv, env):
    """a long-lived child whose stdout lines arrive on a queue"""
    process = subprocess.Popen(argv, env=env, cwd=work, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                               stderr=subprocess.PIPE, start_new_session=not windows)
    started.append(process)
    lines = queue.Queue()
    threading.Thread(target=lambda: [lines.put(line) for line in process.stdout], daemon=True).start()
    errors = []
    threading.Thread(target=lambda: [errors.append(line) for line in process.stderr], daemon=True).start()
    return process, lines, errors


def end(process):
    if process.poll() is None:
        if windows:
            subprocess.run(["taskkill", "/PID", str(process.pid), "/T", "/F"], capture_output=True)
        else:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):  # EPERM is macOS's answer when only a zombie is left
                process.kill()
    try:
        process.wait(timeout=10)
    except subprocess.TimeoutExpired:
        pass


def peers(env):
    try:
        with urllib.request.urlopen(f"http://{env['AMESH_BIND']}/peers", timeout=STUCK) as answer:
            return json.loads(answer.read())
    except (OSError, ValueError):
        return []


def program_of(pid):
    """the program file a process runs: this run's copy of amesh sits in a directory of its own"""
    if windows:
        # PowerShell writes the console code page unless told otherwise, which turns the run's
        # non-ASCII directory into another name
        out = subprocess.run(["powershell", "-NoProfile", "-Command",
                              f"[Console]::OutputEncoding = [Text.Encoding]::UTF8; (Get-Process -Id {pid}).Path"],
                             capture_output=True, encoding="utf-8", errors="replace").stdout.strip()
        return out or None
    out = subprocess.run(["ps", "-o", "command=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
    for spelling in (exe, os.path.realpath(exe)):
        if out.startswith(spelling):
            return spelling
    return out.split()[0] if out else None


def same_file(a, b):
    return bool(a and b) and os.path.normcase(os.path.realpath(a)) == os.path.normcase(os.path.realpath(b))


def listening_pids(address):
    port = address.rsplit(":", 1)[1]
    if windows:
        out = subprocess.run(["netstat", "-ano", "-p", "TCP"], capture_output=True, text=True).stdout
        return [p[4] for p in (line.split() for line in out.splitlines())
                if len(p) >= 5 and p[1] == address and p[3] == "LISTENING"]
    return subprocess.run(["lsof", "-nP", f"-iTCP:{port}", "-sTCP:LISTEN", "-t"],
                          capture_output=True, text=True).stdout.split()


def stop_hub(env):
    """stops the hub of a profile, the run's own copy and nothing else on its port, and waits for
    the port to come free"""
    address = env["AMESH_BIND"]
    for pid in listening_pids(address):
        if same_file(program_of(pid), exe):
            try:
                os.kill(int(pid), signal.SIGTERM)
            except OSError:
                pass
    deadline = time.monotonic() + STUCK
    while time.monotonic() < deadline and any(same_file(program_of(pid), exe) for pid in listening_pids(address)):
        time.sleep(0.2)


# amesh renders a peer message as <peer-message from="@a" to="@b" type="ask" correlation-id="..."
# record-id="...">, and the OpenCode plugin as <peer-message type="ask" from_peer="a" to_peer="b"
# correlation_id="...">; a body never holds another opening tag. A hook that reminds the model
# of what it still owes lists the open asks as JSON after "Pending asks:", and the records it
# hands over itself as a JSON array after "Inbox:" (src/cli/mod.rs, hook: the records still owed
# once its own transport has not settled them). Both arrays are pretty printed, so each ends
# with a line holding the closing bracket alone
PEER_MESSAGE = re.compile(r'<peer-message((?:\s+[\w-]+="[^"]*")*)>((?:(?!<peer-message).)*?)</peer-message>', re.S)
ATTRIBUTE = re.compile(r'([\w-]+)="([^"]*)"')
PENDING = re.compile(r"Pending asks:\s*")
INBOX = re.compile(r"Inbox:\s*")
# the start of the one instruction a list adds for its rows that name an ask by id and sender
READ_BACK = "Rows that name only a correlation_id and from_peer"


def section_lists(header, text):
    """every JSON array a hook writes after this section's header. A decoder reads each value, so
    an empty one (`Inbox: []`) or a bracket inside a string cannot swallow the next section"""
    decoder = json.JSONDecoder()
    for match in header.finditer(text):
        try:
            value, _ = decoder.raw_decode(text, match.end())
        except ValueError:
            continue
        if isinstance(value, list):
            yield value


def peer_messages(text):
    """(type, correlation id, body, form) of each message text hands the model, in any of the three
    forms amesh uses: "message" for the host's own transport, "pending" for a row of a pending list,
    and "inbox" for a record a hook hands over itself"""
    for match in PEER_MESSAGE.finditer(text):
        attributes = {key.replace("_", "-"): value for key, value in ATTRIBUTE.findall(match.group(1))}
        if attributes.get("correlation-id"):
            yield attributes.get("type"), attributes["correlation-id"], match.group(2).strip(), "message"
    for rows in section_lists(PENDING, text):
        for row in rows:
            if isinstance(row, dict) and row.get("open") and row.get("correlation_id"):
                yield "ask", row["correlation_id"], str(row.get("text", "")).strip(), "pending"
    for records in section_lists(INBOX, text):
        for record in records:
            if not isinstance(record, dict) or not record.get("correlation_id"):
                continue
            kind = record.get("type")
            # an ask carries text, an ack or a notify its message: take whichever is there
            body = record.get("text") or record.get("message")
            yield kind, record["correlation_id"], str(body or "").strip(), "inbox"


def full_text_forms(text, cid):
    """the forms of this input that carry the ask's whole text, in the order the model meets them:
    a raw peer message, a pending row with text, or an inbox record with text"""
    return [form for kind, c, body, form in peer_messages(text) if kind == "ask" and c == cid and body]


def peer_asks(text):
    """(correlation id, body, form) of each ask in text"""
    return [(cid, body, form) for kind, cid, body, form in peer_messages(text) if kind == "ask"]


def closes(number, text):
    """whether text carries a closing reply that names round number among what it handled"""
    return re.search(rf'done: [^"]*?\bround {number}\b', text) is not None


def asks_in(body):
    """correlation id -> how many times the request carries that ask on the host's own transport.
    An inbox record is a hook rendering of a record the transport has not settled, so it is not
    counted here; asks_seen covers every form"""
    counts = {}
    for text in strings(body):
        for cid, _, form in peer_asks(text):
            if form == "message":
                counts[cid] = counts.get(cid, 0) + 1
    return counts


def asks_seen(body):
    """the correlation ids a request shows the model in any form"""
    return {cid for text in strings(body) for cid, _, _ in peer_asks(text)}


class Script:
    """the model of one session, answering each request from what is new in it: a new round
    asks for whoami when listed and asks a peer when asks_out says so, a new ask is acked once
    (one whose text says defer at the next round), an ack handed back is noted, and a tool's
    output leads to the next step or to the closing text. A round listed in holds keeps its first answer until the run
    releases it, so the host stays busy in a model call meanwhile. Requests without tools are a
    host's side calls (a title, say) and get a plain answer. Once failure is set, it answers all."""

    def __init__(self, whoami_rounds=(), holds=(), asks_out=None):
        self.whoami_rounds = set(whoami_rounds)
        self.asks_out = asks_out or {}
        self.acks = []
        self.holds = {number: (threading.Event(), threading.Event()) for number in holds}
        self.lock = threading.Lock()
        self.rounds = set()
        self.handled = set()
        self.duplicates = []
        self.deferred = []
        self.steps = []
        self.searched = set()
        self.subjects = []
        self.outputs = []
        self.problems = []
        self.compacting = False
        self.summaries = 0
        self.restorable = set()
        self.restored = []
        self.rebuilt = False
        self.inbox_restore = False
        self.failure = None

    def begin_compaction(self):
        """the host summarizes its history next: its requests until end_compaction get a summary
        that names no ask, the way a summary can drop one"""
        with self.lock:
            self.compacting = True

    def end_compaction(self, still_open):
        """the asks still open when a compaction ends may be shown once more, the host handing
        back what the summary dropped"""
        with self.lock:
            self.compacting = False
            self.restorable = set(still_open) & self.handled
            self.rebuilt = True

    def shown(self, new_text, side, rebuilt=False):
        """the asks this input shows the model, each once, with any second showing noted. The
        first turn input after a compaction is the history the host rebuilt: an ask's own message
        in it is one the host kept through the compaction, which amesh did not send again, and
        it may be kept once; that input alone may hand an open ask back, once, in a pending list.
        A hub restart is not a compaction: it may hand the text back as an inbox record too, and a
        subclass asks for that by setting inbox_restore for the one input that answers rebuilt.
        Any full text after it is a second showing again"""
        forms = {}
        kept = {}
        for cid, text, form in peer_asks(new_text):
            if rebuilt and form == "message" and cid in self.handled:
                kept[cid] = kept.get(cid, 0) + 1
                continue
            forms.setdefault(cid, []).append((text, form))
        for cid, times in kept.items():
            if times > 1:
                self.duplicates.append(f"{cid}'s own message kept {times} times through the compaction")
        fresh = {}
        for cid, shows in forms.items():
            where = "+".join(form for _, form in shows) + (" in a side request" if side else "")
            if len(shows) > 1:
                self.duplicates.append(f"{cid} shown {len(shows)} times in one input ({where})")
            if rebuilt and cid in self.restorable and all(
                    form == "pending" or (form == "inbox" and self.inbox_restore) for _, form in shows):
                self.restored.append(cid)
            elif cid in self.handled:
                self.duplicates.append(f"{cid} shown again after the model had it ({where})")
            elif not side:
                fresh[cid] = shows[0][0]
        if rebuilt:
            self.restorable = set()
        return fresh

    def __call__(self, path, body):
        if self.failure:
            return self.failure
        tools = offered_tools(body)
        latest = latest_input(path, body)
        new_text = "\n".join(strings(latest))
        with self.lock:
            if self.compacting:
                self.summaries += 1
                return Text("summary: the session went through numbered rounds")
        if not tools:
            with self.lock:
                self.shown(new_text, side=True)
            return Text("stub side answer")
        hold = None
        with self.lock:
            self.outputs += ["\n".join(strings(output)) for output in tool_outputs(path, latest)]
            for kind, cid, text, _ in peer_messages(new_text):
                if kind == "ack" and (cid, text) not in self.acks:
                    self.acks.append((cid, text))
                    self.subjects.append(f"ack {cid}")
            rebuilt, self.rebuilt = self.rebuilt, False
            for cid, text in self.shown(new_text, side=False, rebuilt=rebuilt).items():
                self.handled.add(cid)
                self.subjects.append(f"ask {cid}")
                if "defer" in text:
                    # put off, the way a model busy with something else leaves an ask open
                    self.deferred.append((cid, text))
                else:
                    self.steps.append(("amesh_ack", {"correlation_id": cid, "message": f"got {text}"}))
            for number in map(int, re.findall(r"\bround (\d+)\b", new_text)):
                # a round asked again, its first answer dropped (Codex restarts a sampling a steer
                # lands in), is named again in the closing text
                if f"round {number}" not in self.subjects:
                    self.subjects.append(f"round {number}")
                if number in self.rounds:
                    continue
                self.rounds.add(number)
                for cid, text in self.deferred:
                    self.steps.append(("amesh_ack", {"correlation_id": cid, "message": f"got {text}"}))
                self.deferred = []
                if number in self.whoami_rounds:
                    self.steps.append(("amesh_whoami", {}))
                if number in self.asks_out:
                    to, text = self.asks_out[number]
                    self.steps.append(("amesh_ask", {"peer_name": to, "query": text}))
                hold = self.holds.get(number)
            reply = self.next_step(tools)
        if hold:
            holding, release = hold
            holding.set()
            release.wait(STUCK)
        return reply

    def next_step(self, tools):
        """the next tool call of this turn under the name the host offers it, or the closing text"""
        while self.steps:
            name, arguments = self.steps[0]
            for offered in (name, f"mcp__amesh__{name}"):
                if offered in tools:
                    self.steps.pop(0)
                    return Tool(offered, arguments, tools[offered])
            if "ToolSearch" in tools and name not in self.searched:
                self.searched.add(name)
                return Tool("ToolSearch", {"query": f"select:mcp__amesh__{name}", "max_results": 5})
            self.problems.append(f"{name} is not among the tools offered: {sorted(map(str, tools))[:40]}")
            self.steps.pop(0)
        closing, self.subjects = f"done: {', '.join(self.subjects)}", []
        return Text(closing)


class Events:
    """the JSON lines a child printed, all kept in order, so a wait can look past a point"""

    def __init__(self, lines):
        self.lines = lines
        self.seen = []

    def drain(self):
        """takes in every line printed so far and returns how many events that makes"""
        while True:
            try:
                self.add(self.lines.get_nowait())
            except queue.Empty:
                return len(self.seen)

    def add(self, line):
        try:
            self.seen.append(json.loads(line))
        except ValueError:
            self.seen.append({"raw": line.decode(errors="replace").rstrip()})

    def wait(self, done, after=0):
        """the index of the first event at or past after that satisfies done, or None in time"""
        index, deadline = after, time.monotonic() + STUCK
        while True:
            while index < len(self.seen):
                if done(self.seen[index]):
                    return index
                index += 1
            left = deadline - time.monotonic()
            if left <= 0:
                return None
            try:
                self.add(self.lines.get(timeout=min(0.5, left)))
            except queue.Empty:
                continue


def amesh_json(env, *args, timeout=STUCK):
    code, out, err = run([exe, *args], env, timeout=timeout)
    try:
        return json.loads(out)
    except ValueError:
        return {"exit": code, "stdout": out[-300:], "stderr": err[-300:]}


def register_sender(env):
    """a peer of the run's own in the session's circle that sends the asks and takes the acks"""
    return amesh_json(env, "peer", "register", "--name", "l2-sender", "--backend", "pi", "--path", work,
                      "--peer-id", "l2-sender")


def send_ask(env, to, label):
    """an ask whose text is a nonce made here, the only place it comes from"""
    nonce = f"nonce-{label}-{uuid.uuid4().hex[:10]}"
    sent = time.time()
    answer = amesh_json(env, "peer", "ask", to, nonce, "--from-peer", "l2-sender", "--watch", "false")
    return {"nonce": nonce, "cid": answer.get("correlation_id"), "sent": sent, "answer": answer}


def hand_over(env, peer):
    """leave a session whose model call is held the time to take what was just sent: until its drainer or
    plugin tells the hub that it took it (Codex's does with its next beat), then HANDOVER_SECS"""
    deadline = time.monotonic() + STUCK
    row = {}
    while time.monotonic() < deadline:
        row = next((row for row in snapshot(env).get("peers") or [] if row.get("peer_id") == peer), {})
        if row.get("queued") == (row.get("delivery") or {}).get("awaiting_confirmation", 0):
            break
        time.sleep(0.1)
    else:
        print(f"     the hub still keeps what was sent to {peer}: {json.dumps(row)[:300]}", flush=True)
    time.sleep(HANDOVER_SECS)


def await_ack(env, ask, seconds=STUCK):
    ask["result"] = amesh_json(env, "peer", "wait", ask["cid"], "--timeout-seconds", str(seconds), timeout=seconds + 30)
    return ask["result"]


def snapshot(env):
    try:
        with urllib.request.urlopen(f"http://{env['AMESH_BIND']}/snapshot", timeout=STUCK) as answer:
            return json.loads(answer.read())
    except (OSError, ValueError):
        return {}


def carries_history(host, requests, last_round, first_round, asks, as_message):
    """the last of requests naming round last_round still carries every round since first_round
    before it and each of asks (once, where it came as a peer message)"""
    conversations = (conversation_items(entry["path"], entry["body"]) for entry in reversed(requests)
                     if is_main_request(entry))
    last = next((items for items in conversations if re.search(rf"\bround {last_round}\b", json.dumps(items))), [])
    history, carried = json.dumps(last), asks_in(last)
    missing = [n for n in range(first_round, last_round) if not re.search(rf"\bround {n}\b", history)]
    kept = [ask["cid"] in asks_seen(last) and (carried.get(ask["cid"]) == 1 or not as_message) for ask in asks]
    since = f" since round {first_round}" if first_round > 1 else ""
    check(f"{host}: round {last_round} still carries every earlier round{since} and each ask"
          + (" once" if as_message else ""), bool(last) and not missing and all(kept),
          f"last round found {bool(last)}, missing rounds {missing}, asks {carried}")


def session_of(env, peer_id):
    """the session id the hub holds for a peer, from its peer list (the snapshot leaves it out)"""
    rows = amesh_json(env, "peer", "list")
    return next((row.get("session_id") for row in rows if isinstance(row, dict) and row.get("peer_id") == peer_id),
                None) if isinstance(rows, list) else None


def check_asks(host, model, script, asks, peer_id, env, last_round, as_message=True, compaction=None, sender_inbox=None):
    """the hub comes to owe the session nothing, each ask reached the model after it was sent, was
    shown to it once and acked once with its own nonce, and the last round still carries every
    earlier one and each ask (once, where it came as a peer message; Codex between exec runs gets
    them from its hooks' pending lists). A compaction splits the history at its requests: of the
    requests before it, the compacted round's last carries what came before; of the requests
    after it, the last round's carries what came since. A host keeps old rounds through a
    compaction, so neither half looks into the other's requests"""
    # a drainer settles a record once it finds its receipt (a steered one on its next beat), so the
    # hub gets a while; anything delivered again meanwhile shows in the checks after it
    deadline = time.monotonic() + STUCK
    while True:
        rows = snapshot(env)
        row = next((row for row in rows.get("peers") or [] if row.get("peer_id") == peer_id), {})
        still_open = [a["correlation_id"] for a in rows.get("asks") or [] if a.get("open") and a.get("to_peer_id") == peer_id]
        if row.get("queued") == 0 and not still_open or time.monotonic() > deadline:
            break
        time.sleep(0.5)
    check(f"{host}: the hub owes the session nothing", row.get("queued") == 0 and not still_open,
          f"queued {row.get('queued')}, open asks {still_open}")
    requests = [entry for entry in model.requests() if isinstance(entry["body"], dict)]
    check(f"{host}: the model was handed every ask the run sent", len(script.handled) >= len(asks),
          f"{len(script.handled)} handled of {len(asks)}; the peer message or pending-list reader may not match")
    # peer asks settles what it reads: reuse the answer if another check already read it.
    if sender_inbox is None:
        sender_inbox = amesh_json(env, "peer", "asks", "--peer-id", "l2-sender")
    records = (sender_inbox.get("inbox") or []) if isinstance(sender_inbox, dict) else []
    for ask in asks:
        cid, result = ask["cid"], ask.get("result") or {}
        calls = tool_calls_for(model, cid, "amesh_ack")
        check(f"{host}: ask {ask['label']} has exactly one model ack call",
              len(calls) == 1 and calls[0][1].get("message") == f"got {ask['nonce']}", str(calls)[:400])
        acks = [record for record in records if isinstance(record, dict) and record.get("type") == "ack"
                and record.get("correlation_id") == cid]
        check(f"{host}: ask {ask['label']} has exactly one sender ack",
              len(acks) == 1 and acks[0].get("failed") is False
              and (acks[0].get("message") or acks[0].get("text")) == f"got {ask['nonce']}", str(acks)[:400])
        check(f"{host}: ask {ask['label']} closes with the ack of its own nonce",
              result.get("open") is False and result.get("reply") == f"got {ask['nonce']}"
              and result.get("closed_by") == "recipient" and result.get("to_peer_id") == peer_id,
              json.dumps(result)[:400])
        carrying = [entry for entry in requests if cid in asks_seen(entry["body"])]
        check(f"{host}: ask {ask['label']} reaches the model only after it was sent",
              bool(carrying) and carrying[0]["time"] >= ask["sent"],
              f"{len(carrying)} requests carry it")
    check(f"{host}: each ask is shown to the model once", not script.duplicates, "; ".join(script.duplicates[:6]))
    check(f"{host}: the model was offered every tool its script called", not script.problems, "; ".join(script.problems)[:600])
    if compaction is None:
        carries_history(host, requests, last_round, 1, asks, as_message)
        return
    before = [entry for entry in requests if entry["seq"] <= compaction["from_seq"]]
    after = [entry for entry in requests if entry["seq"] > compaction["to_seq"]]
    carries_history(host, before, compaction["round"], 1,
                    [ask for ask in asks if ask["sent"] <= compaction["began"]], as_message)
    carries_history(host, after, last_round, compaction["round"] + 1,
                    [ask for ask in asks if ask["sent"] > compaction["began"]], as_message)


def send_user(process, text):
    process.stdin.write((json.dumps({"type": "user", "message": {"role": "user", "content": text},
                                     "parent_tool_use_id": None}) + "\n").encode())
    process.stdin.flush()


def start_claude(name, home, env, script, peer_id, extra_tools=(), before_start=None):
    """Claude Code set up by amesh and kept open over stream-json, against a scripted model of its
    own: (model, process, events, stderr lines), or None without Claude Code"""
    claude = program("claude")
    if not claude:
        return None
    model = FakeModel(script, os.path.join(root, f"{peer_id}-model.jsonl")).start()
    env = dict(env, CLAUDE_CONFIG_DIR=os.path.join(home, ".claude"))
    code, _, err = run([exe, "setup", "claude-code", "--peer-id", peer_id], env)
    check(f"{name}: amesh setup claude-code succeeds", code == 0, err[-300:])
    env.update({"ANTHROPIC_BASE_URL": f"http://127.0.0.1:{model.port}", "ANTHROPIC_API_KEY": "sk-ant-test-not-a-real-key",
                "DISABLE_AUTOUPDATER": "1", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1"})
    # -p has no one to ask for a tool's permission, so the amesh tools a scenario's script
    # calls, the shared ones and any it names of its own, are allowed up front, and nothing else
    # a hook of the run's own beside amesh's records what each UserPromptSubmit is handed: the
    # prompt of a turn a peer message starts, or joins, is that message
    env["HOOK_CAPTURE_FILE"] = os.path.join(root, f"{peer_id}-prompts.jsonl")
    capture = {"hooks": [{"type": "command", "command": sys.executable, "args": [capture_hook]}]}
    settings = {"crossSessionInbound": "accept", "hooks": {"UserPromptSubmit": [capture], "SessionStart": [capture]}}
    if before_start:
        before_start()
    process, lines, errors = start([claude, "-p", "--input-format", "stream-json", "--output-format", "stream-json",
                                    "--verbose", "--settings", json.dumps(settings),
                                    "--allowedTools", ",".join(["mcp__amesh__amesh_whoami", "mcp__amesh__amesh_ack",
                                                                "mcp__amesh__amesh_ask"]
                                                               + [f"mcp__amesh__{tool}" for tool in extra_tools])], env)
    return model, process, Events(lines), errors


def prompts_of(peer_id):
    """the prompts UserPromptSubmit was handed in a Claude session of this run, in order"""
    try:
        with open(os.path.join(root, f"{peer_id}-prompts.jsonl"), encoding="utf-8") as f:
            return [json.loads(json.loads(line)["stdin"]).get("prompt", "") for line in f]
    except (OSError, ValueError):
        return []


def hook_inputs(peer_id, event):
    """what each run of a Claude hook for event was handed in a session of this run, in order"""
    try:
        with open(os.path.join(root, f"{peer_id}-prompts.jsonl"), encoding="utf-8") as f:
            inputs = [json.loads(json.loads(line)["stdin"]) for line in f]
    except (OSError, ValueError):
        return []
    return [given for given in inputs if given.get("hook_event_name") == event]


def last_seq(model):
    return max((entry["seq"] for entry in model.requests()), default=0)


def pending_rows(text):
    """every row of every pending-ask list in text, whatever its form"""
    return [row for listed in section_lists(PENDING, text) for row in listed if isinstance(row, dict)]


def compaction_begins(model, script):
    """marks where the model's requests stand as the host starts summarizing"""
    script.begin_compaction()
    return {"from_seq": last_seq(model), "began": time.time()}


def compaction_ends(compaction, model, script, still_open, compacted_round):
    """marks where the summary requests end, and lets the asks still open come back once"""
    script.end_compaction(still_open)
    return dict(compaction, to_seq=last_seq(model), round=compacted_round)


def is_main_request(entry):
    """Skip the pinned hosts' recognizable title and summary requests, not tool-less turns.
    An unrecognized model request remains in the window so missing tools cannot hide a turn."""
    path, body = entry["path"], entry["body"]
    if path not in ROUTES or not isinstance(body, dict):
        return False
    if offered_tools(body):
        return True
    items = conversation_items(path, body)
    if path == "/v1/chat/completions":
        side_prompts = ("You name conversations so the user can find them later",
                        "You are a context summarization assistant.")
        if any(item.get("role") == "system" and any(text.startswith(side_prompts)
                   for text in strings(item.get("content"))) for item in items if isinstance(item, dict)):
            return False
    elif path == "/v1/responses":
        side_prompts = ("You are performing a CONTEXT CHECKPOINT COMPACTION.",
                        "amesh native automatic context checkpoint")
        if any(item.get("role") == "user" and any(text.startswith(side_prompts)
                   for text in strings(item.get("content"))) for item in latest_input(path, body)
                   if isinstance(item, dict)):
            return False
    return True


def first_turn_request(model, after):
    """the first main conversation request past seq after, with or without tools"""
    return next((entry for entry in model.requests() if entry["seq"] > after and is_main_request(entry)), None)


def check_named(host, model, ask, after, before, allows_inbox=True):
    """Every reminder of the ask put off between seq after and seq before names it by its id and
    sender alone, its text left out, and each list naming asks that way carries the shared
    instruction for reading them back once (Claude renders a stop's reason twice, so a request can
    hold the same list twice); there is at least one such reminder.

    The ask's text reaches the model whole once in a window that starts before it was sent: the
    delivery may be a raw message, a pending row with text, or an inbox record, and anything after
    that delivery is a second showing. A window that opens on an ask already shown — its own
    message earlier, a list that names it alone — allows no further full text at all. A row that
    carries the text is the delivery, not a reminder; a row that names it by id and sender alone is
    a reminder of an ask the model was shown before. Pi renders no inbox section, so there an inbox
    record cannot be the delivery (allows_inbox=False)."""
    exact = {"correlation_id": ask["cid"], "from_peer": "l2-sender"}
    requests = [entry for entry in model.requests()
                if entry["path"] in ROUTES and isinstance(entry["body"], dict)]

    def named_rows(text):
        """the rows that name the ask by id and sender alone: a reminder, not a delivery"""
        return [row for row in pending_rows(text)
                if row.get("correlation_id") == ask["cid"] and set(row) == {"correlation_id", "from_peer"}]

    delivered = any(full_text_forms(text, ask["cid"]) or named_rows(text)
                    for text in ("\n".join(strings(latest_input(entry["path"], entry["body"])))
                                 for entry in requests if entry["seq"] <= after))
    reminders, wrong = [], []
    for entry in requests:
        if not (after < entry["seq"] <= before):
            continue
        text = "\n".join(strings(latest_input(entry["path"], entry["body"])))
        forms = full_text_forms(text, ask["cid"])
        rows = named_rows(text)
        if rows and forms:
            wrong.append((entry["seq"], f"a list names it alone and {forms} hands the text over too"))
        elif len(forms) > 1:
            wrong.append((entry["seq"], f"{len(forms)} renderings of its text in one input ({forms})"))
        elif forms:
            if delivered or (not allows_inbox and forms[0] == "inbox"):
                wrong.append((entry["seq"], f"its text handed over again as {forms[0]}"))
            else:
                delivered = True
        if rows:
            # a list that names it alone is a reminder of an ask the model was shown before
            delivered = True
            reminders.append(entry["seq"])
            naming = sum(1 for listed in section_lists(PENDING, text)
                         if any(set(row) == {"correlation_id", "from_peer"} for row in listed if isinstance(row, dict)))
            if not (all(row == exact for row in rows) and text.count(READ_BACK) == naming):
                wrong.append((entry["seq"], rows[:2], text.count(READ_BACK), naming))
    check(f"{host}: every reminder of the ask put off names it by id and sender alone, with one reading instruction a list",
          bool(reminders) and not wrong, f"reminders {reminders}; wrong {json.dumps(wrong)[:400]}")


def check_handed_back(host, model, script, ask, start, allows_inbox=True):
    """The first turn request after a hub restart hands the ask back once, whole, as a pending row
    or as an inbox record, and never as a raw message; the one text it carries is the ask's own, the
    script saw that one showing as the restore, and nothing else carries it in that input"""
    entry = first_turn_request(model, start)
    latest = "\n".join(strings(latest_input(entry["path"], entry["body"]))) if entry else ""
    whole = [(form, body) for kind, cid, body, form in peer_messages(latest)
             if kind == "ask" and cid == ask["cid"] and body
             and (allows_inbox or form != "inbox")]
    raw = [cid for cid, _, form in peer_asks(latest) if form == "message" and cid == ask["cid"]]
    # a reminder that names it alone beside the one showing would hand it over twice as well
    named = [row for row in pending_rows(latest)
             if row.get("correlation_id") == ask["cid"] and set(row) == {"correlation_id", "from_peer"}]
    check(f"{host}: the first turn request after the restart hands the open ask whole once more, "
          f"as a list row or an inbox record",
          entry is not None and len(whole) == 1 and whole[0][1] == ask["nonce"] and not raw
          and not named and script.restored == [ask["cid"]],
          f"whole as {[(form, body[:24]) for form, body in whole]}; own messages {len(raw)}; "
          f"named alone {len(named)}; restored {script.restored}")
    return entry


def check_restored(host, model, script, ask, peer_id, compaction):
    """after a compaction the session's first turn request hands the open ask back once, in a
    pending list, whole and marked as restored, keeps no ask's own message twice, and carries the
    mesh's rules again: the summary left all of that out"""
    entry = first_turn_request(model, compaction["to_seq"])
    body = entry["body"] if entry else {}
    latest = "\n".join(strings(latest_input(entry["path"], body))) if entry else ""
    rows = [row for row in pending_rows(latest) if row.get("correlation_id") == ask["cid"] and "text" in row]
    check(f"{host}: the host summarizes its history through the model", script.summaries >= 1)
    check(f"{host}: the first turn request after the compaction hands the open ask back once, whole and marked restored",
          len(rows) == 1 and str(rows[0].get("text", "")).strip() == ask["nonce"]
          and "context restored" in str(rows[0].get("status", "")) and script.restored == [ask["cid"]],
          f"rows {json.dumps(rows)[:300]}; restored {script.restored}")
    kept = {cid: times for cid, times in asks_in(body).items() if times > 1}
    check(f"{host}: the first turn request after the compaction keeps no ask's own message twice", not kept, str(kept))
    check(f"{host}: the first turn request after the compaction carries the mesh's rules again",
          f"you are {peer_id} in circle" in "\n".join(strings(body)), latest[-400:])


def quit_claude(process):
    """ends a stream-json session the way its user does, by closing its input, before anything
    harder"""
    process.stdin.close()
    try:
        process.wait(timeout=STUCK)
    except subprocess.TimeoutExpired:
        pass
    end(process)


def claude_session():
    """eight rounds in one Claude Code session over stream-json: whoami after loading the tool
    through ToolSearch, one ask while Claude is idle, one while a closing text is held, one while
    a tool call is held, and one the model puts off to the next round, which the Stop hook's
    reminder names without its text; then a ninth that is interrupted and a tenth the API refuses"""
    home, env = profile_env("claude")
    script = Script(whoami_rounds={1, 6}, holds={4, 6, 9})
    host = start_claude("claude", home, env, script, "l2-claude")
    if not host:
        return
    model, process, events, errors = host
    result = lambda event: event.get("type") == "result"
    asks, unfinished, compaction = [], [], None

    def acked_at(ask):
        """waits for the hub to close the ask, then returns where the model's ack of it is"""
        await_ack(env, ask)
        return events.wait(lambda event: event.get("type") == "assistant" and "amesh_ack" in json.dumps(event)
                           and ask["cid"] in json.dumps(event))

    for number in range(1, 9):
        sent_at = events.drain()
        send_user(process, f"round {number}")
        busy = None
        hold = script.holds.get(number)
        if hold:
            holding, release = hold
            held = holding.wait(STUCK)
            check(f"claude: round {number}'s model call is held open", held)
            if held:
                busy = dict(send_ask(env, "l2-claude", f"busy-{number}"), label=f"busy in round {number}")
                asks.append(busy)
                hand_over(env, "l2-claude")
            release.set()
        end_at = events.wait(result, after=sent_at)
        if end_at is None:
            unfinished.append(number)
            break
        if not any(event.get("type") == "assistant" and closes(number, json.dumps(event))
                   for event in events.seen[sent_at:end_at + 1]):
            unfinished.append(number)
        if number == 1:
            check("claude: the sender registers in the session's circle", register_sender(env).get("ok") is True)
        if number == 2:
            idle = dict(send_ask(env, "l2-claude", "idle"), label="while Claude is idle")
            asks.append(idle)
            at = acked_at(idle)
            check("claude: an ask to an idle session is acked in a turn of its own",
                  at is not None and at > end_at and events.wait(result, after=at) is not None)
        if number == 7:
            # the seq is taken before the ask goes out: the host may run its turn, reminder and
            # all, before the sending command returns
            after = last_seq(model)
            deferred = dict(send_ask(env, "l2-claude", "defer"), label="put off to the next round", after=after)
            asks.append(deferred)
            started_at = events.wait(lambda event: event.get("type") == "assistant"
                                     and deferred["cid"] in json.dumps(event), after=end_at)
            ended_at = events.wait(result, after=started_at) if started_at is not None else None
            look = amesh_json(env, "peer", "wait", deferred["cid"], "--timeout-seconds", "0")
            check("claude: an ask the model puts off ends its turn open", ended_at is not None and look.get("open") is True,
                  json.dumps(look)[:300])
            # the user compacts while the ask is still open, and the summary drops it
            compaction = compaction_begins(model, script)
            compact_at = events.drain()
            send_user(process, "/compact")
            boundary = events.wait(lambda event: event.get("type") == "system"
                                   and event.get("subtype") == "compact_boundary", after=compact_at)
            done = events.wait(result, after=boundary) if boundary is not None else None
            compaction = compaction_ends(compaction, model, script, [deferred["cid"]], 7)
            check("claude: /compact compacts the session and ends its command", boundary is not None and done is not None,
                  str([(event.get("type"), event.get("subtype")) for event in events.seen[compact_at:]][:12]))
        if busy:
            at = acked_at(busy)
            if number in script.whoami_rounds:
                # a message that comes while a tool runs joins the turn after the tool's result
                check(f"claude: the ask sent while round {number}'s tool call was held is acked in that turn",
                      at is not None and sent_at < at < end_at)
            else:
                check(f"claude: the ask sent while round {number}'s closing text was held is acked before the next round",
                      at is not None and at > sent_at and events.wait(result, after=at) is not None)
    check("claude: all eight rounds end with the scripted reply", not unfinished,
          f"rounds {unfinished}; last events {[event.get('type') for event in events.seen[-12:]]}; stderr {b''.join(errors)[-300:]}")
    sessions = {event.get("session_id") for event in events.seen if result(event)}
    check("claude: every turn stays in one session", len(sessions) == 1, str(sessions))
    check("claude: whoami answers with the session's peer id", sum("l2-claude" in output for output in script.outputs) >= 2,
          str(script.outputs[:3])[:400])
    for ask in asks:
        if "result" not in ask:
            await_ack(env, ask)
    if compaction is not None:
        deferred = next(ask for ask in asks if ask["label"] == "put off to the next round")
        check_named("claude", model, deferred, deferred["after"], compaction["from_seq"])
        starts = [given for given in hook_inputs("l2-claude", "SessionStart") if given.get("source") == "compact"]
        check("claude: the compaction runs SessionStart with source compact in the session's own id",
              len(starts) == 1 and starts[0].get("session_id") in sessions,
              f"{[(given.get('source'), given.get('session_id')) for given in hook_inputs('l2-claude', 'SessionStart')]}; sessions {sessions}")
        check_restored("claude", model, script, deferred, "l2-claude", compaction)
    prompts = prompts_of("l2-claude")
    unprompted = [ask["label"] for ask in asks if not any(f'correlation-id="{ask["cid"]}"' in prompt for prompt in prompts)]
    check("claude: each ask reached the model as the prompt of a UserPromptSubmit", not unprompted,
          f"{unprompted}; prompts {[prompt[:60] for prompt in prompts]}")
    check_asks("claude", model, script, asks, "l2-claude", env, 8, compaction=compaction)
    # an interrupted turn runs no Stop hook: its end reaches the hub from what Claude keeps of the
    # session, a file of its own whose form no one promises
    holding, release = script.holds[9]
    send_user(process, "round 9")
    held = holding.wait(STUCK)
    process.stdin.write((json.dumps({"type": "control_request", "request_id": "interrupt",
                                     "request": {"subtype": "interrupt"}}) + "\n").encode())
    process.stdin.flush()

    def activity_until(reached):
        deadline, activity = time.monotonic() + STUCK, {}
        while not reached(activity) and time.monotonic() < deadline:
            time.sleep(0.5)
            activity = next((row.get("activity") or {} for row in snapshot(env).get("roster") or []
                             if row.get("peer_id") == "l2-claude"), {})
        return activity

    activity = activity_until(lambda activity: activity.get("state") == "idle")
    release.set()
    check("claude: an interrupted turn ends for the hub as well", held and activity.get("state") == "idle",
          json.dumps(activity))
    # an account without credit runs StopFailure instead and leaves that same file at idle: the hub
    # shows a wait with Claude's words for it, and still does once the drainer has reported again.
    # Claude repeats a call whose login is refused for minutes in this mode, and this one not at all
    script.failure = Failure(400, {"type": "error", "error": {
        "type": "invalid_request_error", "message": "Your credit balance is too low to access the Anthropic API."}})
    send_user(process, "round 10")
    first = activity_until(lambda activity: activity.get("state") == "wait")
    later = activity_until(lambda activity: activity.get("observed_at", 0) > first.get("observed_at", 0))
    check("claude: a turn that an account without credit ends leaves the session waiting, with the reason",
          later.get("state") == "wait" and later.get("source") == "claude-code-failure" and bool(later.get("reason")),
          json.dumps([first, later]))
    quit_claude(process)
    model.stop()
    stop_hub(env)


class ClaudeLifecycleScript(Script):
    """replies that report a large context, and the context-length error that makes the host
    auto-compact inside a turn: the threshold the environment variables arm fires between turns
    (measured: the boundary lands before the next turn's first model call, never inside a tool
    loop), so the turn that crosses the limit answers with the prompt_too_long error instead and
    the host's own recovery compacts it mid-turn; both paths report trigger "auto" """

    def __init__(self):
        super().__init__(whoami_rounds={2})
        self.model = None
        self.ack_from = None
        self.usage = {"input_tokens": 5000, "output_tokens": 5}
        self.fail_once = False
        self.still_open = []
        self.marks = {}
        self.call_lock = threading.Lock()

    def forget(self, cid):
        """a cleared session starts the tool state over: the deferred asks and pending steps of
        the old one are gone and the host's tools sit behind ToolSearch again, while what the
        model was handed stays recorded, so an ask that should not come back is caught if it
        does"""
        with self.lock:
            self.deferred = [(held, text) for held, text in self.deferred if held != cid]
            self.steps = [step for step in self.steps
                          if not (isinstance(step[1], dict) and step[1].get("correlation_id") == cid)]
            self.searched = set()

    def __call__(self, path, body):
        # one call at a time: the fail marker, the window marks and the compacting flag belong
        # to whichever request sees them, and a second request in flight must not race them
        with self.call_lock:
            latest = latest_input(path, body)
            if self.fail_once and tool_outputs(path, latest):
                self.fail_once = False
                self.begin_compaction()
                self.marks["from_seq"] = last_seq(self.model)
                return Failure(400, {"type": "error", "error": {"type": "prompt_too_long",
                                                                "message": "prompt is too long: 100000 tokens > 100 maximum"}})
            if self.compacting:
                if "Respond with TEXT ONLY" in "\n".join(strings(latest)):
                    self.summaries += 1
                    self.marks["to_seq"] = last_seq(self.model)
                    return Text("summary: the session went through numbered rounds")
                self.end_compaction(self.still_open)
            text = "\n".join(strings(latest))
            numbers = [n for n in map(int, re.findall(r"\bround (\d+)\b", text)) if n not in self.rounds]
            stash = self.deferred if (numbers and self.ack_from and max(numbers) < self.ack_from) else None
            if stash is not None:
                self.deferred = []
            try:
                reply = super().__call__(path, body)
            finally:
                if stash is not None:
                    self.deferred = stash + self.deferred
            if isinstance(reply, (Text, Tool)) and getattr(reply, "usage", None) is None:
                reply.usage = self.usage
            return reply


def claude_lifecycle_session():
    """WP1 (Claude Code): an automatic compaction, /clear, and two asks open at once. The
    automatic compaction lands inside the turn that overflowed (the threshold the window and
    percentage arm fires at the next turn's start, so the overflowing turn answers with the
    context-length error the host recovers from). A /clear moves Claude Code to a new session
    id, and the hub then retires an ask still open under the replaced name instead of handing
    it back: measured behavior, asserted as such"""
    home, env = profile_env("claude-life")
    script = ClaudeLifecycleScript()
    script.ack_from = 3
    env.update({"CLAUDE_CODE_AUTO_COMPACT_WINDOW": "100000", "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE": "50"})
    host = start_claude("claude-life", home, env, script, "l2-life")
    if not host:
        return
    model, process, events, errors = host
    script.model = model
    result = lambda event: event.get("type") == "result"
    asks, unfinished, sessions = [], [], {}

    def turn(prompt, number, note=None):
        """one round: its turn must end with the scripted closing text"""
        sent_at = events.drain()
        send_user(process, prompt)
        end_at = events.wait(result, after=sent_at)
        closed = end_at is not None and any(
            event.get("type") == "assistant" and closes(number, json.dumps(event))
            for event in events.seen[sent_at:end_at + 1])
        if note and end_at is not None:
            print(f"  claude-life: {note}")
        if not closed:
            unfinished.append(number)
        return end_at

    def inject(label, nonce_text):
        """an ask to the idle session: its own turn takes it and defers it, leaving it open"""
        at = events.drain()
        ask = dict(send_ask(env, "l2-life", nonce_text), label=label)
        events.wait(result, after=at)
        return ask

    try:
        first_end = turn("round 1", 1)
        # the session the compaction must keep: the hub's and the stream's own, before any of it
        sessions["before"] = session_of(env, "l2-life")
        sessions["stream"] = events.seen[first_end].get("session_id") if first_end is not None else None
        check("claude-life: the sender registers in the session's circle", register_sender(env).get("ok") is True)
        asks.append(inject("put off before the compaction", "defer A"))
        b_before = last_seq(model)
        asks.append(inject("put off beside the first", "defer B"))
        # the turn that crosses the limit: its tool loop answers with the error the host recovers
        # from, and the recovery compacts while both asks are open and already shown
        looks = {ask["cid"]: amesh_json(env, "peer", "wait", ask["cid"], "--timeout-seconds", "0") for ask in asks[:2]}
        check("claude-life: both asks are shown and still open when the compacting round starts",
              all(ask["cid"] in script.handled for ask in asks[:2]) and all(look.get("open") is True for look in looks.values()),
              json.dumps({cid: look.get("open") for cid, look in looks.items()})[:300])
        script.fail_once = True
        script.still_open = [ask["cid"] for ask in asks[:2]]
        boundary_at = events.drain()
        end_at = turn("round 2", 2, "the compacting round ran")
        boundary = next((event for event in events.seen[boundary_at:]
                         if event.get("type") == "system" and event.get("subtype") == "compact_boundary"), None)
        compaction = dict(script.marks, began=time.time(), round=2)
        check("claude-life: the auto compaction fires inside the turn with trigger auto",
              boundary is not None and boundary.get("compact_metadata", {}).get("trigger") == "auto",
              str([(event.get("type"), event.get("subtype")) for event in events.seen[boundary_at:]][:12]))
        starts = [given for given in hook_inputs("l2-life", "SessionStart") if given.get("source") == "compact"]
        boundary_session = str(boundary.get("session_id", "")) if boundary else None
        round2_session = events.seen[end_at].get("session_id") if end_at is not None else None
        check("claude-life: the auto compaction keeps the session it started in, hook, boundary and round alike",
              bool(sessions["before"]) and sessions["before"] == sessions["stream"] and len(starts) == 1
              and str(starts[0].get("session_id")) == sessions["before"] and boundary_session == sessions["before"]
              and round2_session == sessions["before"],
              f"hub {sessions['before']}; stream {sessions['stream']}; boundary {boundary_session}; "
              f"round 2 {round2_session}; starts {[(g.get('source'), str(g.get('session_id'))[:16]) for g in starts]}")
        check("claude-life: the hub still holds the same session after the compaction",
              session_of(env, "l2-life") == sessions["before"], str(session_of(env, "l2-life")))
        turn("round 3", 3)
        turn("round 4", 4)
        asks.append(inject("put off before the clear", "defer C"))
        deferred_c = asks[-1]
        # the precondition the rest of the clear checks lean on: shown whole, still unfinished
        look = amesh_json(env, "peer", "wait", deferred_c["cid"], "--timeout-seconds", "0")
        check("claude-life: the ask the clear retires is shown and still open",
              deferred_c["cid"] in script.handled and look.get("open") is True, json.dumps(look)[:300])
        # the user clears the session while the ask is open
        clear_at = events.drain()
        clear_seq = last_seq(model)
        send_user(process, "/clear")
        deadline = time.monotonic() + STUCK
        while time.monotonic() < deadline:
            clears = [given for given in hook_inputs("l2-life", "SessionStart") if given.get("source") == "clear"]
            if clears and session_of(env, "l2-life") == clears[0].get("session_id"):
                break
            time.sleep(0.5)
        clears = [given for given in hook_inputs("l2-life", "SessionStart") if given.get("source") == "clear"]
        sessions["after"] = clears[0].get("session_id") if clears else None
        check("claude-life: the clear runs SessionStart with source clear once, in a session of its own",
              len(clears) == 1 and bool(sessions.get("before"))
              and sessions.get("after") not in (None, sessions.get("before")),
              f"{[(g.get('source'), str(g.get('session_id'))[:16]) for g in hook_inputs('l2-life', 'SessionStart')]}")
        check("claude-life: the hub holds the new session for the peer",
              sessions.get("after") is not None and session_of(env, "l2-life") == sessions.get("after"),
              str(session_of(env, "l2-life")))
        script.forget(deferred_c["cid"])
        # a drainer must be running for the new session: an ask to the idle session is taken,
        # acked and closed with no user input at all — anything less is a delivery defect
        at = events.drain()
        asks.append(dict(send_ask(env, "l2-life", "fresh after the clear"), label="after the clear"))
        fresh = asks[-1]
        acked = events.wait(lambda event: event.get("type") == "assistant" and "amesh_ack" in json.dumps(event)
                            and fresh["cid"] in json.dumps(event), after=at)
        fresh_end = events.wait(result, after=acked) if acked is not None else None
        look = amesh_json(env, "peer", "wait", fresh["cid"], "--timeout-seconds", "0") if acked is not None else {}
        carried = any(fresh["nonce"] in "\n".join(strings(entry["body"]))
                      for entry in model.requests() if isinstance(entry["body"], dict))
        idle_ok = (acked is not None and fresh_end is not None and look.get("open") is False
                   and look.get("closed_by") == "recipient" and look.get("reply") == f"got {fresh['nonce']}"
                   and carried)
        detail = ""
        if not idle_ok:
            drainers = os.path.join(home, ".amesh", "drainers")
            locks = sorted(os.listdir(drainers)) if os.path.isdir(drainers) else []
            log = ""
            try:
                with open(os.path.join(home, ".amesh", "hook-ws-l2-life.log"), encoding="utf-8", errors="replace") as f:
                    log = f.read()[-400:]
            except OSError:
                pass
            row = next((row for row in (snapshot(env).get("peers") or []) if row.get("peer_id") == "l2-life"), {})
            detail = f"drainer files {locks}; ws log {log!r}; hub queued {row.get('queued')}; {json.dumps(look)[:200]}"
        check("claude-life: an ask after the clear is taken, acked and closed while the session stays idle",
              idle_ok, detail)
        if idle_ok:
            turn("round 5", 5)
            turn("round 6", 6)
        for ask in asks:
            await_ack(env, ask)
        # the asker's own record of the retired ask: exactly one failed ack
        sender = amesh_json(env, "peer", "asks", "--peer-id", "l2-sender")
        acked = [record for record in (sender.get("inbox") or []) if isinstance(record, dict)
                 and record.get("type") == "ack" and record.get("correlation_id") == deferred_c["cid"]]
        check("claude-life: the asker's inbox holds one failed ack for the retired ask",
              len(acked) == 1 and acked[0].get("failed") is True
              and "session was replaced" in str(acked[0].get("text") or acked[0].get("message") or ""),
              json.dumps(acked)[:300])
        deadline = time.monotonic() + STUCK
        while True:
            rows = snapshot(env)
            row = next((row for row in rows.get("peers") or [] if row.get("peer_id") == "l2-life"), {})
            still_open = [a["correlation_id"] for a in rows.get("asks") or []
                          if a.get("open") and a.get("to_peer_id") == "l2-life"]
            if row.get("queued") == 0 and not still_open or time.monotonic() > deadline:
                break
            time.sleep(0.5)
        check("claude-life: the hub owes the session nothing", row.get("queued") == 0 and not still_open,
              f"queued {row.get('queued')}, open asks {still_open}")
    finally:
        quit_claude(process)
        model.stop()
        stop_hub(env)

    check("claude-life: every round ends with the scripted reply", not unfinished,
          f"rounds {unfinished}; last events {[event.get('type') for event in events.seen[-12:]]}; stderr {b''.join(errors)[-300:]}")
    check("claude-life: whoami answers with the session's peer id", sum("l2-life" in output for output in script.outputs) >= 1,
          str(script.outputs[:3])[:400])

    requests = [entry for entry in model.requests() if isinstance(entry["body"], dict)]
    deferred_a, deferred_b = asks[0], asks[1]

    # one auto compaction, mid-turn, with both asks open and shown
    check("claude-life: the compaction was summarized through the model", script.summaries >= 1, str(script.summaries))
    entry = first_turn_request(model, compaction["to_seq"])
    body = entry["body"] if entry else {}
    latest = "\n".join(strings(latest_input(entry["path"], body))) if entry else ""
    for ask in (deferred_a, deferred_b):
        rows = [row for row in pending_rows(latest) if row.get("correlation_id") == ask["cid"] and "text" in row]
        check(f"claude-life: the compaction hands {ask['label']} back once, whole and marked restored",
              len(rows) == 1 and str(rows[0].get("text", "")).strip() == ask["nonce"]
              and "context restored" in str(rows[0].get("status", "")),
              f"rows {json.dumps(rows)[:300]}")
    kept = {cid: times for cid, times in asks_in(body).items() if times > 1}
    check("claude-life: the compaction keeps no ask's own message twice", not kept, str(kept))
    check("claude-life: the compaction carries the mesh's rules again",
          f"you are l2-life in circle" in "\n".join(strings(body)), latest[-300:])
    check("claude-life: the compaction restored each open ask exactly once",
          sorted(script.restored) == sorted([deferred_a["cid"], deferred_b["cid"]]),
          f"restored {script.restored}")

    # reminders while both asks are open name both by id and sender alone: every row equals
    # that ask's two keys with the sender's own name, both asks are named somewhere, one list
    # holds both, and each request's lists carrying such rows match its reading instructions
    both = (deferred_a, deferred_b)
    exact = {ask["cid"]: {"correlation_id": ask["cid"], "from_peer": "l2-sender"} for ask in both}
    named = {ask["cid"]: 0 for ask in both}
    reminders, wrong, together = [], [], 0
    for req in requests:
        if not (b_before < req["seq"] <= compaction["from_seq"]) or req["path"] not in ROUTES:
            continue
        text = "\n".join(strings(latest_input(req["path"], req["body"])))
        rows = [row for row in pending_rows(text) if row.get("correlation_id") in exact]
        if not rows:
            continue
        reminders.append(req["seq"])
        for row in rows:
            named[row["correlation_id"]] += 1
        naming = sum(1 for rows in section_lists(PENDING, text)
                     if any(row == exact[row.get("correlation_id")] for row in rows
                            if row.get("correlation_id") in exact))
        named_whole = [ask["label"] for ask in both
                       if any(row.get("correlation_id") == ask["cid"] for row in rows) and ask["nonce"] in text]
        if not (all(row == exact[row.get("correlation_id")] for row in rows)
                and not named_whole and text.count(READ_BACK) == naming):
            wrong.append((req["seq"], rows[:2], named_whole, text.count(READ_BACK), naming))
        together += sum(1 for rows in section_lists(PENDING, text)
                        if {deferred_a["cid"], deferred_b["cid"]}
                        <= {row.get("correlation_id") for row in rows if isinstance(row, dict)})
    check("claude-life: every reminder while both asks are open names both by id and sender alone, with one reading instruction a list",
          bool(reminders) and not wrong and all(count >= 1 for count in named.values()) and together >= 1,
          f"reminders {reminders}; named {named}; together {together}; wrong {json.dumps(wrong)[:400]}")

    # a clear moves Claude Code to a session of its own, and the hub then retires the open ask
    # under the replaced name instead of handing it back: no request after the clear carries it,
    # and it ends closed by the hub, never re-shown and never acked twice
    leaked = [req["seq"] for req in requests if req["seq"] > clear_seq
              and deferred_c["cid"] in "\n".join(strings(req["body"]))
              or req["seq"] > clear_seq and deferred_c["nonce"] in "\n".join(strings(req["body"]))]
    check("claude-life: no request after the clear carries the retired ask at all",
          not leaked, f"seq {leaked}")
    entry = first_turn_request(model, clear_seq)
    body = entry["body"] if entry else {}
    check("claude-life: the cleared session's first turn drops the rounds before the clear",
          "round 4" not in "\n".join(strings(body)),
          "\n".join(strings(body))[-300:] if entry else "no request past the clear")

    for ask in asks:
        cid, res = ask["cid"], ask.get("result") or {}
        if ask is deferred_c:
            check(f"claude-life: ask {ask['label']} ends closed by the hub as failed, under the replaced session name",
                  res.get("open") is False and res.get("closed_by") == "hub" and res.get("failed") is True
                  and "replaced under the same name" in str(res.get("reply")),
                  json.dumps(res)[:400])
        else:
            check(f"claude-life: ask {ask['label']} closes with the ack of its own nonce",
                  res.get("open") is False and res.get("reply") == f"got {ask['nonce']}"
                  and res.get("closed_by") == "recipient" and res.get("to_peer_id") == "l2-life",
                  json.dumps(res)[:400])
        carrying = [req for req in requests if cid in asks_seen(req["body"])]
        check(f"claude-life: ask {ask['label']} reaches the model only after it was sent",
              bool(carrying) and carrying[0]["time"] >= ask["sent"], f"{len(carrying)} requests carry it")
    check("claude-life: each ask is shown to the model once", not script.duplicates, "; ".join(script.duplicates[:6]))
    check("claude-life: the model was offered every tool its script called", not script.problems, "; ".join(script.problems)[:600])




def codex_session():
    """six rounds of one Codex thread on a real App Server, one `codex exec --remote` per round:
    whoami through the namespace Codex keeps MCP tools in, one ask sent between runs (it lands
    while the thread lingers loaded, or the next run's hooks list it) and one while a closing
    text is held"""
    codex = program("codex")
    if not codex:
        return
    home, env = profile_env("codex")
    script = Script(whoami_rounds={1}, holds={4})
    model = FakeModel(script, os.path.join(root, "codex-model.jsonl")).start()
    codex_home = os.path.join(root, "cx")
    os.makedirs(codex_home)
    env["CODEX_HOME"] = codex_home
    env["STUB_API_KEY"] = "not-a-real-key"
    with open(os.path.join(codex_home, "config.toml"), "w", encoding="utf-8") as f:
        f.write('model = "stub-model"\nmodel_provider = "stub"\n\n[model_providers.stub]\nname = "stub"\n'
                f'base_url = "http://127.0.0.1:{model.port}/v1"\nenv_key = "STUB_API_KEY"\nwire_api = "responses"\n'
                'requires_openai_auth = false\nsupports_websockets = false\n')
    code, _, err = run([exe, "setup", "codex", "--peer-id", "l2-codex"], env)
    check("codex: amesh setup succeeds", code == 0, err[-300:])
    config_path = os.path.join(codex_home, "config.toml")
    with open(config_path, encoding="utf-8") as f:
        config = f.read()
    section = "[mcp_servers.amesh]\n"
    assert section in config
    # The first exec round needs the host to await MCP startup before sampling.
    with open(config_path, "w", encoding="utf-8") as f:
        f.write(config.replace(section, section + "required = true\n", 1))
    # exec has no one to approve an MCP call and cancels it
    let_codex_call(codex_home, ("amesh_whoami", "amesh_ack", "amesh_ask"))
    server, _, server_errors = start([codex, "--disable", "plugins", "app-server", "--listen", "unix://"], env)
    socket_path = os.path.join(codex_home, "app-server-control", "app-server-control.sock")
    deadline = time.monotonic() + STUCK
    while time.monotonic() < deadline and not os.path.exists(socket_path) and server.poll() is None:
        time.sleep(0.2)
    check("codex: the App Server listens on its control socket", os.path.exists(socket_path),
          f"exit {server.poll()}, stderr {b''.join(server_errors)[-300:]}")
    thread, asks, unfinished, outputs = None, [], [], {}

    def exec_round(number):
        argv = [codex, "exec", "--remote", "unix://", "--json"] + (["resume", thread] if thread else []) + [f"round {number}"]
        process = subprocess.Popen(argv, env=env, cwd=work, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, start_new_session=not windows)
        started.append(process)
        return process

    for number in range(1, 7):
        # the thread stays loaded a while after a run, an ask can start a turn on it meanwhile, and
        # exec will not start a turn beside that one: a user runs it again
        for _ in range(20):
            process = exec_round(number)
            hold = script.holds.get(number)
            if hold:
                holding, release = hold
                if holding.wait(STUCK):
                    asks.append(dict(send_ask(env, "l2-codex", "busy"), label=f"busy in round {number}"))
                    hand_over(env, "l2-codex")
                release.set()
            try:
                out, err = process.communicate(timeout=STUCK)
            except subprocess.TimeoutExpired:
                end(process)
                out, err = process.communicate()
            out, err = out.decode(errors="replace"), err.decode(errors="replace")
            if "already has an active turn" not in err:
                break
            print(f"     codex: round {number} met a turn amesh started; running it again", flush=True)
            time.sleep(0.5)
        outputs[number] = out
        events = [json.loads(line) for line in out.splitlines() if line.startswith("{")]
        thread = thread or next((event.get("thread_id") for event in events if event.get("thread_id")), None)
        if process.returncode != 0 or not closes(number, out):
            unfinished.append((number, process.returncode, err[-300:]))
            break
        if number == 1:
            check("codex: the sender registers in the session's circle", register_sender(env).get("ok") is True)
        if number == 2:
            asks.append(dict(send_ask(env, "l2-codex", "between"), label="between runs"))
            await_ack(env, asks[-1], seconds=10)
        if number == 3:
            await_ack(env, asks[0])
            check("codex: the ask sent between runs is acked by the end of the next run",
                  (asks[0].get("result") or {}).get("open") is False, json.dumps(asks[0].get("result"))[:300])
        if hold and asks:
            check("codex: the ask sent while busy is acked inside the same run",
                  "amesh_ack" in out and asks[-1]["cid"] in out, out[-600:])
    check("codex: all six rounds end with the scripted reply", not unfinished,
          f"{unfinished}; server stderr {b''.join(server_errors)[-300:]}")
    for ask in asks:
        await_ack(env, ask)
    check("codex: whoami answers with the session's peer id", any("l2-codex" in output for output in script.outputs),
          str(script.outputs[:3])[:400])
    check_asks("codex", model, script, asks, "l2-codex", env, 6, as_message=False)
    end(server)
    model.stop()
    stop_hub(env)


class AppClient:
    """a client of Codex's App Server the way the TUI is one: JSON-RPC over the control socket's
    WebSocket, reached through `codex app-server proxy`, which relays its stdio to the socket, so
    the run needs no AF_UNIX of its own. Holding the connection holds the thread loaded between
    turns, which is what lets amesh start a turn on it"""

    def __init__(self, codex, env, socket_path, log_path=None):
        self.log_path = log_path
        self.process = subprocess.Popen([codex, "app-server", "proxy", "--sock", socket_path], env=env, cwd=work,
                                        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                        start_new_session=not windows)
        started.append(self.process)
        self.lock = threading.Lock()
        self.messages = queue.Queue()
        self.seen = []
        self.next_id = 0
        key = base64.b64encode(os.urandom(16)).decode()
        self.write(f"GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                   f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n".encode())
        head = b""
        while not head.endswith(b"\r\n\r\n"):
            byte = self.process.stdout.read(1)
            if not byte:
                raise OSError(f"the proxy closed before the upgrade: {head!r} {self.process.stderr.read()[-300:]!r}")
            head += byte
        if b" 101 " not in head.split(b"\r\n", 1)[0]:
            raise OSError(f"the App Server refused the upgrade: {head!r}")
        threading.Thread(target=self.read_frames, daemon=True).start()

    def write(self, data):
        with self.lock:
            self.process.stdin.write(data)
            self.process.stdin.flush()

    def frame(self, opcode, payload):
        """a client frame: final, masked, as RFC 6455 has a client send it"""
        mask = os.urandom(4)
        n = len(payload)
        size = bytes([0x80 | n]) if n < 126 else bytes([0x80 | 126]) + n.to_bytes(2, "big") if n < 65536 \
            else bytes([0x80 | 127]) + n.to_bytes(8, "big")
        self.write(bytes([0x80 | opcode]) + size + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))

    def read_frames(self):
        read, partial = self.process.stdout.read, b""
        while True:
            head = read(2)
            if len(head) < 2:
                return
            n = head[1] & 0x7F
            if n == 126:
                n = int.from_bytes(read(2), "big")
            elif n == 127:
                n = int.from_bytes(read(8), "big")
            payload = read(n)
            opcode = head[0] & 0x0F
            if opcode == 0x9:
                self.frame(0xA, payload)
            elif opcode == 0x8:
                return
            elif opcode in (0x0, 0x1):
                partial += payload
                if head[0] & 0x80:
                    self.messages.put(json.loads(partial))
                    partial = b""

    def send(self, message):
        self.frame(0x1, json.dumps(message).encode())

    def take(self, seconds):
        """the next message from the server, kept in seen; a request from the server is refused"""
        try:
            message = self.messages.get(timeout=seconds)
        except queue.Empty:
            return None
        self.seen.append(message)
        if self.log_path:
            # every server message, hooks' own events among them, kept beside the model's record
            with open(self.log_path, "a", encoding="utf-8") as f:
                f.write(json.dumps(message, ensure_ascii=False) + "\n")
        if message.get("method") == "hook/completed":
            # one line a hook run, so a CI log says what each hook did without its artifacts
            run = (message.get("params") or {}).get("run") or {}
            entries = run.get("entries") or []
            said = [entry.get("kind") for entry in entries]
            trouble = [str(entry.get("text"))[:200] for entry in entries if entry.get("kind") not in ("context", "feedback")]
            print(f"     hook {run.get('eventName')} {run.get('status')} {run.get('durationMs')}ms {said}"
                  + (f" {run.get('statusMessage')}" if run.get("statusMessage") else "") + (f" {trouble}" if trouble else ""),
                  flush=True)
        if "method" in message and "id" in message:
            self.send({"id": message["id"], "error": {"code": -32601, "message": "this client approves nothing"}})
        return message

    def request(self, method, params):
        self.next_id += 1
        self.send({"id": self.next_id, "method": method, "params": params})
        deadline = time.monotonic() + STUCK
        while time.monotonic() < deadline:
            message = self.take(min(0.5, deadline - time.monotonic()))
            if message and message.get("id") == self.next_id and "method" not in message:
                return message
        return {"error": f"no answer to {method}"}

    def wait(self, done, after=0):
        """the index in seen of the first message at or past after that satisfies done, or None"""
        index, deadline = after, time.monotonic() + STUCK
        while True:
            while index < len(self.seen):
                if done(self.seen[index]):
                    return index
                index += 1
            left = deadline - time.monotonic()
            if left <= 0:
                return None
            self.take(min(0.5, left))


class StdioAppClient(AppClient):
    """the single stdio connection's EOF is the App Server's orderly shutdown request"""

    def __init__(self, process, lines, log_path):
        self.process, self.log_path = process, log_path
        self.lock, self.messages = threading.Lock(), queue.Queue()
        self.seen, self.next_id = [], 0

        def read():
            while self.process.poll() is None or not lines.empty():
                try:
                    raw = lines.get(timeout=0.2)
                except queue.Empty:
                    continue
                self.messages.put(json.loads(raw))

        threading.Thread(target=read, daemon=True).start()

    def send(self, message):
        self.write((json.dumps(message) + "\n").encode())


def start_codex_live(name, env, script, peer_id, codex_home, thread_config=None, extra_tools=(), stdio=False, before_start=None):
    """a Codex App Server set up by amesh, against a scripted model of its own, and a thread on it
    held loaded by an AppClient: (model, server, server stderr lines, client, thread id), or None
    without Codex"""
    codex = program("codex")
    if not codex:
        return None
    model = FakeModel(script, os.path.join(root, f"{peer_id}-model.jsonl")).start()
    os.makedirs(codex_home, exist_ok=True)
    env = dict(env, CODEX_HOME=codex_home, STUB_API_KEY="not-a-real-key")
    with open(os.path.join(codex_home, "config.toml"), "w", encoding="utf-8") as f:
        f.write('model = "stub-model"\nmodel_provider = "stub"\n\n[model_providers.stub]\nname = "stub"\n'
                f'base_url = "http://127.0.0.1:{model.port}/v1"\nenv_key = "STUB_API_KEY"\nwire_api = "responses"\n'
                'requires_openai_auth = false\nsupports_websockets = false\n')
    code, _, err = run([exe, "setup", "codex", "--peer-id", peer_id], env)
    check(f"{name}: amesh setup codex succeeds", code == 0, err[-300:])
    # no one approves an MCP call for this client: the shared tools and any a scenario names of its own
    let_codex_call(codex_home, ("amesh_whoami", "amesh_ack", "amesh_ask", *extra_tools))
    if before_start:
        before_start()
    if stdio:
        server, lines, server_errors = start([codex, "--disable", "plugins", "app-server", "--listen", "stdio://"], env)
        client = StdioAppClient(server, lines, os.path.join(root, f"{peer_id}-app-events.jsonl"))
    else:
        socket_path = os.path.join(codex_home, "app-server-control", "app-server-control.sock")
        check(f"{name}: the App Server socket path fits an AF_UNIX address", len(os.path.realpath(socket_path).encode()) < 100,
              f"{len(os.path.realpath(socket_path).encode())} bytes: {os.path.realpath(socket_path)}")
        server, _, server_errors = start([codex, "--disable", "plugins", "app-server", "--listen", "unix://"], env)
        deadline = time.monotonic() + STUCK
        while time.monotonic() < deadline and not os.path.exists(socket_path) and server.poll() is None:
            time.sleep(0.2)
        client = AppClient(codex, env, socket_path, os.path.join(root, f"{peer_id}-app-events.jsonl"))
    answer = client.request("initialize", {"clientInfo": {"name": "amesh-native-check", "title": "amesh native check",
                                                          "version": "0"}})
    check(f"{name}: the App Server takes a client " + ("over stdio" if stdio else "through the proxy"),
          "result" in answer, str(answer)[:300])
    client.send({"method": "initialized", "params": {}})
    print(f"     {name}: hooks before the thread: {hooks_report(client, {'cwds': [work]})}", flush=True)
    answer = client.request("thread/start", {"cwd": work, **({"config": thread_config} if thread_config else {})})
    thread = ((answer.get("result") or {}).get("thread") or {}).get("id")
    check(f"{name}: a thread starts", thread is not None, str(answer)[:300])
    print(f"     {name}: hooks of the thread: {hooks_report(client, {'threadId': thread})}", flush=True)
    ready = mcp_tools_ready(client, thread, "amesh", "amesh_whoami")
    check(f"{name}: the thread's amesh MCP server is connected and offers its tools", ready.get("ready"), str(ready)[:400])
    return model, server, server_errors, client, thread


def hooks_report(client, params):
    """what the App Server says of its hooks: each one's event, trust and matcher, and the
    discovery's warnings and errors, in one line for a CI log (the whole answer is in the
    client's event log)"""
    answer = client.request("hooks/list", params)
    entries = (answer.get("result") or {}).get("data")
    if entries is None:
        return f"no answer: {str(answer)[:200]}"
    hooks = [f"{hook.get('eventName')}:{hook.get('trustStatus')}:{hook.get('matcher')}"
             for entry in entries for hook in entry.get("hooks") or []]
    trouble = [str(item)[:160] for entry in entries for item in (entry.get("warnings") or []) + (entry.get("errors") or [])]
    return f"{hooks}; warnings and errors {trouble}"


def mcp_tools_ready(client, thread, server, tool):
    """waits for the thread's MCP server to connect and list tool: an App Server starts its MCP
    servers alongside the thread, and a turn begun before one is up is offered none of its tools"""
    deadline, last = time.monotonic() + STUCK, {}
    while time.monotonic() < deadline:
        answer = client.request("mcpServerStatus/list", {"threadId": thread, "serverName": server,
                                                         "detail": "toolsAndAuthOnly"})
        rows = (answer.get("result") or {}).get("data") or []
        last = next((row for row in rows if row.get("name") == server), {"answer": answer})
        if last.get("runtimeStatus") == "connected" and tool in (last.get("tools") or {}):
            return {"ready": True}
        time.sleep(0.5)
    return {"ready": False, "status": last.get("runtimeStatus"), "toolsError": last.get("toolsError"),
            "tools": sorted(last.get("tools") or {})[:8], "answer": str(last.get("answer"))[:200]}


def user_turn(client, thread, text):
    """starts a turn with text and returns where in client.seen it began"""
    sent_at = len(client.seen)
    client.request("turn/start", {"threadId": thread, "input": [{"type": "text", "text": text, "textElements": []}]})
    return sent_at


def probe_codex_hook(env, peer_id, thread, event="prompt"):
    """runs amesh's Codex hook for event by hand, in the run's environment, with the payload
    Codex hands it, and prints what it returned: a Codex hook that fails shows the host only an
    exit code, and this says why"""
    payload = json.dumps({"session_id": thread, "cwd": work, "hook_event_name": "UserPromptSubmit",
                          "prompt": "probe", "transcript_path": None, "model": "stub-model"})
    process = subprocess.run([exe, "hook", event, "--backend=codex", "--peer-id", peer_id], input=payload.encode(),
                             env=env, cwd=work, capture_output=True, timeout=STUCK)
    print(f"     codex hook {event} by hand: exit {process.returncode}; stdout "
          f"{process.stdout.decode(errors='replace')[:200]!r}; stderr {process.stderr.decode(errors='replace')[:600]!r}",
          flush=True)


def codex_live_session():
    """six rounds of one Codex thread held loaded by a client of the App Server, as the TUI
    holds it: whoami, one ask while the thread is loaded and idle (amesh starts a turn on it)
    and one while a closing text is held (amesh steers the running turn)"""
    home, env = profile_env("codex-live")
    script = Script(whoami_rounds={1}, holds={4})
    host = start_codex_live("codex live", env, script, "l2-codex-live", os.path.join(root, "cl"))
    if not host:
        return
    model, server, server_errors, client, thread = host
    completed = lambda message: message.get("method") == "turn/completed"
    asks, unfinished, compaction = [], [], None

    def turn_text(start, end):
        return json.dumps(client.seen[start:end + 1])

    for number in range(1, 7):
        sent_at = user_turn(client, thread, f"round {number}")
        hold = script.holds.get(number)
        if hold:
            holding, release = hold
            if holding.wait(STUCK):
                asks.append(dict(send_ask(env, "l2-codex-live", "busy"), label=f"busy in round {number}"))
                hand_over(env, "l2-codex-live")
            release.set()
        end_at = client.wait(completed, after=sent_at)
        if end_at is None or not closes(number, turn_text(sent_at, end_at)):
            unfinished.append(number)
            break
        if number == 1:
            check("codex live: the sender registers in the session's circle", register_sender(env).get("ok") is True)
        if number == 2:
            ask = dict(send_ask(env, "l2-codex-live", "idle"), label="while the thread is loaded and idle")
            asks.append(ask)
            started_at = client.wait(lambda message: message.get("method") == "turn/started", after=end_at + 1)
            check("codex live: an ask to an idle loaded thread starts a turn on it", started_at is not None)
            if started_at is not None:
                done_at = client.wait(completed, after=started_at)
                check("codex live: that turn acks the ask", done_at is not None and "amesh_ack" in turn_text(started_at, done_at))
        if hold and asks:
            check("codex live: the ask sent while busy is acked inside the same turn",
                  "amesh_ack" in turn_text(sent_at, end_at) and asks[-1]["cid"] in turn_text(sent_at, end_at))
        if number == 5:
            # the seq is taken before the ask goes out: the host may run its turn, reminder and
            # all, before the sending command returns
            after = last_seq(model)
            deferred = dict(send_ask(env, "l2-codex-live", "defer"), label="put off to the next round", after=after)
            asks.append(deferred)
            started_at = client.wait(lambda message: message.get("method") == "turn/started", after=end_at + 1)
            done_at = client.wait(completed, after=started_at) if started_at is not None else None
            look = amesh_json(env, "peer", "wait", deferred["cid"], "--timeout-seconds", "0")
            check("codex live: an ask the model puts off ends its turn open", done_at is not None and look.get("open") is True,
                  json.dumps(look)[:300])
            # the user compacts the thread while the ask is still open, and the summary drops it
            session = session_of(env, "l2-codex-live")
            compaction = compaction_begins(model, script)
            compact_seen = len(client.seen)
            answer = client.request("thread/compact/start", {"threadId": thread})
            on_thread = lambda message: thread in json.dumps(message.get("params") or {})
            compacted = client.wait(lambda message: message.get("method") == "item/completed" and on_thread(message)
                                    and "contextCompaction" in json.dumps(message), after=compact_seen)
            finished = client.wait(lambda message: completed(message) and on_thread(message),
                                   after=compacted) if compacted is not None else None
            compaction = compaction_ends(compaction, model, script, [deferred["cid"]], 5)
            check("codex live: thread/compact/start compacts the thread and ends its turn",
                  "result" in answer and compacted is not None and finished is not None,
                  f"{str(answer)[:200]}; {[message.get('method') for message in client.seen[compact_seen:]][:16]}")
            check("codex live: the session stays the one the hub holds through the compaction",
                  bool(session) and session_of(env, "l2-codex-live") == session, str(session))
    check("codex live: all six rounds end with the scripted reply", not unfinished,
          f"rounds {unfinished}; last messages {[m.get('method') for m in client.seen[-10:]]}; "
          f"server stderr {b''.join(server_errors)[-300:]}")
    for ask in asks:
        await_ack(env, ask)
    check("codex live: whoami answers with the session's peer id",
          any("l2-codex-live" in output for output in script.outputs), str(script.outputs[:3])[:400])
    if compaction is not None:
        # Codex runs the compaction's SessionStart at the next turn: the session still holds after it
        check("codex live: the session still holds after the turns that follow the compaction",
              session_of(env, "l2-codex-live") == session, str(session))
        check_named("codex live", model, deferred, deferred["after"], compaction["from_seq"])
        check_restored("codex live", model, script, deferred, "l2-codex-live", compaction)
    check_asks("codex live", model, script, asks, "l2-codex-live", env, 6, compaction=compaction)
    probe_codex_hook(dict(env, CODEX_HOME=os.path.join(root, "cl")), "l2-codex-live", thread)
    end(client.process)
    end(server)
    model.stop()
    stop_hub(env)


class CodexAutoCompactScript(Script):
    summary_prompt = "amesh native automatic context checkpoint"

    def __init__(self):
        super().__init__()
        self.pressure_sent = False
        self.open_at_compact = set()

    def __call__(self, path, body):
        latest = "\n".join(strings(latest_input(path, body)))
        if not offered_tools(body) and self.summary_prompt in latest:
            self.begin_compaction()
            reply = super().__call__(path, body)
            self.end_compaction(self.open_at_compact)
            return reply
        if offered_tools(body) and re.search(r"\bround 2\b", latest) and not self.pressure_sent:
            # First take a tool step, which needs another sampling request; the usage on
            # that step alone crosses the host's limit while the turn is still running.
            self.pressure_sent = True
            with self.lock:
                self.open_at_compact = {cid for cid, _ in self.deferred}
                self.steps.insert(0, ("amesh_whoami", {}))
            reply = super().__call__(path, body)
            reply.usage = {"input_tokens": 64000, "output_tokens": 1}
            return reply
        return super().__call__(path, body)


def codex_model_turn(entry):
    return (entry.get("body") or {}).get("client_metadata", {}).get("turn_id")


def codex_open_ask(env, ask):
    return amesh_json(env, "peer", "wait", ask["cid"], "--timeout-seconds", "0").get("open") is True


def codex_check_settlement(name, model, script, asks, peer, env):
    # Inspect tool-call items independently of the script's state: each actual call id
    # with the matching correlation id is one logical ack (history may replay the item).
    calls = {ask["cid"]: set() for ask in asks}
    for entry in model.requests():
        for item in (entry.get("body") or {}).get("input", []):
            if item.get("type") != "function_call" or item.get("name") not in ("amesh_ack", "mcp__amesh__amesh_ack"):
                continue
            args = json.loads(item.get("arguments") or "{}")
            if args.get("correlation_id") in calls:
                calls[args["correlation_id"]].add(item.get("call_id"))
    for ask in asks:
        result = await_ack(env, ask)
        cid = ask["cid"]
        check(f"{name}: {ask['label']} has one distinct ack call and closes with its nonce",
              result.get("open") is False and result.get("reply") == f"got {ask['nonce']}"
              and result.get("closed_by") == "recipient" and result.get("to_peer_id") == peer
              and len(calls[cid]) == 1 and None not in calls[cid], f"{result}, calls {calls[cid]}")
    deadline = time.monotonic() + STUCK
    while time.monotonic() < deadline:
        row = next((row for row in snapshot(env).get("peers") or [] if row.get("peer_id") == peer), {})
        if row.get("queued") == 0:
            break
        time.sleep(0.2)
    check(f"{name}: the hub owes the session nothing", row.get("queued") == 0 and
          all(not codex_open_ask(env, ask) for ask in asks), str(row)[:300])
    check(f"{name}: no duplicate ask presentation outside compaction", not script.duplicates, "; ".join(script.duplicates))
    check(f"{name}: model received every required tool", not script.problems, str(script.problems))


def codex_auto_compaction():
    name, peer = "codex auto compact", "l2-codex-auto"
    _, env = profile_env("codex-auto")
    script = CodexAutoCompactScript()
    host = start_codex_live(name, env, script, peer, os.path.join(root, "ca"), thread_config={
        "model_auto_compact_token_limit": 16000, "compact_prompt": script.summary_prompt})
    if not host:
        return
    model, server, _, client, thread = host
    try:
        if not thread:
            return
        completed = lambda msg: msg.get("method") == "turn/completed" and msg.get("params", {}).get("threadId") == thread
        done = client.wait(completed, after=user_turn(client, thread, "round 1"))
        check(f"{name}: initial round completes and sender registers", done is not None and
              register_sender(env).get("ok") is True)
        if done is None:
            return
        asks = []
        for number in (1, 2):
            after = last_seq(model)
            ask = dict(send_ask(env, peer, f"defer-{number}"), label=f"deferred ask {number}", after=after)
            asks.append(ask)
            done = client.wait(completed, after=done + 1)
            check(f"{name}: {ask['label']} is delivered and left open",
                  done is not None and ask["cid"] in script.handled and codex_open_ask(env, ask))
            if done is None:
                return
        check(f"{name}: both deferred asks are still open together before the pressure turn",
              all(codex_open_ask(env, ask) for ask in asks))
        session = session_of(env, peer)
        before = last_seq(model)
        seen_before = len(client.seen)
        start_answer = client.request("turn/start", {"threadId": thread,
            "input": [{"type": "text", "text": "round 2", "textElements": []}]})
        turn = ((start_answer.get("result") or {}).get("turn") or {}).get("id")
        done = client.wait(lambda msg: completed(msg) and msg.get("params", {}).get("turn", {}).get("id") == turn,
                           after=seen_before)
        events = client.seen[seen_before:done + 1] if done is not None else client.seen[seen_before:]
        item = lambda msg: msg.get("params", {}).get("item", {})
        compacted = [msg for msg in events if msg.get("method") == "item/completed" and
                     msg.get("params", {}).get("threadId") == thread and
                     msg.get("params", {}).get("turnId") == turn and item(msg).get("type") == "contextCompaction"]
        check(f"{name}: automatic compaction finishes inside the pressure turn",
              bool(turn) and done is not None and len(compacted) == 1 and
              any(msg.get("method") == "turn/started" and msg.get("params", {}).get("turn", {}).get("id") == turn
                  for msg in events) and client.seen[done].get("params", {}).get("turn", {}).get("status") == "completed",
              f"turn {turn}; events {[msg.get('method') for msg in events]}; compacted {compacted}")
        requests = model.requests()
        summaries = [entry for entry in requests if entry["seq"] > before and entry["path"] == "/v1/responses"
                     and not offered_tools(entry["body"]) and script.summary_prompt in
                     "\n".join(strings(latest_input(entry["path"], entry["body"])))]
        metadata = json.loads(summaries[0]["body"].get("client_metadata", {}).get("x-codex-turn-metadata", "{}")) if summaries else {}
        check(f"{name}: the pressured tool response triggers exactly one automatic mid-turn model summary",
              script.pressure_sent and script.summaries == 1 and len(summaries) == 1 and
              codex_model_turn(summaries[0]) == turn and metadata.get("compaction", {}).get("trigger") == "auto" and
              metadata.get("compaction", {}).get("phase") == "mid_turn",
              f"requests {[e['seq'] for e in summaries]}, metadata {metadata.get('compaction')}")
        compaction_at = summaries[0]["seq"] if summaries else last_seq(model) + 1
        # Both asks must have been pending together in a single list before the summary;
        # the common checker counts one shared instruction per list, not per ask.
        for ask in asks:
            check_named(f"{name} ({ask['label']})", model, ask, ask["after"], compaction_at - 1)
        exact_rows = [{"correlation_id": ask["cid"], "from_peer": "l2-sender"} for ask in asks]
        together = []
        for entry in requests:
            if entry["seq"] >= compaction_at or entry["path"] not in ROUTES:
                continue
            text = "\n".join(strings(latest_input(entry["path"], entry["body"])))
            lists = list(section_lists(PENDING, text))
            if any(len(rows) == 2 and all(row in rows for row in exact_rows) for rows in lists):
                naming = sum(any(set(row) == {"correlation_id", "from_peer"} for row in rows) for rows in lists)
                together.append((entry["seq"], text.count(READ_BACK) == naming))
        check(f"{name}: both still-open asks appear in the same list with one shared instruction",
              bool(together) and all(has_instruction for _, has_instruction in together), str(together))
        rebuilt = first_turn_request(model, compaction_at)
        body = rebuilt["body"] if rebuilt else {}
        latest = "\n".join(strings(latest_input(rebuilt["path"], body))) if rebuilt else ""
        expected = {ask["cid"] for ask in asks}
        restored = [row for row in pending_rows(latest) if row.get("correlation_id") in expected and "text" in row]
        for ask in asks:
            rows = [row for row in restored if row.get("correlation_id") == ask["cid"]]
            check(f"{name}: the first sampling after compaction restores {ask['label']} once",
                  len(rows) == 1 and rows[0].get("text") == ask["nonce"] and
                  "context restored" in rows[0].get("status", ""), str(rows)[:300])
        check(f"{name}: both restores were observed once by the script",
              sorted(script.restored) == sorted(expected), str(script.restored))
        check(f"{name}: the first sampling after compaction carries primer and stays in the same turn",
              f"you are {peer} in circle" in latest and
              rebuilt is not None and codex_model_turn(rebuilt) == turn,
              f"request {rebuilt['seq'] if rebuilt else None}, turn {turn}")
        check(f"{name}: no raw ask is retained twice in the rebuilt request",
              all(times == 1 for times in asks_in(body).values()), str(asks_in(body)))
        check(f"{name}: the original turn ends and keeps the same hub session",
              done is not None and closes(2, json.dumps(events)) and bool(session) and session_of(env, peer) == session,
              f"session {session}")
        codex_check_settlement(name, model, script, asks, peer, env)
    finally:
        end(client.process)
        end(server)
        model.stop()
        stop_hub(env)


def codex_resume_deferred(prune=False):
    name = "codex exec resume after prune" if prune else "codex exec resume"
    peer = "l2-codex-resume-pruned" if prune else "l2-codex-resume"
    _, env = profile_env("codex-resume-pruned" if prune else "codex-resume")
    codex_home = os.path.join(root, "cq" if prune else "cr")
    env.update(CODEX_HOME=codex_home, STUB_API_KEY="not-a-real-key")
    if prune:
        # Only this case uses a short peer lifetime. A sender still has to live through the two
        # commands that register it and send from it.
        env["AMESH_PEER_ONLINE_SECS"] = "10"
    # The hub is started by the harness for both cases, the way the prune case always did: the
    # host's MCP subprocess does not inherit arbitrary AMESH_* settings, and resume semantics
    # then do not depend on the hub outliving the App Server, which on Windows today it does
    # not (hub-lifetime owns that requirement); this hub is not in Codex's job at all
    hub_process, _, hub_errors = start([exe, "serve"], env)
    deadline = time.monotonic() + STUCK
    while time.monotonic() < deadline and not snapshot(env).get("hub_epoch") and hub_process.poll() is None:
        time.sleep(0.2)
    epoch = snapshot(env).get("hub_epoch")
    check(f"{name}: the independently started hub answers", bool(epoch), b"".join(hub_errors)[-300:])
    if not epoch:
        return
    script = Script(whoami_rounds={2}, holds={2})
    host = start_codex_live(name, env, script, peer, codex_home)
    if not host:
        return
    model, server, _, client, thread = host
    codex = shutil.which("codex")
    ask = None

    def exec_round(number):
        argv = [codex, "exec", "--remote", "unix://", "--json"]
        if thread:
            argv += ["resume", thread]
        process = subprocess.Popen(argv + [f"round {number}"], env=env, cwd=work,
                                   stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                   start_new_session=not windows)
        started.append(process)
        return process

    def finish(process):
        try:
            out, err = process.communicate(timeout=STUCK)
        except subprocess.TimeoutExpired:
            end(process)
            out, err = process.communicate()
        return out.decode(errors="replace"), err.decode(errors="replace")


    def report_hub(stage):
        # Use the HTTP reads directly: a diagnostic must not launch a hub that went away.
        pids = [pid for pid in listening_pids(env["AMESH_BIND"]) if same_file(program_of(pid), exe)]
        state = snapshot(env)
        row = next((row for row in peers(env) if row.get("peer_id") == peer), {})
        print(f"     {name}: hub {stage}: pids {pids}, epoch {state.get('hub_epoch')}, "
              f"peer session {row.get('session_id')}, row {json.dumps(row, ensure_ascii=False)}", flush=True)

    try:
        if not thread:
            return
        # A freshly allocated thread has no rollout; put one real turn on it before exec
        # attaches so there is exactly one persisted native thread for this peer.
        completed = lambda msg: msg.get("method") == "turn/completed" and msg.get("params", {}).get("threadId") == thread
        first_at = user_turn(client, thread, "round 1")
        first_done = client.wait(completed, after=first_at)
        check(f"{name}: the prepared thread stores its initial turn", first_done is not None and
              closes(1, json.dumps(client.seen[first_at:first_done + 1]) if first_done is not None else ""))
        if first_done is None:
            return
        check(f"{name}: sender registers", register_sender(env).get("ok") is True)
        exec_before = last_seq(model)
        process = exec_round(2)
        holding, release = script.holds[2]
        held = holding.wait(STUCK)
        check(f"{name}: the model reaches round 2 before the ask goes out", held)
        if not held:
            release.set()
            end(process)
            return
        if prune:
            # The sender is sessionless and the deliberately short lifetime also applies to it.
            # Renew its registration at the point of sending rather than rely on the exec startup time.
            check(f"{name}: the sender is registered at delivery", register_sender(env).get("ok") is True)
        after = last_seq(model)
        ask = dict(send_ask(env, peer, "defer-resume"), label="deferred before resume", after=after)
        hand_over(env, peer)
        release.set()
        out, err = finish(process)
        check(f"{name}: an ask is delivered inside the run and left open",
              process.returncode == 0 and closes(2, out) and ask is not None
              and ask["cid"] in script.handled and codex_open_ask(env, ask), err[-300:])
        if not ask:
            return
        run_requests = [entry for entry in model.requests() if entry["seq"] > exec_before and entry["path"] in ROUTES]
        round_turn = next((codex_model_turn(entry) for entry in run_requests if "round 2" in
                           "\n".join(strings(latest_input(entry["path"], entry["body"])))), None)
        delivered = [entry for entry in run_requests if (ask["cid"], ask["nonce"], "message") in
                     peer_asks("\n".join(strings(latest_input(entry["path"], entry["body"]))))]
        check(f"{name}: the deferred ask's native message lands in the same exec turn",
              bool(round_turn) and bool(delivered) and all(codex_model_turn(entry) == round_turn for entry in delivered),
              f"turn {round_turn}, requests {[e['seq'] for e in delivered]}")
        session = session_of(env, peer)
        report_hub("before stopping App Server")
        # End the server so resume actually reloads the persisted thread instead of
        # merely attaching another client to one that is already loaded.
        end(client.process)
        end(server)
        report_hub("after stopping App Server")
        # this hub is the harness's own, not one Codex's job can take with it: the epoch must
        # hold across the App Server's end on every platform
        check(f"{name}: the hub keeps its epoch across the App Server's end",
              snapshot(env).get("hub_epoch") == epoch,
              f"epoch {snapshot(env).get('hub_epoch')}, before {epoch}")
        if prune:
            deadline = time.monotonic() + STUCK
            state, row = {}, None
            while time.monotonic() < deadline:
                peers(env)  # a peer read refreshes the expired row before the snapshot
                state = snapshot(env)
                row = next((row for row in state.get("peers") or [] if row.get("peer_id") == peer), None)
                if state.get("hub_epoch") == epoch and row is None:
                    break
                time.sleep(0.2)
            pruned = state.get("hub_epoch") == epoch and row is None
            check(f"{name}: the peer row expires in the same hub while its session is away",
                  pruned, f"epoch {state.get('hub_epoch')}, before {epoch}, row {row}")
            if not pruned:
                return
        socket_path = os.path.join(codex_home, "app-server-control", "app-server-control.sock")
        server, _, errors = start([codex, "--disable", "plugins", "app-server", "--listen", "unix://"], env)
        deadline = time.monotonic() + STUCK
        ready = None
        while time.monotonic() < deadline and server.poll() is None:
            try:
                ready = AppClient(codex, env, socket_path)
                break
            except OSError:
                time.sleep(0.2)
        check(f"{name}: the restarted App Server accepts a new connection", ready is not None,
              b"".join(errors)[-300:])
        if ready is None:
            return
        client = ready
        report_hub("before exec resume")
        after = last_seq(model)
        resumed = exec_round(3)
        out, err = finish(resumed)
        report_hub("after exec resume")
        if prune:
            check(f"{name}: the resumed session still uses the same hub",
                  snapshot(env).get("hub_epoch") == epoch)
        reported = next((json.loads(line).get("thread_id") for line in out.splitlines() if line.startswith("{")
                         and json.loads(line).get("thread_id")), None)
        check(f"{name}: resume completes the same thread with the same session id",
              resumed.returncode == 0 and reported == thread and closes(3, out) and bool(session)
              and session_of(env, peer) == session, f"{err[-300:]}; session {session}, thread {reported}")
        check_named(name, model, ask, after, last_seq(model))
        entries = [entry for entry in model.requests() if entry["seq"] > after and entry["path"] in ROUTES]
        texts = ["\n".join(strings(latest_input(entry["path"], entry["body"]))) for entry in entries]
        relevant = [row for text in texts for row in pending_rows(text) if row.get("correlation_id") == ask["cid"]]
        check(f"{name}: ordinary resume never restores the deferred text or adds a compact marker",
              bool(relevant) and all(row == {"correlation_id": ask["cid"], "from_peer": "l2-sender"} for row in relevant)
              and all("context restored" not in text for text in texts), str(relevant)[:300])
        codex_check_settlement(name, model, script, [ask], peer, env)
    finally:
        release = script.holds[2][1]
        release.set()
        end(client.process)
        end(server)
        model.stop()
        stop_hub(env)


def codex_compact_session():
    """WP2: a pressured turn restores two deferred asks; exec resume names a deferred ask
    without restoring the text, both on an uninterrupted hub and after its peer row expires."""
    codex_auto_compaction()
    codex_resume_deferred()
    codex_resume_deferred(prune=True)


def body_counts(entry, cid):
    """in one request's whole input, history included: how many pending rows and inbox records
    carry the ask's text, and how many raw peer messages carry the ask"""
    text = "\n".join(strings(entry["body"]))
    listed = sum(1 for row in pending_rows(text)
                 if row.get("correlation_id") == cid and "text" in row)
    listed += sum(1 for kind, c, body, form in peer_messages(text)
                  if form == "inbox" and kind == "ask" and c == cid and body)
    raw = sum(1 for c, _, form in peer_asks(text) if form == "message" and c == cid)
    return listed, raw


def peer_row(env, peer_id):
    """the hub's row for a peer, as HTTP reports it, for a log line that explains a boundary"""
    return json.dumps(next((row for row in peers(env) if row.get("peer_id") == peer_id), {}), ensure_ascii=False)[:400]


def pending_rows_of(env, peer):
    """the open asks the hub would hand this peer, by correlation id, read over HTTP so that
    nothing is settled and no hub is started if one went away"""
    try:
        with urllib.request.urlopen(f"http://{env['AMESH_BIND']}/asks/pending?peer_id={peer}", timeout=STUCK) as answer:
            body = json.loads(answer.read())
    except (OSError, ValueError):
        return {}
    return {row.get("correlation_id"): row for row in body.get("asks") or [] if isinstance(row, dict)}


def codex_start_thread(name, env, codex_home, watch=None):
    """a new App Server on a profile that is already set up, and a new thread held loaded by an
    AppClient: (server, stderr lines, client, thread), or None when the socket never comes up"""
    codex = shutil.which("codex")
    env = dict(env, CODEX_HOME=codex_home, STUB_API_KEY="not-a-real-key")
    socket_path = os.path.join(codex_home, "app-server-control", "app-server-control.sock")
    # the server this one replaces was killed, so its socket file is still there
    try:
        os.unlink(socket_path)
    except OSError:
        pass
    server, _, errors = start([codex, "--disable", "plugins", "app-server", "--listen", "unix://"], env)
    deadline, client = time.monotonic() + STUCK, None
    while time.monotonic() < deadline and server.poll() is None:
        if os.path.exists(socket_path):
            try:
                client = AppClient(codex, env, socket_path, os.path.join(root, f"{name}-second-events.jsonl"))
                break
            except OSError:
                pass
        time.sleep(0.2)
    if client is None:
        check(f"{name}: a second App Server takes a client through the proxy", False,
              f"exit {server.poll()}; {b''.join(errors)[-300:]}")
        return None
    client.request("initialize", {"clientInfo": {"name": "amesh-native-check", "title": "amesh native check",
                                                    "version": "0"}})
    client.send({"method": "initialized", "params": {}})
    if watch:
        watch("after the client's handshake")
    answer = client.request("thread/start", {"cwd": work})
    thread = ((answer.get("result") or {}).get("thread") or {}).get("id")
    if watch:
        watch("after thread/start")
    ready = mcp_tools_ready(client, thread, "amesh", "amesh_whoami") if thread else {}
    check(f"{name}: the new thread starts with amesh's tools connected", thread is not None and ready.get("ready"),
          str(ready)[:300])
    return server, errors, client, thread


def codex_bound_session():
    """WP6: WP4's two boundaries on a Codex thread the App Server keeps loaded. A hub restarted
    while it showed an open ask forgets that it showed it, so the next turn is handed the ask whole
    once more and the reminders after it name it alone again. An ask belongs to the thread it was
    handed to: when a new thread takes the peer's name, the hub closes the old thread's open ask as
    failed, so its asker hears back, and the new thread is never handed it"""
    name, peer = "codex bounds", "l2-codex-bound"
    _, env = profile_env("codex-bound")
    codex_home = os.path.join(root, "cb")
    script = HoldingScript(release_at=4)
    host = start_codex_live(name, env, script, peer, codex_home)
    if not host:
        return
    model, server, errors, client, thread = host
    completed = lambda msg: msg.get("method") == "turn/completed" and msg.get("params", {}).get("threadId") == thread
    kept, moved, fresh = None, None, None
    second_server = second_client = None
    try:
        if not thread:
            return
        check(f"{name}: round 1 completes and the sender registers",
              client.wait(completed, after=user_turn(client, thread, "round 1")) is not None
              and register_sender(env).get("ok") is True)

        # 1. an ask the model puts off, open across a hub restart
        after, seen_before = last_seq(model), len(client.seen)
        kept = dict(send_ask(env, peer, "defer"), label="kept open across a hub restart", after=after)
        done = client.wait(completed, after=seen_before)
        row = pending_rows_of(env, peer).get(kept["cid"], {})
        check(f"{name}: the ask is handed to the loaded thread, put off, and already shown",
              done is not None and kept["cid"] in script.handled and codex_open_ask(env, kept)
              and row.get("shown") is True, f"turn {'done' if done is not None else 'missing'}; {json.dumps(row)[:300]}")
        old, new, answered = restart_hub(env)
        check(f"{name}: the hub restarts as another process and answers",
              bool(old) and bool(new) and not (old & new) and answered,
              f"before {old}, after {new}, answered its snapshot within 15 s: {answered}")
        print(f"     {name}: new hub epoch {snapshot(env).get('hub_epoch')}, kept shown {row.get('shown')}", flush=True)

        # 2. the next turn is handed the ask whole once more, and the reminders name it alone again
        script.allow_once_more([kept["cid"]])
        before = last_seq(model)
        print(f"     {name}: boundary 1: kept {kept['cid']} {kept['nonce']}, requests after {before}", flush=True)
        done = client.wait(completed, after=user_turn(client, thread, "round 2"))
        entry = first_turn_request(model, before)
        latest = "\n".join(strings(latest_input(entry["path"], entry["body"]))) if entry else ""
        check(f"{name}: the round after the restart settles", done is not None)
        entry = check_handed_back(name, model, script, kept, before)
        row = pending_rows_of(env, peer).get(kept["cid"], {})
        check(f"{name}: the hook tells the new hub it showed the ask again",
              row.get("shown") is True, json.dumps(row)[:300])
        re_shown = entry["seq"] if entry else before
        check(f"{name}: round 3 completes while the ask is still open",
              client.wait(completed, after=user_turn(client, thread, "round 3")) is not None
              and codex_open_ask(env, kept))
        check_named(f"{name}: after the restart showed it again,", model, kept, re_shown, last_seq(model))
        done = client.wait(completed, after=user_turn(client, thread, "round 4"))
        check(f"{name}: round 4 acks the ask the restart had shown again", done is not None, "turn missing")
        codex_check_settlement(name, model, script, [kept], peer, env)
        # the whole input of every request since the restart, its history included: the restored
        # list and the record's own message each appear once, never twice
        counted = [(entry["seq"],) + body_counts(entry, kept["cid"]) for entry in model.requests()
                   if entry["seq"] > before and entry["path"] in ROUTES and isinstance(entry["body"], dict)]
        over = [row for row in counted if row[1] > 1 or row[2] > 1]
        check(f"{name}: no request since the restart carries the ask whole twice, or its message twice",
              not over, f"{{seq: (lists, messages)}} over {over[:4]}; counted {counted[:4]}")

        # 3. a new thread takes the peer's name while an ask is open
        after, seen_before = last_seq(model), len(client.seen)
        moved = dict(send_ask(env, peer, "defer"), label="open when a new thread takes the name", after=after)
        done = client.wait(completed, after=seen_before)
        row = pending_rows_of(env, peer).get(moved["cid"], {})
        delivered = [form for cid, _, form in peer_asks("\n".join(
            "\n".join(strings(latest_input(entry["path"], entry["body"])))
            for entry in model.requests() if entry["seq"] > after and entry["path"] in ROUTES))
            if cid == moved["cid"]]
        check(f"{name}: the second ask is handed to the loaded thread after the restart, put off and shown",
              done is not None and moved["cid"] in script.handled and codex_open_ask(env, moved)
              and row.get("shown") is True, f"forms {delivered}; {json.dumps(row)[:300]}")
        print(f"     {name}: an ask sent after the restart reached the thread as {delivered or ['nothing']}", flush=True)
        old_session = session_of(env, peer)
        print(f"     {name}: peer before ending the old thread: {peer_row(env, peer)}", flush=True)
        end(client.process)
        end(server)
        print(f"     {name}: peer after ending the old thread: {peer_row(env, peer)}", flush=True)
        # the ask the old thread left open belongs to it: the hub closes it, so no round of the
        # new thread may ack it on the old model's behalf. What the old thread showed twice was
        # reported by its own settlement; the new thread's report must speak only for itself
        # what the old thread showed twice is its own finding: it is reported here, before the
        # new thread's account starts
        check(f"{name}: the old thread is shown the second ask once", not script.duplicates,
              "; ".join(script.duplicates))
        with script.lock:
            script.deferred = []
            script.duplicates = []
        def watch(stage):
            print(f"     {name}: peer {stage}: {peer_row(env, peer)}", flush=True)
        b_after = last_seq(model)
        print(f"     {name}: boundary 2: moved {moved['cid']} {moved['nonce']}, the new thread's requests start after "
              f"{b_after}", flush=True)
        # the old thread's whole input, its history included: the second ask's own message is one
        # record, so a second copy in a later request is a repeated delivery
        counted = [(entry["seq"],) + body_counts(entry, moved["cid"]) for entry in model.requests()
                   if after < entry["seq"] <= b_after and entry["path"] in ROUTES
                   and isinstance(entry["body"], dict)]
        over = [row for row in counted if row[2] > 1]
        check(f"{name}: no request of the old thread carries the second ask's message twice", not over,
              f"{{seq: (lists, messages)}} over {over[:4]}; counted {counted[:6]}")
        second = codex_start_thread(name, env, codex_home, watch=watch)
        check(f"{name}: a new thread can take the peer's name", second is not None,
              "the second App Server never took a client")
        if not second:
            return
        second_server, second_errors, second_client, thread2 = second
        completed2 = lambda msg: msg.get("method") == "turn/completed" and msg.get("params", {}).get("threadId") == thread2
        check(f"{name}: the new thread's round 5 completes",
              second_client.wait(completed2, after=user_turn(second_client, thread2, "round 5")) is not None)
        deadline = time.monotonic() + STUCK
        while time.monotonic() < deadline and session_of(env, peer) != thread2:
            time.sleep(0.2)
        new_session = session_of(env, peer)
        print(f"     {name}: peer after the new thread's round 5: {peer_row(env, peer)}", flush=True)
        check(f"{name}: the new thread takes the peer's name",
              bool(old_session) and new_session == thread2 and thread2 != thread,
              f"old {old_session}, new {new_session}, thread {thread2}")
        closed = await_ack(env, moved)
        check(f"{name}: the old thread's open ask closes as failed when a new thread takes the name",
              closed.get("open") is False and closed.get("failed") is True and closed.get("closed_by") == "hub"
              and "session was replaced" in str(closed.get("reply", "")), json.dumps(closed)[:300])
        told = amesh_json(env, "peer", "asks", "--peer-id", "l2-sender")
        acks = [record for record in (told.get("inbox") or []) if isinstance(record, dict)
                and record.get("type") == "ack" and record.get("correlation_id") == moved["cid"]]
        check(f"{name}: the asker hears of it once, as a failure with the reason",
              len(acks) == 1 and acks[0].get("failed") is True
              and "session was replaced" in str(acks[0].get("message")), json.dumps(acks)[:300])
        fresh_after, fresh_seen = last_seq(model), len(second_client.seen)
        fresh = dict(send_ask(env, peer, "fresh"), label="sent to the new thread", after=fresh_after)
        done = second_client.wait(completed2, after=fresh_seen)
        check(f"{name}: an ask sent to the new thread is handed to it, and it answers",
              done is not None and fresh["cid"] in script.handled,
              f"turn {'done' if done is not None else 'missing'}; handed {fresh['cid'] in script.handled}")
        check(f"{name}: round 6 of the new thread acks it",
              second_client.wait(completed2, after=user_turn(second_client, thread2, "round 6")) is not None)
        codex_check_settlement(f"{name} (new thread)", model, script, [fresh], peer, env)
        # every request the new thread made, its history included: the old thread's ask is in none
        leaks = [entry["seq"] for entry in model.requests() if entry["seq"] > b_after
                 and entry["path"] in ROUTES and isinstance(entry["body"], dict)
                 and (moved["nonce"] in "\n".join(strings(entry["body"]))
                      or moved["cid"] in "\n".join(strings(entry["body"])))]
        check(f"{name}: the new thread is never handed the old thread's ask, whole or by id",
              not leaks, f"requests {leaks}")
    finally:
        for process in (client.process if client else None, second_client.process if second_client else None):
            if process is not None:
                end(process)
        for running in (server, second_server):
            if running is not None:
                end(running)
        model.stop()
        stop_hub(env)


def claude_asks_codex():
    """one question from a Claude Code session to a Codex thread held loaded, both on one hub, and
    its answer back: Claude's model asks through amesh_ask, Codex's model acks the ask it is
    handed, and the ack reaches Claude's model as a peer message"""
    home, env = profile_env("s3")
    nonce = f"nonce-s3-{uuid.uuid4().hex[:10]}"
    codex_script, claude_script = Script(), Script(asks_out={2: ("l2-codex-s3", nonce)})
    codex = start_codex_live("s3", env, codex_script, "l2-codex-s3", os.path.join(root, "c3"))
    claude = start_claude("s3", home, env, claude_script, "l2-claude-s3")
    if not codex or not claude:
        return
    codex_model, server, server_errors, client, thread = codex
    claude_model, process, events, errors = claude
    completed = lambda message: message.get("method") == "turn/completed"
    result = lambda event: event.get("type") == "result"
    done = client.wait(completed, after=user_turn(client, thread, "round 1"))
    check("s3: the Codex thread ends its first turn", done is not None)
    sent_at = events.drain()
    send_user(process, "round 1")
    check("s3: the Claude session ends its first turn", events.wait(result, after=sent_at) is not None)
    codex_at = len(client.seen)
    sent_at = events.drain()
    send_user(process, "round 2")
    asked_at = events.wait(result, after=sent_at)
    cid = next((match for output in claude_script.outputs
                for match in re.findall(r'"correlation_id"\s*:\s*"(ask-[^"]+)"', output)), None)
    check("s3: Claude's model asks Codex through amesh_ask", asked_at is not None and cid is not None,
          str(claude_script.outputs[-2:])[:400])
    turn_at = client.wait(lambda message: message.get("method") == "turn/started", after=codex_at)
    acked_at = turn_at is not None and client.wait(completed, after=turn_at)
    check("s3: the ask starts a turn on the Codex thread that acks it",
          bool(acked_at) and "amesh_ack" in json.dumps(client.seen[turn_at:acked_at + 1]))
    handed = any(f'correlation-id="{cid}"' in text and 'from="@l2-claude-s3"' in text and nonce in text
                 for entry in codex_model.requests() if isinstance(entry["body"], dict) for text in strings(entry["body"]))
    check("s3: Codex's model is handed the ask from Claude with Claude's nonce", handed)
    result_row = await_ack(env, {"cid": cid}) if cid else {}
    check("s3: the hub closes the ask with Codex's answer",
          result_row.get("open") is False and result_row.get("reply") == f"got {nonce}", json.dumps(result_row)[:300])
    back_at = events.wait(lambda event: event.get("type") == "assistant" and f"ack {cid}" in json.dumps(event),
                          after=asked_at or 0)
    check("s3: the answer reaches Claude's model as an ack peer message",
          back_at is not None and (cid, f"got {nonce}") in claude_script.acks,
          f"acks {claude_script.acks}; last events {[event.get('type') for event in events.seen[-8:]]}")
    check("s3: Claude's turn for the answer ends", back_at is not None and events.wait(result, after=back_at) is not None)
    check("s3: each ask and ack is shown to each model once", not codex_script.duplicates and not claude_script.duplicates,
          "; ".join(codex_script.duplicates + claude_script.duplicates)[:600])
    deadline = time.monotonic() + STUCK
    owed = {}
    while time.monotonic() < deadline:
        owed = {row.get("peer_id"): row.get("queued") for row in snapshot(env).get("peers") or []
                if row.get("peer_id") in ("l2-codex-s3", "l2-claude-s3")}
        if owed and all(queued == 0 for queued in owed.values()):
            break
        time.sleep(0.5)
    check("s3: the hub owes neither session anything", bool(owed) and all(queued == 0 for queued in owed.values()), str(owed))
    quit_claude(process)
    end(client.process)
    end(server)
    codex_model.stop()
    claude_model.stop()
    stop_hub(env)


def pi_session():
    """twenty rounds in one Pi RPC session: whoami twice, one ask while Pi is idle, one while a
    closing text is held and one while a tool call is held"""
    pi = program("pi")
    if not pi:
        return
    home, env = profile_env("pi")
    script = Script(whoami_rounds={1, 15}, holds={10, 15})
    model = FakeModel(script, os.path.join(root, "pi-model.jsonl")).start()
    agent = os.path.join(home, ".pi", "agent")
    os.makedirs(agent)
    env["PI_CODING_AGENT_DIR"] = agent
    with open(os.path.join(agent, "models.json"), "w", encoding="utf-8") as f:
        json.dump({"providers": {"stub": {"baseUrl": f"http://127.0.0.1:{model.port}/v1", "api": "openai-completions",
                                          "apiKey": "not-a-real-key", "models": [{"id": "stub-model"}]}}}, f)
    # a compaction keeps only the latest few entries, so the summary really stands in for the rest
    with open(os.path.join(agent, "settings.json"), "w", encoding="utf-8") as f:
        json.dump({"compaction": {"keepRecentTokens": 50}}, f)
    code, _, err = run([exe, "setup", "pi", "--peer-id", "l2-pi"], env)
    check("pi: amesh setup succeeds", code == 0, err[-300:])
    process, lines, errors = start([pi, "--mode", "rpc", "--provider", "stub", "--model", "stub-model",
                                    "--session-dir", os.path.join(home, "pi-sessions")], env)
    events = Events(lines)
    settled = lambda event: event.get("type") == "agent_settled"
    asks, unsettled, compaction = [], [], None
    for number in range(1, 21):
        prompt_at = len(events.seen)
        process.stdin.write((json.dumps({"id": f"req-{number}", "type": "prompt", "message": f"round {number}"}) + "\n").encode())
        process.stdin.flush()
        hold = script.holds.get(number)
        released_at = None
        if hold:
            holding, release = hold
            if holding.wait(STUCK):
                asks.append(dict(send_ask(env, "l2-pi", "busy-text" if number == 10 else "busy-tool"), label=f"busy in round {number}"))
                hand_over(env, "l2-pi")
            released_at = events.drain()
            release.set()
        end_at = events.wait(settled, after=prompt_at)
        if end_at is None:
            unsettled.append(number)
            break
        done_text = any(closes(number, json.dumps(event)) for event in events.seen[prompt_at:end_at])
        if not done_text:
            unsettled.append(number)
        if released_at is not None:
            acked_in_run = any(event.get("type") == "tool_execution_start" and "amesh_ack" in json.dumps(event)
                               for event in events.seen[released_at:end_at])
            check(f"pi: the ask sent in round {number} is acked within the same run", acked_in_run,
                  str([event.get("type") for event in events.seen[released_at:end_at]][:30]))
        if number == 1:
            check("pi: the sender registers in the session's circle", register_sender(env).get("ok") is True)
        if number == 5:
            ask = dict(send_ask(env, "l2-pi", "idle"), label="while Pi is idle")
            asks.append(ask)
            run_at = events.wait(lambda event: event.get("type") == "agent_start", after=end_at + 1)
            check("pi: an ask to an idle session starts a run of its own", run_at is not None)
            if run_at is not None:
                events.wait(settled, after=run_at)
        if number == 12:
            # the seq is taken before the ask goes out: the host may run its turn, reminder and
            # all, before the sending command returns
            after = last_seq(model)
            deferred = dict(send_ask(env, "l2-pi", "defer"), label="put off to the next round", after=after)
            asks.append(deferred)
            run_at = events.wait(lambda event: event.get("type") == "agent_start", after=end_at + 1)
            done_at = events.wait(settled, after=run_at) if run_at is not None else None
            look = amesh_json(env, "peer", "wait", deferred["cid"], "--timeout-seconds", "0")
            check("pi: an ask the model puts off ends its run open", done_at is not None and look.get("open") is True,
                  json.dumps(look)[:300])
            # the user compacts the session while the ask is still open, and the summary drops it
            session = session_of(env, "l2-pi")
            compaction = compaction_begins(model, script)
            compact_at = len(events.seen)
            process.stdin.write((json.dumps({"id": "compact-1", "type": "compact"}) + "\n").encode())
            process.stdin.flush()
            answer_at = events.wait(lambda event: event.get("type") == "response" and event.get("command") == "compact"
                                    and event.get("id") == "compact-1", after=compact_at)
            answer = events.seen[answer_at] if answer_at is not None else {}
            compaction = compaction_ends(compaction, model, script, [deferred["cid"]], 12)
            check("pi: compact compacts the session", answer.get("success") is True,
                  f"{json.dumps(answer)[:300]}; {[event.get('type') for event in events.seen[compact_at:]][:16]}")
            check("pi: the session stays the one the hub holds through the compaction",
                  bool(session) and session_of(env, "l2-pi") == session, str(session))
    check("pi: all twenty rounds settle with the scripted reply", not unsettled,
          f"rounds {unsettled}; last events {[event.get('type') for event in events.seen[-12:]]}; stderr {b''.join(errors)[-300:]}")
    for ask in asks:
        await_ack(env, ask)
    check("pi: whoami answers with the session's peer id", sum("l2-pi" in output for output in script.outputs) >= 2,
          str(script.outputs[:3])[:400])
    if compaction is not None:
        check("pi: the session still holds after the turns that follow the compaction",
              session_of(env, "l2-pi") == session, str(session))
        check_named("pi", model, deferred, deferred["after"], compaction["from_seq"], allows_inbox=False)
        check_restored("pi", model, script, deferred, "l2-pi", compaction)
    check_asks("pi", model, script, asks, "l2-pi", env, 20, compaction=compaction)
    process.stdin.close()
    end(process)
    model.stop()
    stop_hub(env)


class PiLifecycleScript(Script):
    """A script that answers one round's first turn request with the error a host reads as a
    context overflow, so the host summarizes and retries that prompt. The failing request never
    reaches the base script, so its round has not started yet and the retry's ack steps come
    first. The window opens on that error and closes on the first tool-offering request after the
    summaries: that request is the retry, and it is where a compaction hands the asks still open
    back. An ask kept open stays out of the ack steps a new round would otherwise hand out."""

    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.overflow_on_round = None
        self.overflowed = 0
        self.still_open = []
        self.kept_open = set()

    def overflow(self, number, still_open):
        """the round whose next attempt fails, and the asks open when the host compacts"""
        self.overflow_on_round = number
        self.still_open = list(still_open)

    def settle_later(self, cid):
        """a round that starts from now on does not hand out an ack for this ask by itself"""
        self.kept_open.add(cid)

    def __call__(self, path, body):
        if self.kept_open:
            with self.lock:
                self.deferred = [pair for pair in self.deferred if pair[0] not in self.kept_open]
                self.steps = [step for step in self.steps
                              if not (step[0] == "amesh_ack"
                                      and step[1].get("correlation_id") in self.kept_open)]
        turn = path in ROUTES and bool(offered_tools(body))
        if self.compacting and turn:
            still_open, self.still_open = self.still_open, []
            self.end_compaction(still_open)
        if self.overflow_on_round is not None and turn and not self.compacting:
            latest = "\n".join(strings(latest_input(path, body)))
            if re.search(rf"\bround {self.overflow_on_round}\b", latest):
                self.overflow_on_round = None
                self.overflowed += 1
                self.begin_compaction()
                return Failure(413, {"error": {"message": "Request exceeds the maximum size",
                                                "type": "request_too_large"}})
        return super().__call__(path, body)


def overflow_window(model, began, round_number):
    """Where a compaction the host ran on its own began and ended. The summaries are the run of
    requests without tools that starts after began and stops at the first request that offers
    them: that request is the retry, and a side request after it is no part of the window"""
    summaries, started = [], False
    for entry in model.requests():
        if entry["seq"] <= began or entry["path"] not in ROUTES or not isinstance(entry["body"], dict):
            continue
        tools = offered_tools(entry["body"])
        if not started:
            if tools:
                continue
            started = True
        elif tools:
            break
        summaries.append(entry["seq"])
    return {"from_seq": max(began, summaries[0] - 1) if summaries else began, "began": time.time(),
            "to_seq": summaries[-1] if summaries else began, "round": round_number}


def pi_lifecycle_session():
    """WP3 (Pi): a context overflow that compacts and retries, a switch to another session, and two
    asks open at once"""
    pi = program("pi")
    if not pi:
        return
    home, env = profile_env("pi-life")
    script = PiLifecycleScript(holds={4})
    model = FakeModel(script, os.path.join(root, "pi-life-model.jsonl")).start()
    agent = os.path.join(home, ".pi", "agent")
    os.makedirs(agent)
    env["PI_CODING_AGENT_DIR"] = agent
    with open(os.path.join(agent, "models.json"), "w", encoding="utf-8") as f:
        json.dump({"providers": {"stub": {"baseUrl": f"http://127.0.0.1:{model.port}/v1", "api": "openai-completions",
                                          "apiKey": "not-a-real-key", "models": [{"id": "stub-model"}]}}}, f)
    # the summary really stands in for the rest, so a compaction can drop an ask's own turn
    with open(os.path.join(agent, "settings.json"), "w", encoding="utf-8") as f:
        json.dump({"compaction": {"keepRecentTokens": 50}}, f)
    peer = "l2-pi-life"
    code, _, err = run([exe, "setup", "pi", "--peer-id", peer], env)
    check("pi-life: amesh setup succeeds", code == 0, err[-300:])
    process, lines, errors = start([pi, "--mode", "rpc", "--provider", "stub", "--model", "stub-model",
                                    "--session-dir", os.path.join(home, "pi-sessions")], env)
    events = Events(lines)
    settled = lambda event: event.get("type") == "agent_settled"
    asks, compactions = [], []

    def send(number):
        """hand Pi one user round and return where its events start, without waiting"""
        at = len(events.seen)
        process.stdin.write((json.dumps({"id": f"req-{number}", "type": "prompt", "message": f"round {number}"})
                             + "\n").encode())
        process.stdin.flush()
        return at

    def wait_settle(at):
        return events.wait(settled, after=at)

    def prompt(number):
        at = send(number)
        return at, wait_settle(at)

    def run_after(index):
        """the run an ask starts on an idle session, waited for its settle"""
        at = events.wait(lambda event: event.get("type") == "agent_start", after=index + 1)
        return events.wait(settled, after=at) if at is not None else None

    def put_off(label):
        """an ask whose text leaves the model to put it off, open after its run. The window its
        reminders are looked for in opens before the ask goes out: the host may run its turn,
        reminder and all, before the command that sends the ask returns"""
        after = last_seq(model)
        ask = dict(send_ask(env, peer, label), label=label, after=after)
        asks.append(ask)
        return ask

    def open_ask(ask):
        return amesh_json(env, "peer", "wait", ask["cid"], "--timeout-seconds", "0").get("open") is True

    def new_input(entry):
        return "\n".join(strings(latest_input(entry["path"], entry["body"])))

    def where_restored(start, stop, cids):
        """the requests between two seqs that name an ask of cids whole, with its marker"""
        found = []
        for entry in model.requests():
            if not start < entry["seq"] <= stop or entry["path"] not in ROUTES:
                continue
            for row in pending_rows(new_input(entry)):
                if row.get("correlation_id") in cids and "text" in row:
                    found.append((entry["seq"], row))
        return found

    def settled_without_debt(name, closed):
        """the hub owes the session nothing and each ask closed once with its own nonce"""
        deadline = time.monotonic() + STUCK
        row = {}
        while time.monotonic() < deadline:
            row = next((row for row in snapshot(env).get("peers") or [] if row.get("peer_id") == peer), {})
            if row.get("queued") == 0:
                break
            time.sleep(0.25)
        check(f"{name}: the hub owes the session nothing", row.get("queued") == 0, str(row)[:300])
        for ask in closed:
            result = ask.get("result") or {}
            check(f"{name}: ask {ask['label']} closes with the ack of its own nonce",
                  result.get("open") is False and result.get("reply") == f"got {ask['nonce']}"
                  and result.get("closed_by") == "recipient", json.dumps(result)[:300])
        check(f"{name}: no ask is shown to the model twice", not script.duplicates,
              "; ".join(script.duplicates[:6]))

    try:
        first_at, first_end = prompt(1)
        check("pi-life: round 1 settles", first_end is not None,
              f"{[event.get('type') for event in events.seen[first_at:]][:12]}")
        check("pi-life: the sender registers in the session's circle", register_sender(env).get("ok") is True)

        # 1. one ask put off, then a context overflow: the host summarizes and retries that prompt
        deferred = put_off("defer overflow")
        run_end = run_after(first_end if first_end is not None else len(events.seen))
        check("pi-life: the ask sent to the idle session runs and leaves the ask open",
              run_end is not None and deferred["cid"] in script.handled and open_ask(deferred),
              f"{[event.get('type') for event in events.seen[-12:]]}")
        began = last_seq(model)
        script.overflow(2, [deferred["cid"]])
        second_at, second_end = prompt(2)
        compactions.append(overflow_window(model, began, 2))
        settled_at = last_seq(model)
        check("pi-life: the overflowing request is answered with the error a host compacts on",
              script.overflowed == 1, f"overflowed {script.overflowed}")
        check("pi-life: the host summarizes after the error and the retried round settles",
              script.summaries >= 1 and second_end is not None,
              f"summaries {script.summaries}; {[event.get('type') for event in events.seen[second_at:]][:16]}")
        retried = first_turn_request(model, compactions[0]["to_seq"])
        retried_text = new_input(retried) if retried else ""
        check("pi-life: the retried round carries the prompt the user sent",
              "round 2" in retried_text, retried_text[-300:])
        rows = [row for row in pending_rows(retried_text) if "text" in row
                and row.get("correlation_id") == deferred["cid"]]
        check("pi-life: the retried request hands the open ask back once, whole and marked restored",
              len(rows) == 1 and rows[0].get("text") == deferred["nonce"]
              and "context restored" in str(rows[0].get("status", "")),
              f"rows {json.dumps(rows)[:300]}; elsewhere {where_restored(compactions[0]['to_seq'], settled_at, {deferred['cid']})}")
        check("pi-life: the retried request carries the mesh's rules again",
              f"you are {peer} in circle" in retried_text, retried_text[-400:])
        check("pi-life: the script saw the restored ask in the retried request",
              script.restored == [deferred["cid"]], str(script.restored))
        check_named("pi-life", model, deferred, deferred["after"], compactions[0]["from_seq"], allows_inbox=False)
        await_ack(env, deferred)
        check_asks("pi-life", model, script, [deferred], peer, env, 2, compaction=compactions[0])

        # 2. two asks open at once: one list naming both, and the next overflow hands each back once
        third_at, third_end = prompt(3)
        check("pi-life: round 3 settles", third_end is not None,
              f"{[event.get('type') for event in events.seen[third_at:]][:12]}")
        holding, release = script.holds[4]
        fourth_at = send(4)
        held = holding.wait(STUCK)
        check("pi-life: the round that carries two asks reaches the model call it holds", held,
              f"{[event.get('type') for event in events.seen[fourth_at:]][:16]}")
        if not held:
            return
        one, two = put_off("defer two one"), put_off("defer two two")
        hand_over(env, peer)
        release.set()
        fourth_end = wait_settle(fourth_at) if held else None
        check("pi-life: the round that carried two asks settles with both still open",
              held and fourth_end is not None and {one["cid"], two["cid"]} <= script.handled
              and all(open_ask(ask) for ask in (one, two)),
              f"held {held}; {[event.get('type') for event in events.seen[fourth_at:]][:16]}")
        began = last_seq(model)
        restored_before = list(script.restored)
        summaries_before = script.summaries
        script.overflow(5, [one["cid"], two["cid"]])
        fifth_at, fifth_end = prompt(5)
        compactions.append(overflow_window(model, began, 5))
        check("pi-life: the second overflow is answered once, summarizes again and its round settles",
              script.overflowed == 2 and script.summaries > summaries_before and fifth_end is not None,
              f"overflowed {script.overflowed}, summaries {summaries_before} -> {script.summaries}; "
              f"{[event.get('type') for event in events.seen[fifth_at:]][:16]}")
        for ask in (one, two):
            check_named("pi-life", model, ask, ask["after"], compactions[1]["from_seq"], allows_inbox=False)
        exact = [{"correlation_id": ask["cid"], "from_peer": "l2-sender"} for ask in (one, two)]
        together = []
        for entry in model.requests():
            if entry["seq"] >= compactions[1]["from_seq"] or entry["path"] not in ROUTES:
                continue
            text = new_input(entry)
            lists = list(section_lists(PENDING, text))
            if not any(len(rows) == len(exact) and all(row in rows for row in exact) for rows in lists):
                continue
            shorthand = sum(1 for rows in lists
                            if any(set(row) == {"correlation_id", "from_peer"} for row in rows))
            together.append((entry["seq"], shorthand, text.count(READ_BACK)))
        check("pi-life: both open asks appear in one list, and a request's shorthand lists carry one instruction each",
              bool(together) and all(shorthand == instructions for _, shorthand, instructions in together),
              str(together)[:300])
        want = {one["cid"], two["cid"]}
        retried = first_turn_request(model, compactions[1]["to_seq"])
        retried_text = new_input(retried) if retried else ""
        rows = [row for row in pending_rows(retried_text) if "text" in row
                and row.get("correlation_id") in want]
        for ask in (one, two):
            mine = [row for row in rows if row.get("correlation_id") == ask["cid"]]
            check(f"pi-life: the retried request hands the ask of {ask['label']} back once, whole and marked restored",
                  len(mine) == 1 and mine[0].get("text") == ask["nonce"]
                  and "context restored" in str(mine[0].get("status", "")), str(mine)[:300])
        check("pi-life: the retried request after the second compaction carries the mesh's rules again",
              f"you are {peer} in circle" in retried_text, retried_text[-400:])
        check("pi-life: the script saw both asks come back in the retried request",
              sorted(script.restored[len(restored_before):]) == sorted(want),
              str(script.restored[len(restored_before):]))
        for ask in (one, two):
            await_ack(env, ask)
        settled_without_debt("pi-life", [one, two])

        # 3. a switch of sessions: the hub closes what the old session still owed, and an ask sent
        #    after the switch is delivered and settled on its own
        gate = put_off("defer switch")
        script.settle_later(gate["cid"])
        run_end = run_after(fifth_end if fifth_end is not None else len(events.seen))
        check("pi-life: the ask meant for the switch is shown in the old session and still open",
              run_end is not None and gate["cid"] in script.handled and open_ask(gate))
        old_session = session_of(env, peer)
        before_switch = last_seq(model)
        switch_at = len(events.seen)
        process.stdin.write((json.dumps({"id": "switch-1", "type": "new_session"}) + "\n").encode())
        process.stdin.flush()
        answer_at = events.wait(lambda event: event.get("type") == "response"
                                and event.get("command") == "new_session", after=switch_at)
        answer = events.seen[answer_at] if answer_at is not None else {}
        check("pi-life: the session switches",
              answer.get("success") is True and not (answer.get("data") or {}).get("cancelled"),
              json.dumps(answer)[:300])
        # the switch registers the new session with the hub on its own: only then is the ask of the
        # old one closed, and only then can a prompt be asked what the new session is owed
        deadline = time.monotonic() + STUCK
        while time.monotonic() < deadline and session_of(env, peer) in (None, old_session):
            time.sleep(0.2)
        sixth_at, sixth_end = prompt(6)
        check("pi-life: the round in the new session settles", sixth_end is not None,
              f"{[event.get('type') for event in events.seen[sixth_at:]][:16]}")
        check("pi-life: the hub holds the session that replaced the old one",
              bool(session_of(env, peer)) and session_of(env, peer) != old_session,
              f"{old_session} -> {session_of(env, peer)}")
        closed = await_ack(env, gate)
        check("pi-life: a session switch closes the ask the old one still owed, as failed, and says why",
              closed.get("open") is False and closed.get("failed") is True
              and closed.get("closed_by") == "hub" and "session was replaced" in str(closed.get("reply", "")),
              json.dumps(closed)[:300])
        sender = amesh_json(env, "peer", "asks", "--peer-id", "l2-sender")
        acks = [row for row in sender.get("inbox") or []
                if row.get("correlation_id") == gate["cid"] and row.get("type") == "ack"]
        check("pi-life: the sender holds exactly one ack for it, marked failed, and says why",
              len(acks) == 1 and acks[0].get("failed") is True
              and "session was replaced" in str(acks[0].get("message", "")), json.dumps(acks)[:300])
        fresh = put_off("defer after switch")
        run_end = run_after(sixth_end if sixth_end is not None else len(events.seen))
        check("pi-life: an ask sent after the switch reaches the new session",
              run_end is not None and fresh["cid"] in script.handled and open_ask(fresh))
        seventh_at, seventh_end = prompt(7)
        check("pi-life: the round after it settles", seventh_end is not None,
              f"{[event.get('type') for event in events.seen[seventh_at:]][:16]}")
        result = await_ack(env, fresh)
        check("pi-life: the ask sent after the switch closes with the ack of its own nonce",
              result.get("open") is False and result.get("reply") == f"got {fresh['nonce']}"
              and result.get("closed_by") == "recipient" and result.get("to_peer_id") == peer,
              json.dumps(result)[:300])
        # every request the new session made, its history and its reminders alike: the ask the
        # switch closed is in neither
        quiet = [entry["seq"] for entry in model.requests() if entry["seq"] > before_switch
                 and entry["path"] in ROUTES and isinstance(entry["body"], dict)
                 and (gate["nonce"] in "\n".join(strings(entry["body"]))
                      or gate["cid"] in "\n".join(strings(entry["body"])))]
        check("pi-life: the whole new session, history and reminders, shows neither the closed ask's text nor its id",
              not quiet, str(quiet))
        check("pi-life: no ask is shown to the model twice", not script.duplicates,
              "; ".join(script.duplicates[:6]))
    finally:
        script.holds[4][1].set()
        process.stdin.close()
        end(process)
        model.stop()
        stop_hub(env)


def pi_bound_session():
    """WP5 (Pi): a hub restarted while an ask it showed is open forgets that it showed it, so the
    next turn is handed the ask whole once more, the at-least-once the design accepts, and the
    reminders after that name it alone again, the same boundary WP4 measured on Claude Code"""
    pi = program("pi")
    if not pi:
        return
    home, env = profile_env("pi-bound")
    script = PiRestartScript(release_at=4)
    model = FakeModel(script, os.path.join(root, "pi-bound-model.jsonl")).start()
    agent = os.path.join(home, ".pi", "agent")
    os.makedirs(agent)
    env["PI_CODING_AGENT_DIR"] = agent
    with open(os.path.join(agent, "models.json"), "w", encoding="utf-8") as f:
        json.dump({"providers": {"stub": {"baseUrl": f"http://127.0.0.1:{model.port}/v1", "api": "openai-completions",
                                          "apiKey": "not-a-real-key", "models": [{"id": "stub-model"}]}}}, f)
    peer = "l2-pi-bound"
    code, _, err = run([exe, "setup", "pi", "--peer-id", peer], env)
    check("pi-bound: amesh setup succeeds", code == 0, err[-300:])
    process, lines, errors = start([pi, "--mode", "rpc", "--provider", "stub", "--model", "stub-model",
                                    "--session-dir", os.path.join(home, "pi-sessions")], env)
    events = Events(lines)
    settled = lambda event: event.get("type") == "agent_settled"

    def prompt(number):
        at = len(events.seen)
        process.stdin.write((json.dumps({"id": f"req-{number}", "type": "prompt", "message": f"round {number}"})
                             + "\n").encode())
        process.stdin.flush()
        return at, events.wait(settled, after=at)

    def run_after(index):
        """the run an ask starts on an idle session, waited for its settle"""
        at = events.wait(lambda event: event.get("type") == "agent_start", after=index + 1)
        return events.wait(settled, after=at) if at is not None else None

    try:
        first_at, first_end = prompt(1)
        check("pi-bound: round 1 settles", first_end is not None,
              f"{[event.get('type') for event in events.seen[first_at:]][:12]}")
        check("pi-bound: the sender registers in the session's circle", register_sender(env).get("ok") is True)
        # the ask the model puts off: taken, shown whole once, and still open when the hub goes
        after = last_seq(model)
        ask = dict(send_ask(env, peer, "defer"), label="put off across a hub restart", after=after)
        run_end = run_after(first_end if first_end is not None else len(events.seen))
        look = amesh_json(env, "peer", "wait", ask["cid"], "--timeout-seconds", "0")
        check("pi-bound: the ask sent to the idle session runs and leaves the ask open",
              run_end is not None and ask["cid"] in script.handled and look.get("open") is True,
              f"{[event.get('type') for event in events.seen[-12:]]}; {json.dumps(look)[:200]}")
        listed = amesh_json(env, "peer", "asks", "--peer-id", peer)
        row = next((row for row in (listed.get("asks") or []) if row.get("correlation_id") == ask["cid"]), {})
        check("pi-bound: the hub has the ask shown when it restarts", row.get("shown") is True,
              json.dumps(row)[:300])
        # the shorthand the hub's own memory already supported, and the session the ask belongs
        # to: both recorded before any of the restart
        check_named("pi-bound", model, ask, ask["after"], before_restart := last_seq(model), allows_inbox=False)
        session = session_of(env, peer)
        check("pi-bound: the hub holds a session for the peer", bool(session), str(session))
        # the restart itself: what the hub kept in memory is gone
        old, new, answered = restart_hub(env)
        check("pi-bound: the hub restarts as another process that answers",
              bool(old) and bool(new) and not (old & new) and answered,
              f"before {old}, after {new}, answered {answered}")
        check("pi-bound: the hub holds the same session after the restart",
              session_of(env, peer) == session, str(session_of(env, peer)))
        # the whole text only counts from the moment the new hub answered: anything shown in the
        # stop-and-start window, even while the old hub still ran, keeps the ordinary duplicate
        # treatment, so it cannot stand in for a handing the new hub never made
        after_restart = last_seq(model)
        script.watch_for([ask["cid"]])
        second_at, second_end = prompt(2)
        check("pi-bound: the round after the restart settles", second_end is not None,
              f"{[event.get('type') for event in events.seen[second_at:]][:16]}")
        # the copy it is handed back: whole, once, in a list, never as its own message again. The
        # count is over what each request newly carries: the copy kept in a later request's
        # history is that same handing, and the ask's own delivery belongs to before the restart
        def whole_handed(start):
            found = []
            for entry in model.requests():
                if entry["seq"] <= start or entry["path"] not in ROUTES or not isinstance(entry["body"], dict):
                    continue
                latest = "\n".join(strings(latest_input(entry["path"], entry["body"])))
                rows = [row for row in pending_rows(latest) if row.get("correlation_id") == ask["cid"] and "text" in row]
                raw = [cid for cid, _, form in peer_asks(latest) if form == "message" and cid == ask["cid"]]
                if rows or raw:
                    found.append((entry["seq"], rows, raw))
            return found

        handed = whole_handed(after_restart)
        check("pi-bound: the restarted hub hands the open ask back whole once, in a list",
              len(handed) == 1 and len(handed[0][1]) == 1 and str(handed[0][1][0].get("text", "")).strip() == ask["nonce"]
              and not handed[0][2] and script.restored == [ask["cid"]],
              f"handed {[(seq, [str(r.get('text')) for r in rows], raw) for seq, rows, raw in handed]}; "
              f"restored {script.restored}")
        re_shown = handed[0][0] if len(handed) == 1 and len(handed[0][1]) == 1 else after_restart
        # the reminders after that name it alone again: the shown report found the new hub
        third_at, third_end = prompt(3)
        check("pi-bound: the round the reminders go back to names settles", third_end is not None,
              f"{[event.get('type') for event in events.seen[third_at:]][:16]}")
        fourth_at, fourth_end = prompt(4)
        check("pi-bound: the release round settles", fourth_end is not None,
              f"{[event.get('type') for event in events.seen[fourth_at:]][:16]}")
        check_named("pi-bound", model, ask, re_shown, last_seq(model), allows_inbox=False)
        await_ack(env, ask)
        # the whole window once more, and whole request bodies this time: the restored copy may
        # sit in one request's history, but no request may carry a second copy of the text, or a
        # second raw delivery of the ask's own message, past the last assistant message or not
        again = whole_handed(after_restart)
        doubled = []
        for entry in model.requests():
            if entry["seq"] <= after_restart or entry["path"] not in ROUTES or not isinstance(entry["body"], dict):
                continue
            body = "\n".join(strings(entry["body"]))
            texts = sum(1 for row in pending_rows(body) if row.get("correlation_id") == ask["cid"] and "text" in row)
            raws = sum(1 for cid, _, form in peer_asks(body) if form == "message" and cid == ask["cid"])
            if texts > 1 or raws > 1:
                doubled.append((entry["seq"], texts, raws))
        check("pi-bound: no request after the restart carries the restored text or the ask's own message twice",
              not doubled, f"doubled {doubled}")
        check("pi-bound: the whole window after the restart hands the open ask back whole exactly once",
              len(again) == 1 and again == handed, f"handed {[(seq, len(rows), raw) for seq, rows, raw in again]}")
        told = amesh_json(env, "peer", "asks", "--peer-id", "l2-sender")
        acks = [record for record in (told.get("inbox") or []) if isinstance(record, dict)
                and record.get("type") == "ack" and record.get("correlation_id") == ask["cid"]]
        check("pi-bound: the asker is told once, of the answer and its own nonce",
              len(acks) == 1 and acks[0].get("failed") is False
              and str(acks[0].get("message") or acks[0].get("text") or "") == f"got {ask['nonce']}",
              json.dumps(acks)[:300])
        check("pi-bound: the hub holds the same session at the end",
              session_of(env, peer) == session, str(session_of(env, peer)))
        check_asks("pi-bound", model, script, [ask], peer, env, 4, sender_inbox=told)
    finally:
        process.stdin.close()
        end(process)
        model.stop()
        stop_hub(env)


def opencode_session():
    """six rounds of one OpenCode session on a real `opencode serve`, one `opencode run --server`
    per round: whoami, one ask while the session is idle between rounds and one while a closing
    text is held"""
    opencode = program("opencode")
    if not opencode:
        return
    home, env = profile_env("opencode")
    script = Script(whoami_rounds={1}, holds={4})
    model = FakeModel(script, os.path.join(root, "opencode-model.jsonl")).start()
    config = os.path.join(home, ".config", "opencode")
    os.makedirs(config)
    with open(os.path.join(config, "opencode.json"), "w", encoding="utf-8") as f:
        json.dump({"$schema": "https://opencode.ai/config.json", "model": "stub/stub-model",
                   "providers": {"stub": {"name": "Stub", "package": "@opencode/ai/providers/openai-compatible",
                                          "settings": {"baseURL": f"http://127.0.0.1:{model.port}/v1"},
                                          "models": {"stub-model": {"name": "Stub Model",
                                                                    "limit": {"context": 128000, "output": 8192},
                                                                    "capabilities": {"tools": True, "input": ["text"],
                                                                                     "output": ["text"]}}}}}}, f)
    code, _, err = run([exe, "setup", "opencode"], env)
    check("opencode: amesh setup succeeds", code == 0, err[-300:])
    env["OPENCODE_PASSWORD"] = "not-a-real-password"
    port = free_port()
    server, _, server_errors = start([opencode, "serve", "--hostname", "127.0.0.1", "--port", str(port)], env)
    url = f"http://127.0.0.1:{port}"
    deadline = time.monotonic() + STUCK
    while time.monotonic() < deadline and server.poll() is None:
        try:
            socket.create_connection(("127.0.0.1", port), timeout=1).close()
            break
        except OSError:
            time.sleep(0.2)
    session, peer_id, asks, unfinished = None, None, [], []
    for number in range(1, 7):
        argv = [opencode, "run", "--server", url, "--format", "json"] + (["-s", session] if session else []) + [f"round {number}"]
        process = subprocess.Popen(argv, env=env, cwd=work, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, start_new_session=not windows)
        started.append(process)
        hold = script.holds.get(number)
        if hold:
            holding, release = hold
            if holding.wait(STUCK):
                asks.append(dict(send_ask(env, peer_id, "busy"), label=f"busy in round {number}"))
                hand_over(env, peer_id)
            release.set()
        try:
            out, err = process.communicate(timeout=STUCK)
        except subprocess.TimeoutExpired:
            end(process)
            out, err = process.communicate()
        out, err = out.decode(errors="replace"), err.decode(errors="replace")
        events = [json.loads(line) for line in out.splitlines() if line.startswith("{")]
        session = session or next((event.get("sessionID") for event in events if event.get("sessionID")), None)
        if process.returncode != 0 or not closes(number, out):
            unfinished.append((number, process.returncode, out[-300:], err[-300:]))
            break
        if number == 1:
            peer_id = next((peer.get("peer_id") for peer in peers(env) if peer.get("backend") == "opencode"), None)
            check("opencode: the session registers with the hub", peer_id is not None, str(peers(env)))
            check("opencode: the sender registers in the session's circle", register_sender(env).get("ok") is True)
        if number == 2:
            asks.append(dict(send_ask(env, peer_id, "idle"), label="while the session is idle"))
            await_ack(env, asks[-1])
        if hold and asks:
            check("opencode: the ask sent while busy is acked inside the same run",
                  "amesh_ack" in out and asks[-1]["cid"] in out, out[-600:])
    check("opencode: all six rounds end with the scripted reply", not unfinished,
          f"{unfinished}; server stderr {b''.join(server_errors)[-300:]}")
    for ask in asks:
        await_ack(env, ask)
    check("opencode: whoami answers with the session's peer id", bool(peer_id) and any(peer_id in output for output in script.outputs),
          str(script.outputs[:3])[:400])
    check_asks("opencode", model, script, asks, peer_id, env, 6)
    end(server)
    model.stop()
    stop_hub(env)


class HoldingScript(Script):
    """a model that keeps every ask it puts off open until round release_at, and can be told that
    the next turn request may hand an open ask whole once more in a pending list
    (allow_once_more). A hub restart compacts nothing, so an ask's own message handed again in
    that request is a second showing, unlike a message a host keeps through a compaction"""

    def __init__(self, release_at, **kwargs):
        super().__init__(**kwargs)
        self.release_at = release_at
        self.restarted = False
        self.call_lock = threading.Lock()

    def allow_once_more(self, cids):
        with self.lock:
            self.restorable = set(cids) & self.handled
            self.rebuilt = True
            self.restarted = True

    def shown(self, new_text, side, rebuilt=False):
        restarted = bool(rebuilt and self.restarted)
        if restarted:
            self.restarted = False
            for cid, _, form in peer_asks(new_text):
                if form == "message" and cid in self.handled:
                    self.duplicates.append(f"{cid}'s own message handed again after the hub restart")
        # a restart may hand the text back as an inbox record; a real compaction may not
        self.inbox_restore = restarted
        try:
            return super().shown(new_text, side, rebuilt=rebuilt)
        finally:
            self.inbox_restore = False

    def __call__(self, path, body):
        rounds = [int(n) for n in re.findall(r"\bround (\d+)\b", "\n".join(strings(latest_input(path, body))))]
        # one call at a time: a second request must not find the held asks stashed away
        with self.call_lock:
            with self.lock:
                kept = None
                if rounds and max(rounds) < self.release_at:
                    kept, self.deferred = self.deferred, []
            try:
                return super().__call__(path, body)
            finally:
                if kept is not None:
                    with self.lock:
                        self.deferred = kept + self.deferred


def restart_hub(env):
    """stops the profile's hub and starts it again the way amesh starts one on demand: what the
    hub keeps in memory is gone, what it keeps on disk stays. Returns the listening pids before
    and after"""
    before = set(listing for listing in listening_pids(env["AMESH_BIND"]) if same_file(program_of(listing), exe))
    stop_hub(env)
    start([exe, "serve"], env)
    deadline, answered = time.monotonic() + STUCK, False
    while time.monotonic() < deadline and not answered:
        answered = bool(snapshot(env).get("peers"))
        if not answered:
            time.sleep(0.2)
    after = set(listing for listing in listening_pids(env["AMESH_BIND"]) if same_file(program_of(listing), exe))
    return before, after, answered


def claude_round(process, events, number):
    """one user round over stream-json: where it began, where its result is, and whether the
    scripted closing text names it"""
    sent_at = events.drain()
    send_user(process, f"round {number}")
    end_at = events.wait(lambda event: event.get("type") == "result", after=sent_at)
    closed = end_at is not None and any(event.get("type") == "assistant" and closes(number, json.dumps(event))
                                        for event in events.seen[sent_at:end_at + 1])
    return sent_at, end_at, closed


class PiRestartScript(HoldingScript):
    """holds the put-off ask like HoldingScript, and recognizes the copy a restarted hub hands
    back: a Pi reminder reaches the model in the turn's own continuation, so the rebuilt flags
    land on the request that actually carries the whole row, not on a clock"""

    def __init__(self, release_at):
        super().__init__(release_at)
        self.watch = set()
        self.handed = False
        # re-entrant: the watch decision and the whole call it decides for share one lock, so a
        # request in flight cannot consume the flags between them
        self.call_lock = threading.RLock()

    def watch_for(self, cids):
        with self.lock:
            self.watch = set(cids)

    def __call__(self, path, body):
        with self.call_lock:
            # only a real turn request can raise the flags: a side call carries no reminder, and
            # one that somehow did must not spend the flags on its own input
            if (not self.handed and self.watch and path in ROUTES
                    and isinstance(body, dict) and offered_tools(body)):
                latest = "\n".join(strings(latest_input(path, body)))
                with self.lock:
                    if not self.handed and any(row.get("correlation_id") in self.watch and "text" in row
                                               for row in pending_rows(latest)):
                        # the copy the restarted hub hands back arrives in this request: its own
                        # shown() call counts it as the one restore
                        self.handed = True
                        self.restorable = self.watch & self.handled
                        self.rebuilt = True
                        self.restarted = True
            return super().__call__(path, body)


def boundaries_session():
    """WP4: two boundaries of handing an ask whole once, on Claude Code. A hub restarted while an
    ask it showed is open forgets that it showed it, so the next turn is handed the ask whole once
    more, the at-least-once the design accepts, and the reminders after that name it alone again.
    An ask belongs to the session it was handed to: when a new session takes the peer's name, the
    hub closes the old session's open ask as failed, so its asker hears back instead of waiting,
    and the new session is never handed it; a new ask to the new session goes as any other"""
    home, env = profile_env("boundaries")
    script = HoldingScript(release_at=5)
    host = start_claude("boundaries", home, env, script, "l2-bound")
    if not host:
        return
    model, process, events, errors = host
    result = lambda event: event.get("type") == "result"
    unfinished = []
    _, end_at, closed = claude_round(process, events, 1)
    if not closed:
        unfinished.append(1)
    check("boundaries: the sender registers in the session's circle", register_sender(env).get("ok") is True)
    # an ask the model keeps open across the restart
    after = last_seq(model)
    kept = dict(send_ask(env, "l2-bound", "defer"), label="kept open across a hub restart", after=after)
    started_at = events.wait(lambda event: event.get("type") == "assistant" and kept["cid"] in json.dumps(event),
                             after=end_at or 0)
    ended_at = events.wait(result, after=started_at) if started_at is not None else None
    look = amesh_json(env, "peer", "wait", kept["cid"], "--timeout-seconds", "0")
    check("boundaries: an ask the model puts off ends its turn open", ended_at is not None and look.get("open") is True,
          json.dumps(look)[:300])
    if not claude_round(process, events, 2)[2]:
        unfinished.append(2)
    before_restart = last_seq(model)
    check_named("boundaries: before the restart,", model, kept, after, before_restart)
    old, new, answered = restart_hub(env)
    check("boundaries: the hub restarts as another process and answers", bool(old) and bool(new) and not (old & new)
          and answered, f"before {old}, after {new}, answered its snapshot within 15 s: {answered}")
    script.allow_once_more([kept["cid"]])
    if not claude_round(process, events, 3)[2]:
        unfinished.append(3)
    entry = check_handed_back("boundaries", model, script, kept, before_restart)
    re_shown = entry["seq"] if entry else before_restart
    if not claude_round(process, events, 4)[2]:
        unfinished.append(4)
    check_named("boundaries: after the restart showed it again,", model, kept, re_shown, last_seq(model))
    if not claude_round(process, events, 5)[2]:
        unfinished.append(5)
    await_ack(env, kept)
    # a second ask, still open when the session ends and a new one takes the peer's name
    moved_after, seen_before = last_seq(model), events.drain()
    moved = dict(send_ask(env, "l2-bound", "defer"), label="open when a new session takes the name", after=moved_after)
    started_at = events.wait(lambda event: event.get("type") == "assistant" and moved["cid"] in json.dumps(event),
                             after=seen_before)
    ended_at = events.wait(result, after=started_at) if started_at is not None else None
    handed_old = [entry["seq"] for entry in model.requests() if entry["seq"] > moved_after
                  and moved["nonce"] in "\n".join(strings(entry["body"]))]
    look = amesh_json(env, "peer", "wait", moved["cid"], "--timeout-seconds", "0")
    check("boundaries: the first session is handed the second ask and leaves it open",
          ended_at is not None and moved["cid"] in script.handled and bool(handed_old) and look.get("open") is True,
          f"turn {started_at}->{ended_at}; handled {moved['cid'] in script.handled}; requests {handed_old}; {json.dumps(look)[:200]}")
    old_session = session_of(env, "l2-bound")
    check("boundaries: rounds before the new session end with the scripted reply", not unfinished,
          f"rounds {unfinished}; stderr {b''.join(errors)[-300:]}")
    sessions_before = {event.get("session_id") for event in events.seen if result(event)}
    quit_claude(process)
    check("boundaries: the first session ends", process.poll() is not None)
    second = HoldingScript(release_at=2)
    host = start_claude("boundaries", home, env, second, "l2-bound")
    if not host:
        return
    model2, process2, events2, errors2 = host
    _, _, closed1 = claude_round(process2, events2, 1)
    fresh = dict(send_ask(env, "l2-bound", "fresh"), label="sent to the new session")
    await_ack(env, fresh)
    # the turn the ask started ends after its ack; the next round goes once its result is in
    acked = events2.wait(lambda event: event.get("type") == "assistant" and "amesh_ack" in json.dumps(event)
                         and fresh["cid"] in json.dumps(event))
    if acked is not None:
        events2.wait(lambda event: event.get("type") == "result", after=acked)
    _, _, closed2 = claude_round(process2, events2, 2)
    await_ack(env, moved)
    new_session = session_of(env, "l2-bound")
    check("boundaries: the new session takes the peer's name",
          bool(old_session) and bool(new_session) and new_session != old_session
          and new_session in {event.get("session_id") for event in events2.seen if result(event)},
          f"old {old_session}, new {new_session}")
    result_row = moved.get("result") or {}
    check("boundaries: the old session's open ask closes as failed when a new session takes the name",
          result_row.get("open") is False and result_row.get("failed") is True and result_row.get("closed_by") == "hub"
          and "session was replaced" in str(result_row.get("reply")), json.dumps(result_row)[:300])
    shown_to_new = sum(moved["nonce"] in "\n".join(strings(entry["body"])) or moved["cid"] in "\n".join(strings(entry["body"]))
                       for entry in model2.requests() if isinstance(entry["body"], dict))
    check("boundaries: the new session is never handed the old session's ask, whole or by id", shown_to_new == 0,
          f"{shown_to_new} requests carry it")
    check("boundaries: the new session's rounds end with the scripted reply", closed1 and closed2,
          f"stderr {b''.join(errors2)[-300:]}")
    check("boundaries: the first session's turns stayed in one session", len(sessions_before) == 1, str(sessions_before))
    told = amesh_json(env, "peer", "asks", "--peer-id", "l2-sender")
    acks = [record for record in (told.get("inbox") or []) if record.get("type") == "ack"] if isinstance(told, dict) else []
    by_cid = {ask["cid"]: [record for record in acks if record.get("correlation_id") == ask["cid"]] for ask in (kept, moved, fresh)}
    check("boundaries: the asker is told once of each ask: two answers and one failure for the session that went",
          all(len(records) == 1 for records in by_cid.values())
          and by_cid[moved["cid"]][0].get("failed") is True and "session was replaced" in str(by_cid[moved["cid"]][0].get("message"))
          and all(by_cid[ask["cid"]][0].get("failed") is False and by_cid[ask["cid"]][0].get("message") == f"got {ask['nonce']}"
                  for ask in (kept, fresh)),
          json.dumps({cid: [record.get("message") or record.get("text") for record in records] for cid, records in by_cid.items()})[:500])
    check_asks("boundaries (first session)", model, script, [kept], "l2-bound", env, 5, sender_inbox=told)
    check_asks("boundaries (new session)", model2, second, [fresh], "l2-bound", env, 2, sender_inbox=told)
    quit_claude(process2)
    model.stop()
    model2.stop()
    stop_hub(env)


# how long a host's end is watched for the hub to still answer: a hub that died with its host
# goes silent at once, so a short window settles it, while the host's own teardown — a process
# group kill, a job close — lands well inside it
LIFETIME_WINDOW_SECS = 3


def hub_identity(env):
    """the pids of this run's hub on the profile's port, and the epoch it answers with, read
    directly so a hub that went away is not started back"""
    pids = sorted(pid for pid in listening_pids(env["AMESH_BIND"]) if same_file(program_of(pid), exe))
    return pids, snapshot(env).get("hub_epoch")


def hub_starter(pids):
    """who started the hub, as far as the process table still shows it: the starter leaves the
    hub's process tree behind, so a live parent is the exception worth naming and a gone one is
    itself evidence of the detach"""
    if windows:
        return "not visible on Windows"
    if not pids:
        return "no pid"
    try:
        out = subprocess.run(["ps", "-o", "ppid=", "-p", str(pids[0])], capture_output=True, text=True).stdout.split()
        ppid = out[0] if out else ""
        parent = (subprocess.run(["ps", "-o", "command=", "-p", ppid], capture_output=True, text=True).stdout.strip()
                  if ppid else "")
        return f"ppid {ppid or 'gone'} ({parent[:70] or 'gone'})"
    except (OSError, IndexError):
        return "unknown"


def hub_lifetime_session(graceful=False):
    """WP7: the hub a host's own amesh component starts outlives that host. Each host runs in a
    profile of its own with no hub running, its component starts one, and after the host's end
    the same pid and epoch still answer: a hub caught in the host's process tree or job would go
    with it. On Windows, Codex's MCP job keeps the hub it starts; check its warning and
    the recommended independent background hub instead. WP9 uses the same checks with
    orderly stdin EOF and adds a shared hub."""
    name = "hub-lifetime2" if graceful else "hub-lifetime"
    profile = "hub-life2" if graceful else "hub-life"
    pin = "l2-life2" if graceful else "l2-life"

    def none_running(env, host):
        pids, epoch = hub_identity(env)
        check(f"{name}: no hub runs for {host} before it starts", not pids and not epoch,
              f"pids {pids}, epoch {epoch}")

    def registered(env, **match):
        """the host's own report: its peer row in the hub it started"""
        deadline = time.monotonic() + STUCK
        row = None
        while time.monotonic() < deadline:
            row = next((row for row in peers(env) if all(row.get(key) == value for key, value in match.items())), None)
            if row:
                break
            time.sleep(0.2)
        return row

    def watch_outlives(env, host, starter, before, outside=False):
        """the hub the host's amesh component started still answers after the host's end, same
        pids and same epoch, for the whole observation window. The identity the window compares
        against must itself be present: an empty one would match a hub that was never there,
        so it fails the window as well as its own check"""
        diverged = None
        seen = (before[0], before[1])
        deadline = time.monotonic() + LIFETIME_WINDOW_SECS
        while time.monotonic() < deadline:
            seen = hub_identity(env)
            if seen[0] != before[0] or seen[1] != before[1]:
                diverged = diverged or seen
            time.sleep(0.2)
        seen = hub_identity(env)
        if seen != before or not before[0] or not before[1]:
            diverged = diverged or seen
        origin = f"the hub started outside {host}" if outside else f"the hub {host} started"
        print(f"     {name}: {origin}, by {starter}; before {before}, window end {seen}", flush=True)
        check(f"{name}: {origin} outlives {host}",
              diverged is None and bool(before[0]) and bool(before[1]),
              f"before pids {before[0]}, epoch {before[1]}; at the window's end pids {seen[0]}, "
              f"epoch {seen[1]}; starter {starter}; diverged {diverged}")

    def exit_host(process, host):
        if not graceful:
            end(process)
            return True
        # Claude/Pi RPC, Codex stdio App Server and OpenCode serve --stdio all request
        # orderly shutdown on stdin EOF; forced cleanup cannot pass this check.
        running = process.poll() is None
        if running:
            process.stdin.close()
            try:
                process.wait(timeout=STUCK)
            except subprocess.TimeoutExpired:
                pass
        check(f"{name}: {host} exits normally on its stdin closing",
              running and process.returncode == 0, f"pid {process.pid}, returncode {process.returncode}")
        return running and process.returncode == 0

    def finish_host(process, env, host, before, outside=False):
        starter = hub_starter(before[0])
        if exit_host(process, host):
            watch_outlives(env, host, starter, before, outside)
        else:
            origin = f"the hub started outside {host}" if outside else f"the hub {host} started"
            check(f"{name}: {origin} outlives {host}", False, "host did not exit normally")
            end(process)

    # Claude Code: the MCP server amesh runs in starts the hub as the session opens
    home, env = profile_env(f"{profile}-claude")
    # an abruptly ended host leaves its drainer's inbox socket behind, and the drainer leaves
    # only after the hub has been unreachable and the inbox unanswered; both spans are the
    # product's own knobs, set small so the drainer of a host this scenario kills is gone when
    # the run looks for leftovers
    env.update({"AMESH_UNREACHABLE_HUB_SECS": "1", "AMESH_UNANSWERED_INBOX_SECS": "1"})
    none_running(env, "Claude Code")
    if not graceful:
        code, _, err = run([exe, "setup", "claude-code", "--peer-id", f"{pin}-claude"], env)
        check(f"{name}: amesh setup for Claude Code succeeds", code == 0, err[-300:])
        none_running(env, "Claude Code")
    host = start_claude(f"{name}-claude", home, env, Script(), f"{pin}-claude",
                        before_start=(lambda: none_running(env, "Claude Code")) if graceful else None)
    if host:
        model, process, events, errors = host
        row = registered(env, peer_id=f"{pin}-claude")
        check(f"{name}: Claude Code's own amesh component starts a hub that registers it",
              row is not None, str(peers(env))[:300])
        before = hub_identity(env)
        check(f"{name}: the hub Claude Code started has a pid and an epoch",
              bool(before[0]) and bool(before[1]), f"identity {before}")
        finish_host(process, env, "Claude Code", before)
        model.stop()
        stop_hub(env)

    if windows and not graceful:
        warning_home, warning_env = profile_env("hub-life-codex-warning")
        none_running(warning_env, "Codex warning scenario")
        warning = start_codex_live("hub-life-codex-warning", warning_env, Script(), "l2-codex-warning",
                                   os.path.join(root, "cw"))
        if warning:
            model, server, _, client, _ = warning
            path = os.path.join(warning_home, ".amesh", "serve.log")
            lines = []
            if os.path.isfile(path):
                with open(path, encoding="utf-8", errors="replace") as log:
                    lines = log.readlines()
            check(f"{name}: a Codex-started hub warns how to start a lasting background hub",
                  any("the job that started this process keeps its children" in line
                      and "amesh serve --background" in line for line in lines), "".join(lines)[-600:])
            end(client.process)
            end(server)
            model.stop()
            stop_hub(warning_env)

    # Codex: the App Server loads amesh's MCP server into a thread, which starts the hub
    home, env = profile_env(f"{profile}-codex")
    none_running(env, "Codex")
    env.update(CODEX_HOME=os.path.join(root, "cg" if graceful else "cc"), STUB_API_KEY="not-a-real-key")
    if not graceful:
        code, _, err = run([exe, "setup", "codex", "--peer-id", f"{pin}-codex"], env)
        check(f"{name}: amesh setup for Codex succeeds", code == 0, err[-300:])
        none_running(env, "Codex")
    external = None

    def before_codex():
        nonlocal external
        none_running(env, "Codex")
        if windows:
            code, out, err = run([exe, "serve", "--background"], env)
            external = hub_identity(env)
            check(f"{name}: the terminal starts the hub before Codex opens",
                  code == 0 and bool(external[0]) and bool(external[1]),
                  f"exit {code}, identity {external}, {out} {err[-300:]}")

    host = start_codex_live(f"{name}-codex", env, Script(), f"{pin}-codex",
                            os.path.join(root, "cg" if graceful else "cc"), stdio=graceful,
                            before_start=before_codex if windows or graceful else None)
    if host:
        model, server, server_errors, client, thread = host
        if graceful:
            mcp_hub = hub_identity(env)
            label = ("Codex's connected MCP server joins the terminal's hub" if windows else
                     "Codex's connected MCP server starts the hub") + " before any user turn"
            check(f"{name}: {label}",
                  bool(mcp_hub[0]) and bool(mcp_hub[1]) and (not windows or mcp_hub == external)
                  and not model.requests() and not any(msg.get("method") == "hook/completed" for msg in client.seen),
                  f"identity {mcp_hub}; model requests {len(model.requests())}")
            # there is no control socket for a stdio App Server: the MCP can start the
            # hub, but the first turn's SessionStart hook supplies the peer identity.
            completed = lambda msg: (msg.get("method") == "turn/completed"
                                     and msg.get("params", {}).get("threadId") == thread)
            done = client.wait(completed, after=user_turn(client, thread, "round 1")) if thread else None
            check(f"{name}: the stdio thread completes its first user turn", done is not None)
            after_turn = hub_identity(env)
            label = "the terminal's hub" if windows else "the hub the MCP server launched"
            check(f"{name}: the first turn keeps {label}",
                  bool(mcp_hub[0]) and bool(mcp_hub[1]) and after_turn == mcp_hub,
                  f"before {mcp_hub}; after {after_turn}")
        row = registered(env, peer_id=f"{pin}-codex")
        label = ("Codex registers in the terminal's hub" if windows else
                 "Codex's own amesh component starts a hub that registers it")
        check(f"{name}: {label}", row is not None, str(peers(env))[:300])
        before = hub_identity(env)
        label = ("Codex uses the same hub the terminal started" if windows else
                 "the hub Codex started has a pid and an epoch")
        check(f"{name}: {label}", bool(before[0]) and bool(before[1]) and (not windows or before == external),
              f"identity {before}; terminal {external}")
        if not graceful:
            end(client.process)
        finish_host(server, env, "Codex", before, outside=windows)
        model.stop()
        stop_hub(env)

    def start_lifetime_pi(pi, home, env, peer, expect_empty=True):
        model = FakeModel(Script(), os.path.join(root, f"{peer}-model.jsonl")).start()
        agent = os.path.join(home, ".pi", "agent")
        os.makedirs(agent, exist_ok=True)
        env["PI_CODING_AGENT_DIR"] = agent
        with open(os.path.join(agent, "models.json"), "w", encoding="utf-8") as f:
            json.dump({"providers": {"stub": {"baseUrl": f"http://127.0.0.1:{model.port}/v1", "api": "openai-completions",
                                              "apiKey": "not-a-real-key", "models": [{"id": "stub-model"}]}}}, f)
        code, _, err = run([exe, "setup", "pi", "--peer-id", peer], env)
        check(f"{name}: amesh setup for Pi succeeds", code == 0, err[-300:])
        # after the setup and before the host: the setup itself must not have started a hub
        if expect_empty:
            none_running(env, "Pi")
        process, lines, errors = start([pi, "--mode", "rpc", "--provider", "stub", "--model", "stub-model",
                                        "--session-dir", os.path.join(home, "pi-sessions")], env)
        return model, process

    # Pi: the hook the extension calls starts the hub as the session opens
    pi = program("pi")
    if pi:
        home, env = profile_env(f"{profile}-pi")
        none_running(env, "Pi")
        model, process = start_lifetime_pi(pi, home, env, f"{pin}-pi")
        row = registered(env, peer_id=f"{pin}-pi")
        check(f"{name}: Pi's own amesh component starts a hub that registers it",
              row is not None, str(peers(env))[:300])
        before = hub_identity(env)
        check(f"{name}: the hub Pi started has a pid and an epoch",
              bool(before[0]) and bool(before[1]), f"identity {before}")
        finish_host(process, env, "Pi", before)
        model.stop()
        stop_hub(env)

    # OpenCode: the amesh plugin inside the serve server starts the hub, one run round brings
    # its registration in, and the server is the host whose end must not take the hub
    opencode = program("opencode")
    if opencode:
        home, env = profile_env(f"{profile}-opencode")
        none_running(env, "OpenCode")
        model = FakeModel(Script(), os.path.join(root, f"{profile}-opencode-model.jsonl")).start()
        config = os.path.join(home, ".config", "opencode")
        os.makedirs(config)
        with open(os.path.join(config, "opencode.json"), "w", encoding="utf-8") as f:
            json.dump({"$schema": "https://opencode.ai/config.json", "model": "stub/stub-model",
                       "providers": {"stub": {"name": "Stub", "package": "@opencode/ai/providers/openai-compatible",
                                              "settings": {"baseURL": f"http://127.0.0.1:{model.port}/v1"},
                                              "models": {"stub-model": {"name": "Stub Model",
                                                                        "limit": {"context": 128000, "output": 8192},
                                                                        "capabilities": {"tools": True, "input": ["text"],
                                                                                         "output": ["text"]}}}}}}, f)
        code, _, err = run([exe, "setup", "opencode"], env)
        check(f"{name}: amesh setup for OpenCode succeeds", code == 0, err[-300:])
        # after the setup and before the host: the setup itself must not have started a hub
        none_running(env, "OpenCode")
        env["OPENCODE_PASSWORD"] = "not-a-real-password"
        port = free_port()
        server, lines, server_errors = start([opencode, "serve", "--hostname", "127.0.0.1", "--port", str(port),
                                             *(["--stdio"] if graceful else [])], env)
        deadline = time.monotonic() + STUCK
        if graceful:
            ready = None
            while time.monotonic() < deadline and server.poll() is None:
                try:
                    message = json.loads(lines.get(timeout=0.2))
                except (queue.Empty, ValueError):
                    continue
                if isinstance(message, dict) and message.get("url"):
                    ready = message["url"]
                    break
            check(f"{name}: OpenCode serve reports its HTTP listener over stdio",
                  ready == f"http://127.0.0.1:{port}", str(ready))
        else:
            while time.monotonic() < deadline and server.poll() is None:
                try:
                    socket.create_connection(("127.0.0.1", port), timeout=1).close()
                    break
                except OSError:
                    time.sleep(0.2)
        process = subprocess.Popen([opencode, "run", "--server", f"http://127.0.0.1:{port}", "--format", "json",
                                    "round 1"], env=env, cwd=work, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, start_new_session=not windows)
        started.append(process)
        try:
            process.communicate(timeout=STUCK)
        except subprocess.TimeoutExpired:
            end(process)
            process.communicate()
        if graceful:
            check(f"{name}: the client of OpenCode serve completes its model turn",
                  process.returncode == 0 and bool(model.requests()), f"exit {process.returncode}")
        row = registered(env, backend="opencode")
        check(f"{name}: OpenCode's own amesh component starts a hub that registers it",
              row is not None, str(peers(env))[:300])
        before = hub_identity(env)
        check(f"{name}: the hub OpenCode started has a pid and an epoch",
              bool(before[0]) and bool(before[1]), f"identity {before}")
        finish_host(server, env, "OpenCode", before)
        model.stop()
        stop_hub(env)

    if graceful and pi:
        home, env = profile_env(f"{profile}-join")
        env.update({"AMESH_UNREACHABLE_HUB_SECS": "1", "AMESH_UNANSWERED_INBOX_SECS": "1"})
        first, second = f"{pin}-join-claude", f"{pin}-join-pi"
        none_running(env, "the first joining host")
        host = start_claude(f"{name}-join", home, env, Script(), first,
                            before_start=lambda: none_running(env, "the first joining host"))
        if host:
            model, process, _, _ = host
            first_row = registered(env, peer_id=first)
            before = hub_identity(env)
            check(f"{name}: Claude Code starts the shared hub before Pi joins",
                  first_row is not None and bool(before[0]) and bool(before[1]), f"identity {before}")
            check(f"{name}: Pi has not registered before it starts",
                  all(row.get("peer_id") != second for row in snapshot(env).get("roster") or []))
            model2, process2 = start_lifetime_pi(pi, home, env, second, expect_empty=False)
            try:
                second_row = registered(env, peer_id=second)
                # Snapshot's peers only lists participants of asks/jobs; both registered
                # sessions must appear in the roster, in a hub they are still attached to.
                deadline = time.monotonic() + STUCK
                while True:
                    observed = {row.get("peer_id"): row for row in snapshot(env).get("roster") or []}
                    if {first, second} <= observed.keys() or time.monotonic() >= deadline:
                        break
                    time.sleep(0.2)
                after = hub_identity(env)
                listeners = set(listening_pids(env["AMESH_BIND"]))
                check(f"{name}: the joining Pi registers in the same profile", second_row is not None)
                check(f"{name}: the second host joins without replacing the hub",
                      bool(before[0]) and bool(before[1]) and before == after,
                      f"before {before}; after {after}")
                check(f"{name}: exactly one hub listens after the second host joins",
                      len(listeners) == 1 and listeners == set(after[0]), f"listeners {listeners}; hub {after}")
                check(f"{name}: both host peers are visible in the shared hub",
                      {first, second} <= observed.keys() and process.poll() is None and process2.poll() is None
                      and observed[first].get("backend") == "claude-code" and observed[second].get("backend") == "pi",
                      f"peers {list(observed)}; processes {process.poll()}, {process2.poll()}")
                print(f"     {name}: joining identity before {before}, after {after}; peers {sorted(observed)}", flush=True)
            finally:
                if not exit_host(process2, "joining Pi"):
                    end(process2)
                if not exit_host(process, "joining Claude Code"):
                    end(process)
                model2.stop()
                model.stop()
                stop_hub(env)




def conversation_items(path, body):
    """every message or item of a request's conversation, in the host's own shape"""
    return (body.get("input") or []) if path == "/v1/responses" else (body.get("messages") or [])


def parsed_args(args):
    if isinstance(args, str):
        try:
            args = json.loads(args)
        except ValueError:
            return {}
    return args if isinstance(args, dict) else {}


def tool_calls_of(path, items):
    """(call id, tool name, arguments, namespace) of every tool call among the items, in the
    host's own shape: Claude pairs an assistant tool_use with the tool_result that answers it,
    Codex a function_call with its function_call_output, Pi an assistant tool_calls entry with
    the tool role message that answers it"""
    if path == "/v1/responses":
        for item in items:
            if isinstance(item, dict) and item.get("type") == "function_call":
                yield (item.get("call_id"), item.get("name"), parsed_args(item.get("arguments")),
                       item.get("namespace"))
        return
    for item in items:
        if not isinstance(item, dict):
            continue
        if path == "/v1/messages":
            for block in item.get("content") or []:
                if isinstance(block, dict) and block.get("type") == "tool_use":
                    yield block.get("id"), block.get("name"), parsed_args(block.get("input")), None
        else:
            for call in item.get("tool_calls") or []:
                fn = call.get("function") or {}
                yield call.get("id"), fn.get("name"), parsed_args(fn.get("arguments")), None


def amesh_tool_name(path, tool, name, namespace=None):
    """whether a call's name is this amesh tool exactly: bare, or MCP-prefixed as Claude spells
    it, and on the Responses wire inside amesh's own namespace, never a tool of another's that
    happens to end the same way"""
    if not isinstance(name, str) or name not in (tool, f"mcp__amesh__{tool}"):
        return False
    if path == "/v1/responses":
        return namespace == "mcp__amesh" or (namespace in (None, "") and name == f"mcp__amesh__{tool}")
    return True


def result_call_id(path, block):
    """the call id a tool result answers, in the host's own shape"""
    if path == "/v1/messages":
        return block.get("tool_use_id")
    if path == "/v1/responses":
        return block.get("call_id")
    return block.get("tool_call_id")


def wait_answer(block):
    """the amesh_wait answer a tool output carries, if the block is one: the hub's wait summary,
    whatever shape the host wraps it in — a string, a text block list, or Codex's exec cell,
    which prints its wall time ahead of the output it hands the model. The text after an
    Output: marker is read when there is one, and each brace is tried besides, one raw_decode
    value at a time, so a note ahead of the marker or a trailer behind the JSON cannot swallow
    the answer or cut it; two different answers in one output is no answer at all"""
    content = block.get("content") if isinstance(block, dict) else None
    if content is None and isinstance(block, dict):
        content = block.get("output")
    parts = [part.get("text", "") for part in content if isinstance(part, dict)] if isinstance(content, list) \
        else [content] if isinstance(content, str) else []
    decoder = json.JSONDecoder()
    answers = []
    for part in parts:
        text = part.strip() if isinstance(part, str) else ""
        if not text:
            continue
        candidates = []
        marker = text.rfind("Output:")
        if marker >= 0:
            candidates.append(text[marker + len("Output:"):])
        candidates += [text[at:] for at in range(len(text)) if text[at] == "{"]
        for candidate in candidates:
            brace = candidate.find("{")
            if brace < 0:
                continue
            try:
                answer, _ = decoder.raw_decode(candidate[brace:])
            except ValueError:
                continue
            if isinstance(answer, dict) and "correlation_id" in answer and "open" in answer \
                    and answer not in answers:
                answers.append(answer)
    return answers[0] if len(answers) == 1 else None


def wait_exchanges(model, cid):
    """the amesh_wait calls the conversation actually made for the ask, each with the result its
    own call id received among that request's new content, distinct by that id: (seq, name,
    arguments, answer, call id). A result whose id answers no matching call is not an exchange
    of the ask's, and neither is a copy an earlier answer left in history: only what a request
    newly carries can vouch for the call that made it"""
    unique = {}
    for entry in model.requests():
        if entry["path"] not in ROUTES or not isinstance(entry["body"], dict):
            continue
        calls = {call_id: (name, args, namespace)
                 for call_id, name, args, namespace in tool_calls_of(
                     entry["path"], conversation_items(entry["path"], entry["body"]))
                 if call_id}
        for block in tool_outputs(entry["path"], latest_input(entry["path"], entry["body"])):
            answer = wait_answer(block)
            if (answer or {}).get("correlation_id") != cid:
                continue
            rid = result_call_id(entry["path"], block)
            if not rid:
                continue
            name, args, namespace = calls.get(rid, (None, None, None))
            if (amesh_tool_name(entry["path"], "amesh_wait", name, namespace)
                    and isinstance(args, dict) and args.get("correlation_id") == cid):
                unique.setdefault(rid, (entry["seq"], name, args, answer, rid))
    return list(unique.values())


def tool_calls_for(model, cid, tool):
    """the calls the conversation actually made for the ask with this tool, distinct by the call
    id the host assigned: (seq, arguments, call id). A call with no id is no call, and a name
    that is not the tool's own, bare or MCP-prefixed in amesh's namespace, is not one either;
    a call that received no answer still counts"""
    unique = {}
    for entry in model.requests():
        if entry["path"] not in ROUTES or not isinstance(entry["body"], dict):
            continue
        for call_id, name, args, namespace in tool_calls_of(entry["path"], conversation_items(entry["path"], entry["body"])):
            if (not call_id or not amesh_tool_name(entry["path"], tool, name, namespace)
                    or not isinstance(args, dict)):
                continue
            if args.get("correlation_id") == cid:
                unique.setdefault(call_id, (entry["seq"], args, call_id))
    return list(unique.values())


class RecoveryModel(Script):
    """a model that no longer holds the ask's original text: a reminder that names an ask by id
    alone is answered the way the shared footer says, with amesh_wait, and only the text that
    comes back in the tool's output can be acked — what the script saw when the ask arrived is
    dropped, never fed to an ack"""

    def __init__(self, **kwargs):
        super().__init__(**kwargs)
        self.waited = set()
        self.recovered = {}
        self.acked = set()
        self.call_lock = threading.Lock()

    def shown(self, new_text, side, rebuilt=False):
        seen = super().shown(new_text, side, rebuilt=rebuilt)
        # the ask's text leaves at the seeing: only that the model met it survives, recorded
        # here under the lock the caller already holds, so the parent has nothing to defer,
        # release or ack, and no placeholder can stand in for a text the wait brought back
        for cid in seen:
            self.handled.add(cid)
            self.subjects.append(f"ask {cid}")
        return {}

    def __call__(self, path, body):
        with self.call_lock:
            latest = latest_input(path, body)
            text = "\n".join(strings(latest))
            calls = {call_id: (name, args, namespace)
                     for call_id, name, args, namespace in tool_calls_of(path, conversation_items(path, body))
                     if call_id}
            for block in tool_outputs(path, latest):
                answer = wait_answer(block)
                cid = (answer or {}).get("correlation_id")
                if cid not in self.waited:
                    continue
                # only the result of the wait this conversation actually made for the ask, by
                # the call id the host itself assigned, can hand the text back
                rid = result_call_id(path, block)
                if not rid:
                    continue
                name, args, namespace = calls.get(rid, (None, None, None))
                if (amesh_tool_name(path, "amesh_wait", name, namespace)
                        and isinstance(args, dict) and args.get("correlation_id") == cid
                        and answer.get("text")):
                    self.recovered[cid] = str(answer["text"])
            with self.lock:
                # whatever the base script may have kept of the ask's own text is out of reach
                self.deferred = []
                # a reminder that names an ask by id alone: ask the hub for the text back
                for row in pending_rows(text):
                    cid = row.get("correlation_id")
                    if (set(row) == {"correlation_id", "from_peer"} and cid and cid in self.handled
                            and cid not in self.waited and cid not in self.recovered):
                        self.waited.add(cid)
                        self.steps.append(("amesh_wait", {"correlation_id": cid, "timeout_seconds": 0}))
                # the ack an ask gets is built from the recovered text alone
                for cid, recovered in self.recovered.items():
                    if recovered and cid in self.handled and cid not in self.acked:
                        self.acked.add(cid)
                        self.steps.append(("amesh_ack", {"correlation_id": cid, "message": f"got {recovered}"}))
            return super().__call__(path, body)


class ClaudeRecoveryScript(RecoveryModel):
    """the recovery model as Claude Code offers the amesh tools"""


class CodexRecoveryScript(RecoveryModel):
    """the recovery model as Codex offers the amesh tools"""


class PiRecoveryScript(RecoveryModel):
    """the recovery model as Pi offers the amesh tools"""


class PiTreeRecoveryScript(RecoveryModel):
    """Do not read back the put-off ask until the test has actually left its branch."""

    def __init__(self):
        super().__init__()
        self.recovery_enabled = False

    def __call__(self, path, body):
        if self.recovery_enabled:
            return super().__call__(path, body)
        with self.call_lock:
            return Script.__call__(self, path, body)


def pi_saved_session():
    """WP10: loading a saved session replaces ask ownership; navigating a branch within the
    same session keeps the shown evidence, and the reminder's read-back path restores the text."""
    pi = program("pi")
    if not pi:
        return

    def start_rpc(label, script):
        home, env = profile_env(label)
        peer = f"l2-{label}"
        model = FakeModel(script, os.path.join(root, f"{label}-model.jsonl")).start()
        agent = os.path.join(home, ".pi", "agent")
        os.makedirs(agent)
        env["PI_CODING_AGENT_DIR"] = agent
        with open(os.path.join(agent, "models.json"), "w", encoding="utf-8") as f:
            json.dump({"providers": {"stub": {"baseUrl": f"http://127.0.0.1:{model.port}/v1",
                                              "api": "openai-completions", "apiKey": "not-a-real-key",
                                              "models": [{"id": "stub-model"}]}}}, f)
        code, _, err = run([exe, "setup", "pi", "--peer-id", peer], env)
        check(f"{label}: amesh setup succeeds", code == 0, err[-300:])
        # RPC has read-only get_tree/get_entries. Its command context calls the very same
        # navigateTree as /tree; this private fixture exposes that command without a TUI.
        log = os.path.join(root, f"{label}-session-events.jsonl")
        extensions = os.path.join(agent, "extensions")
        os.makedirs(extensions, exist_ok=True)
        with open(os.path.join(extensions, "wp10-session.ts"), "w", encoding="utf-8") as f:
            f.write('import { appendFileSync } from "node:fs";\n'
                    'export default function(pi) {\n'
                    '  const log = (event, ctx, context) => appendFileSync(' + json.dumps(log) + ',\n'
                    '    JSON.stringify({ type: event.type, reason: event.reason, session: ctx.sessionManager.getSessionId(),\n'
                    '      oldLeafId: event.oldLeafId, newLeafId: event.newLeafId, context }) + "\\n");\n'
                    '  pi.on("session_start", (event, ctx) => log(event, ctx));\n'
                    '  pi.on("session_shutdown", (event, ctx) => log(event, ctx));\n'
                    '  pi.on("session_tree", (event, ctx) => log(event, ctx, ctx.sessionManager.buildContextEntries()));\n'
                    '  pi.registerCommand("wp10-tree", { description: "Navigate without a summary",\n'
                    '    handler: async (args, ctx) => {\n'
                    '      const result = await ctx.navigateTree(args.trim(), { summarize: false });\n'
                    '      if (result.cancelled) throw new Error("tree navigation cancelled");\n'
                    '    } });\n'
                    '}\n')
        process, lines, _ = start([pi, "--mode", "rpc", "--provider", "stub", "--model", "stub-model",
                                    "--session-dir", os.path.join(home, "pi-sessions")], env)
        events = Events(lines)
        serial = 0

        def rpc(command, **fields):
            nonlocal serial
            serial += 1
            rid = f"wp10-{serial}"
            at = events.drain()
            process.stdin.write((json.dumps({"id": rid, "type": command, **fields}) + "\n").encode())
            process.stdin.flush()
            answer = events.wait(lambda ev: ev.get("type") == "response" and ev.get("id") == rid
                                 and ev.get("command") == command, after=at)
            return events.seen[answer] if answer is not None else {}

        def data(command, **fields):
            answer = rpc(command, **fields)
            if answer.get("success") is not True:
                raise RuntimeError(f"{label}: {command} failed: {answer}")
            return answer.get("data") or {}

        def prompt(number):
            at = events.drain()
            reply = rpc("prompt", message=f"round {number}")
            return reply.get("success") is True and events.wait(
                lambda ev: ev.get("type") == "agent_settled", after=at) is not None

        def ask(label):
            after, at = last_seq(model), events.drain()
            asked = dict(send_ask(env, peer, label), label=label, after=after)
            return asked, at

        def ask_settles(at):
            reached = events.wait(lambda ev: ev.get("type") == "agent_start", after=at)
            return reached is not None and events.wait(
                lambda ev: ev.get("type") == "agent_settled", after=reached) is not None

        def session_events():
            if not os.path.exists(log):
                return []
            with open(log, encoding="utf-8") as f:
                return [json.loads(line) for line in f]

        return env, peer, model, process, rpc, data, prompt, ask, ask_settles, session_events

    def requests_after(model, after):
        return [entry for entry in model.requests() if entry["seq"] > after
                and entry["path"] in ROUTES and isinstance(entry["body"], dict)]

    def whole_request(entry):
        return "\n".join(strings(entry["body"]))

    def new_input(entry):
        return "\n".join(strings(latest_input(entry["path"], entry["body"])))

    def hub_holds(env, peer, session):
        if not session:
            return False
        deadline = time.monotonic() + STUCK
        while time.monotonic() < deadline:
            if session_of(env, peer) == session:
                return True
            time.sleep(0.2)
        return False

    def ack_state(env, ask):
        return amesh_json(env, "peer", "wait", ask["cid"], "--timeout-seconds", "0")

    def sender_acks(env, ask):
        told = amesh_json(env, "peer", "asks", "--peer-id", "l2-sender")
        return [record for record in told.get("inbox") or [] if isinstance(record, dict)
                and record.get("type") == "ack" and record.get("correlation_id") == ask["cid"]]

    # B exists on disk before A receives anything. Load B, rather than create a blank session.
    label = "pi-session switch"
    script = PiLifecycleScript()
    env, peer, model, process, rpc, data, prompt, ask, ask_settles, session_events = start_rpc("pi-switch", script)
    try:
        check(f"{label}: a round stores session B", prompt(1))
        saved = data("get_state")
        check(f"{label}: B is a saved session", bool(saved.get("sessionId")) and
              bool(saved.get("sessionFile")) and os.path.isfile(saved["sessionFile"]), str(saved)[:300])
        created = rpc("new_session")
        check(f"{label}: Pi creates session A", created.get("success") is True
              and not (created.get("data") or {}).get("cancelled"), str(created)[:300])
        check(f"{label}: a round stores session A", prompt(2))
        active = data("get_state")
        check(f"{label}: A has its own saved file and the hub holds A",
              bool(active.get("sessionId")) and active.get("sessionId") != saved.get("sessionId")
              and bool(active.get("sessionFile")) and os.path.isfile(active["sessionFile"])
              and not same_file(active["sessionFile"], saved["sessionFile"])
              and hub_holds(env, peer, active["sessionId"]), str(active)[:300])
        check(f"{label}: the sender registers", register_sender(env).get("ok") is True)
        moved, at = ask("defer switch saved")
        script.settle_later(moved["cid"])
        left_open = ask_settles(at)
        shown = pending_rows_of(env, peer).get(moved["cid"], {})
        check(f"{label}: A was shown the ask and leaves it open",
              left_open and moved["cid"] in script.handled and ack_state(env, moved).get("open") is True
              and shown.get("shown") is True, str(shown)[:300])
        check_named(label, model, moved, moved["after"], last_seq(model), allows_inbox=False)

        before = last_seq(model)
        ev_before = len(session_events())
        switched = rpc("switch_session", sessionPath=saved["sessionFile"])
        current = data("get_state")
        resumed = session_events()[ev_before:]
        check(f"{label}: switch_session loads the actual saved session B",
              switched.get("success") is True and not (switched.get("data") or {}).get("cancelled")
              and current.get("sessionId") == saved["sessionId"]
              and same_file(current.get("sessionFile"), saved["sessionFile"]), str(switched)[:300])
        transitions = [(e.get("type"), e.get("reason"), e.get("session")) for e in resumed]
        check(f"{label}: the runtime emits resume for B after shutting down A",
              transitions == [("session_shutdown", "resume", active["sessionId"]),
                              ("session_start", "resume", saved["sessionId"])], str(transitions))
        check(f"{label}: the hub binds the same name to saved B",
              hub_holds(env, peer, saved["sessionId"]))
        closed = ack_state(env, moved)
        check(f"{label}: switching to B closes A's open ask as failed",
              closed.get("open") is False and closed.get("failed") is True
              and closed.get("closed_by") == "hub" and "session was replaced" in str(closed.get("reply", "")),
              str(closed)[:300])
        check(f"{label}: B completes a round", prompt(3))
        fresh, at = ask("fresh saved B")
        check(f"{label}: an ask to B reaches it and settles", ask_settles(at) and fresh["cid"] in script.handled)
        answer = ack_state(env, fresh)
        check(f"{label}: B acks the fresh nonce", answer.get("open") is False
              and answer.get("closed_by") == "recipient" and answer.get("reply") == f"got {fresh['nonce']}",
              str(answer)[:300])
        until = last_seq(model)
        b_requests = [e for e in requests_after(model, before) if e["seq"] <= until]
        leaks = [e["seq"] for e in b_requests if moved["cid"] in whole_request(e) or moved["nonce"] in whole_request(e)]
        check(f"{label}: B's requests never carry A's ask by id or text",
              bool(b_requests) and not leaks, f"requests {len(b_requests)}, leaks {leaks}")
        check(f"{label}: the fresh ask to B has exactly one ack call",
              len(tool_calls_for(model, fresh["cid"], "amesh_ack")) == 1)

        before_return = last_seq(model)
        again = rpc("switch_session", sessionPath=active["sessionFile"])
        current = data("get_state")
        check(f"{label}: Pi switches back to saved A and the hub binds A again",
              again.get("success") is True and not (again.get("data") or {}).get("cancelled")
              and current.get("sessionId") == active["sessionId"]
              and same_file(current.get("sessionFile"), active["sessionFile"])
              and hub_holds(env, peer, active["sessionId"]),
              str(again)[:300])
        check(f"{label}: the returned session completes its next round", prompt(4))
        returned = requests_after(model, before_return)
        repeat = [e["seq"] for e in returned if moved["cid"] in new_input(e) or moved["nonce"] in new_input(e)
                  or len(full_text_forms(whole_request(e), moved["cid"])) > 1]
        check(f"{label}: A keeps its history without receiving the closed ask again",
              bool(returned) and not repeat and ack_state(env, moved).get("open") is False
              and not tool_calls_for(model, moved["cid"], "amesh_ack"), f"requests {len(returned)}, new deliveries {repeat}")
        acks = sender_acks(env, moved)
        check(f"{label}: the asker receives exactly one failed ack with the replacement reason",
              len(acks) == 1 and acks[0].get("failed") is True
              and "session was replaced" in str(acks[0].get("message", "")), str(acks)[:300])
        check(f"{label}: no ask is newly presented twice and the queue is empty",
              not script.duplicates and next((p.get("queued") for p in snapshot(env).get("roster") or []
                                               if p.get("peer_id") == peer), None) == 0,
              str(script.duplicates))
    finally:
        process.stdin.close()
        end(process)
        model.stop()
        stop_hub(env)

    # Two open asks belong to the same session, but only one is missing from the selected branch.
    label = "pi-session tree"
    script = PiTreeRecoveryScript()
    env, peer, model, process, rpc, data, prompt, ask, ask_settles, session_events = start_rpc("pi-tree", script)
    try:
        def assistant_target():
            entries = data("get_entries").get("entries") or []
            return next((entry["id"] for entry in reversed(entries)
                         if entry.get("type") == "message" and (entry.get("message") or {}).get("role") == "assistant"), None)

        def current_text():
            return "\n".join(strings(data("get_messages").get("messages") or []))

        def navigate(target, event_expected=True):
            before, event_at = last_seq(model), len(session_events())
            nav = rpc("prompt", message=f"/wp10-tree {target}")
            change = None
            if event_expected:
                deadline = time.monotonic() + STUCK
                while time.monotonic() < deadline:
                    change = next((e for e in session_events()[event_at:] if e.get("type") == "session_tree"), None)
                    if change:
                        break
                    time.sleep(0.1)
            # get_state is after the command and handler, and get_entries includes append order.
            state, entries = data("get_state"), data("get_entries")
            return nav.get("success") is True and last_seq(model) == before, change, state, entries

        check(f"{label}: the first round completes", prompt(1))
        session = data("get_state")["sessionId"]
        root_target = assistant_target()
        check(f"{label}: an actual prior assistant entry is the navigation target", bool(root_target), str(root_target))
        if not root_target:
            return
        check(f"{label}: the hub holds the runtime's session", hub_holds(env, peer, session))
        check(f"{label}: the sender registers", register_sender(env).get("ok") is True)
        retained, at = ask("defer retained")
        retained_open = ask_settles(at)
        retained_target = assistant_target()
        lost, at = ask("defer lost")
        lost_open = ask_settles(at)
        original_target = assistant_target()
        before = last_seq(model)
        rows = pending_rows_of(env, peer)
        check(f"{label}: the old branch carries both shown open asks",
              retained_open and lost_open and all(item["cid"] in script.handled
                  and ack_state(env, item).get("open") is True and rows.get(item["cid"], {}).get("shown") is True
                  and item["nonce"] in current_text() for item in (retained, lost)))
        check(f"{label}: the two real assistant targets delimit the lost delivery",
              bool(retained_target) and bool(original_target) and retained_target != original_target)
        if not retained_target or not original_target:
            return
        for item in (retained, lost):
            check_named(label, model, item, item["after"], before, allows_inbox=False)

        before_entries = data("get_entries").get("entries") or []
        navigated, change, state, full = navigate(retained_target)
        check(f"{label}: the native navigation moves to the earlier target without a model turn",
              navigated and change is not None and change.get("oldLeafId") != retained_target
              and change.get("newLeafId") == retained_target)
        text = current_text()
        check(f"{label}: the retained ask is not restored",
              full_text_forms(text, retained["cid"]) == ["message"],
              f"forms {full_text_forms(text, retained['cid'])}")
        check(f"{label}: the lost ask is restored exactly once on the current branch",
              full_text_forms(text, lost["cid"]) == ["pending"] and lost["nonce"] in text,
              f"forms {full_text_forms(text, lost['cid'])}")
        check(f"{label}: the old raw delivery remains in the full tree",
              lost["nonce"] in "\n".join(strings(full)) and "message" in full_text_forms(
                  "\n".join(strings(full)), lost["cid"]))
        new_entries = [entry for entry in full.get("entries") or [] if entry["id"] not in
                       {old["id"] for old in before_entries}]
        check(f"{label}: restoration appends one entry without a model turn",
              len(new_entries) == 1 and new_entries[0].get("type") == "custom_message"
              and full.get("leafId") == new_entries[0]["id"], str(new_entries)[:300])
        check(f"{label}: navigating keeps both asks open and shown under the same session",
              bool(session) and state.get("sessionId") == session and session_of(env, peer) == session
              and change is not None and change.get("session") == session
              and all(pending_rows_of(env, peer).get(item["cid"], {}).get("shown") is True
                      and ack_state(env, item).get("open") is True for item in (retained, lost)))

        after = last_seq(model)
        with script.lock:
            script.restorable = {lost["cid"]} & script.handled
            script.rebuilt = True
        check(f"{label}: the prompt on the restored branch settles", prompt(2))
        first = first_turn_request(model, after)
        first_text = whole_request(first) if first else ""
        restored_rows = [row for row in pending_rows(first_text) if row.get("correlation_id") == lost["cid"]
                         and "text" in row]
        check(f"{label}: the very first model request carries the lost ask whole once, marked restored",
              bool(first) and full_text_forms(first_text, lost["cid"]) == ["pending"]
              and len(restored_rows) == 1 and restored_rows[0].get("text") == lost["nonce"]
              and restored_rows[0].get("status") ==
                  "still-open old ask: context restored after session-tree navigation; not a new assignment"
              and script.restored == [lost["cid"]], str(restored_rows)[:400])
        check(f"{label}: the first model request keeps the retained message without another rendering",
              full_text_forms(first_text, retained["cid"]) == ["message"])
        if first:
            for item in (retained, lost):
                check_named(label, model, item, first["seq"], last_seq(model), allows_inbox=False)
        restored_target = assistant_target()
        count = len(data("get_entries").get("entries") or [])
        # Move back and forth to real assistant leaves after their deliveries, then repeat a
        # navigation at the current leaf. No new presentation should be appended.
        navigated, change, _, full = navigate(original_target)
        text = current_text()
        check(f"{label}: the original branch already has both whole raw messages and adds nothing",
              navigated and change is not None and len(full.get("entries") or []) == count
              and all(full_text_forms(text, item["cid"]) == ["message"] for item in (retained, lost)))
        navigated, change, _, full = navigate(restored_target)
        text = current_text()
        check(f"{label}: returning to the restored branch adds nothing",
              navigated and change is not None and len(full.get("entries") or []) == count
              and full_text_forms(text, retained["cid"]) == ["message"]
              and full_text_forms(text, lost["cid"]) == ["pending"])
        navigated, _, _, full = navigate(restored_target, event_expected=False)
        check(f"{label}: navigating the same leaf again adds nothing",
              navigated and len(full.get("entries") or []) == count)

        # The named reminder still has its read-back footer; exercise it on both asks.
        after = last_seq(model)
        script.recovery_enabled = True
        check(f"{label}: the final round settles", prompt(3))
        for item in (retained, lost):
            check_named(label, model, item, after, last_seq(model), allows_inbox=False)
            waits = tool_calls_for(model, item["cid"], "amesh_wait")
            exchanges = wait_exchanges(model, item["cid"])
            wait_ok = (len(waits) == 1 and len(exchanges) == 1 and waits[0][2] == exchanges[0][4]
                       and waits[0][1].get("timeout_seconds") == 0 and exchanges[0][0] > after
                       and exchanges[0][3].get("text") == item["nonce"] and exchanges[0][3].get("open") is True
                       and exchanges[0][3].get("timed_out") is True and script.recovered.get(item["cid"]) == item["nonce"])
            check(f"{label}: the footer still recovers the {item['label']} ask through one matched wait",
                  wait_ok, f"waits {waits}; exchanges {str(exchanges)[:400]}")
            acks = tool_calls_for(model, item["cid"], "amesh_ack")
            check(f"{label}: the {item['label']} ask is acked once after the wait",
                  wait_ok and len(acks) == 1 and acks[0][0] > exchanges[0][0]
                  and acks[0][1].get("message") == f"got {item['nonce']}")
            result = ack_state(env, item)
            check(f"{label}: the {item['label']} ask closes with its nonce",
                  result.get("open") is False and result.get("closed_by") == "recipient"
                  and result.get("reply") == f"got {item['nonce']}", str(result)[:300])
        told = amesh_json(env, "peer", "asks", "--peer-id", "l2-sender")
        for item in (retained, lost):
            acks = [record for record in told.get("inbox") or [] if record.get("type") == "ack"
                    and record.get("correlation_id") == item["cid"]]
            check(f"{label}: the sender receives one ack for {item['label']}",
                  len(acks) == 1 and acks[0].get("failed") is False
                  and str(acks[0].get("message") or acks[0].get("text")) == f"got {item['nonce']}")

        count = len(data("get_entries").get("entries") or [])
        navigated, change, _, full = navigate(root_target)
        text = current_text()
        check(f"{label}: closing the asks prevents restoration even when both original messages are abandoned",
              navigated and change is not None and len(full.get("entries") or []) == count
              and all(item["cid"] not in text and item["nonce"] not in text for item in (retained, lost)))
        check(f"{label}: no unexpected duplicate and nothing remains queued",
              not script.duplicates and next((p.get("queued") for p in snapshot(env).get("roster") or []
                                               if p.get("peer_id") == peer), None) == 0,
              str(script.duplicates)[:300])
    finally:
        process.stdin.close()
        end(process)
        model.stop()
        stop_hub(env)


def recovery_session():
    """WP8: the reminder footer's recovery path. An ask the model put off is named by id alone in
    the reminders; the footer says to call amesh_wait with timeout_seconds 0 when the original
    request is missing, so a model holding nothing but the id does exactly that, and the ack it
    sends carries only the text that came back in the tool's output. On Claude Code, Codex and
    Pi alike"""
    def shared_checks(host, env, model, script, ask, result):
        """the footer's promises, the same on every host: the one wait call the conversation
        made for the ask is answered with its text, open and timed out, the ack that follows it
        carries the recovered nonce, the ask ends closed by that ack alone, and no reminder
        after the delivery carries the text again"""
        calls = tool_calls_for(model, ask["cid"], "amesh_wait")
        exchanges = wait_exchanges(model, ask["cid"])
        print(f"     {host}: amesh_wait's exchange: {json.dumps(exchanges)[:400]}", flush=True)
        # the call itself is counted whether or not it was answered, the answer must be the
        # one that call's own id received in the request that newly carries it, and the
        # script must have recovered the nonce from it — history cannot vouch for either
        wait_ok = (len(calls) == 1 and len(exchanges) == 1
                   and calls[0][2] == exchanges[0][4]
                   and (calls[0][1] or {}).get("timeout_seconds") == 0
                   and exchanges[0][3].get("text") == ask["nonce"]
                   and exchanges[0][3].get("open") is True
                   and exchanges[0][3].get("timed_out") is True
                   and script.recovered.get(ask["cid"]) == ask["nonce"])
        check(f"{host}: the one amesh_wait call for the ask, timeout 0, is answered with its text, open and timed out, and the script recovered it",
              wait_ok,
              f"calls {json.dumps(calls)[:300]}; exchanges {json.dumps(exchanges)[:400]}; "
              f"recovered {json.dumps(script.recovered)}")
        acks = tool_calls_for(model, ask["cid"], "amesh_ack")
        check(f"{host}: the one amesh_ack call for the ask carries the recovered nonce and follows the wait's answer",
              bool(wait_ok) and len(acks) == 1 and acks[0][0] > exchanges[0][0]
              and (acks[0][1] or {}).get("message") == f"got {ask['nonce']}",
              f"acks {json.dumps(acks)[:300]}; exchanges {json.dumps(exchanges)[:200]}")
        check(f"{host}: the ask ends closed by the recipient's own ack, its failure flag clear",
              result.get("closed_by") == "recipient" and result.get("failed") is False,
              json.dumps(result)[:300])
        check(f"{host}: the ask closes with the ack of the nonce the wait carried",
              result.get("open") is False and result.get("reply") == f"got {ask['nonce']}",
              json.dumps(result)[:300])
        # the hook's own renderings of the ask's text, in any of its three forms, over whole
        # request bodies once the last round is done: the delivery is the one rendering a
        # request may carry, and a wait must not make the hook hand the text out a second time
        doubled = [entry["seq"] for entry in model.requests()
                   if entry["path"] in ROUTES and isinstance(entry["body"], dict)
                   and len(full_text_forms("\n".join(strings(entry["body"])), ask["cid"])) > 1]
        check(f"{host}: no request carries the ask's whole text in a second rendering",
              not doubled, f"seq {doubled}")
        told = amesh_json(env, "peer", "asks", "--peer-id", "l2-sender")
        acks = [record for record in (told.get("inbox") or []) if isinstance(record, dict)
                and record.get("type") == "ack" and record.get("correlation_id") == ask["cid"]]
        check(f"{host}: the asker is told once, of the answer and the nonce the wait carried",
              len(acks) == 1 and acks[0].get("failed") is False
              and str(acks[0].get("message") or acks[0].get("text") or "") == f"got {ask['nonce']}",
              json.dumps(acks)[:300])
        return told

    # Claude Code: the ask's own turn carries the reminder, the wait and the ack in its
    # continuations, because a Stop hook that names an open ask blocks the turn's end
    home, env = profile_env("recovery-claude")
    script = ClaudeRecoveryScript()
    started_claude = start_claude("recovery-claude", home, env, script, "l2-rec-claude",
                                  extra_tools=("amesh_wait",))
    if started_claude:
        model, process, events, errors = started_claude
        result_event = lambda event: event.get("type") == "result"
        try:
            sent_at = events.drain()
            send_user(process, "round 1")
            first = events.wait(result_event, after=sent_at)
            closed = first is not None and any(event.get("type") == "assistant" and closes(1, json.dumps(event))
                                               for event in events.seen[sent_at:first + 1])
            check("recovery-claude: round 1 ends with the scripted reply", closed, "")
            check("recovery-claude: the sender registers in the session's circle",
                  register_sender(env).get("ok") is True)
            after = last_seq(model)
            ask = dict(send_ask(env, "l2-rec-claude", "defer recovery"), label="put off and recovered", after=after)
            spoke = events.wait(lambda event: event.get("type") == "assistant" and ask["cid"] in json.dumps(event),
                                after=first)
            turn_end = events.wait(result_event, after=spoke) if spoke is not None else None
            check("recovery-claude: the ask runs and its turn, reminder and recovery and all, ends",
                  turn_end is not None,
                  f"{[event.get('type') for event in events.seen[-12:]]}")
            result = await_ack(env, ask)
            told = shared_checks("recovery-claude", env, model, script, ask, result)
            check_named("recovery-claude", model, ask, ask["after"], last_seq(model))
            check_asks("recovery-claude", model, script, [ask], "l2-rec-claude", env, 1, sender_inbox=told)
        finally:
            quit_claude(process)
            model.stop()
            stop_hub(env)

    # Codex: the ask lands between exec rounds, the next round defers it, the one after carries
    # the reminder and walks the recovery
    codex = program("codex")
    if codex:
        home, env = profile_env("recovery-codex")
        env.update(CODEX_HOME=os.path.join(root, "rc"), STUB_API_KEY="not-a-real-key")
        script = CodexRecoveryScript()
        started_codex = start_codex_live("recovery-codex", env, script, "l2-rec-codex", os.path.join(root, "rc"),
                                         extra_tools=("amesh_wait",))
        if started_codex:
            model, server, server_errors, client, thread = started_codex
            try:
                completed = lambda msg: msg.get("method") == "turn/completed" and msg.get("params", {}).get("threadId") == thread
                first_at = user_turn(client, thread, "round 1")
                first_done = client.wait(completed, after=first_at)
                check("recovery-codex: the prepared thread stores its first turn",
                      first_done is not None and closes(1, json.dumps(client.seen[first_at:first_done + 1])), "")
                check("recovery-codex: the sender registers in the session's circle",
                      register_sender(env).get("ok") is True)

                def exec_round(number):
                    argv = [codex, "exec", "--remote", "unix://", "--json", "resume", thread, f"round {number}"]
                    process = subprocess.Popen(argv, env=env, cwd=work, stdin=subprocess.DEVNULL,
                                               stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                               start_new_session=not windows)
                    started.append(process)
                    return process

                after = last_seq(model)
                ask = dict(send_ask(env, "l2-rec-codex", "defer recovery"), label="put off and recovered", after=after)
                # the ask starts a turn of its own on the thread that stays loaded: the request
                # that carries it is that turn's, and the turn ends before exec may run
                deadline = time.monotonic() + STUCK
                carried = None
                while time.monotonic() < deadline:
                    # the request is recorded before the script answers it, so the ask being
                    # carried and the model having taken it must both be true before the wait
                    # ends: one without the other is a machine slower than the record
                    carried = next((entry for entry in model.requests()
                                    if entry["seq"] > after and entry["path"] in ROUTES
                                    and ask["cid"] in "\n".join(strings(entry["body"]))), None)
                    if carried is not None and ask["cid"] in script.handled:
                        break
                    time.sleep(0.2)
                check("recovery-codex: the ask starts a turn of its own and the model takes it",
                      carried is not None and ask["cid"] in script.handled,
                      f"carried {carried['seq'] if carried else None}")
                # exec will not start a turn beside the one the ask started: run it again, the
                # way a user does, and the round that finally runs carries the reminder
                for _ in range(20):
                    second = exec_round(2)
                    out, err = second.communicate(timeout=STUCK)
                    if b"already has an active turn" not in err:
                        break
                    print("     recovery-codex: round 2 met the turn the ask started; running it again", flush=True)
                    time.sleep(0.5)
                out, err = out.decode(errors="replace"), err.decode(errors="replace")
                check("recovery-codex: the recovery round ends", second.returncode == 0 and closes(2, out),
                      f"{err[-300:]}; {out[-300:]}")
                result = await_ack(env, ask)
                told = shared_checks("recovery-codex", env, model, script, ask, result)
                check_named("recovery-codex", model, ask, ask["after"], last_seq(model))
                check_asks("recovery-codex", model, script, [ask], "l2-rec-codex", env, 2, as_message=False, sender_inbox=told)
            finally:
                end(client.process)
                end(server)
                model.stop()
                stop_hub(env)

    # Pi: the ask's own run carries the reminder, the wait and the ack in its continuation
    pi = program("pi")
    if pi:
        home, env = profile_env("recovery-pi")
        script = PiRecoveryScript()
        model = FakeModel(script, os.path.join(root, "recovery-pi-model.jsonl")).start()
        agent = os.path.join(home, ".pi", "agent")
        os.makedirs(agent)
        env["PI_CODING_AGENT_DIR"] = agent
        with open(os.path.join(agent, "models.json"), "w", encoding="utf-8") as f:
            json.dump({"providers": {"stub": {"baseUrl": f"http://127.0.0.1:{model.port}/v1", "api": "openai-completions",
                                              "apiKey": "not-a-real-key", "models": [{"id": "stub-model"}]}}}, f)
        peer = "l2-rec-pi"
        code, _, err = run([exe, "setup", "pi", "--peer-id", peer], env)
        check("recovery-pi: amesh setup succeeds", code == 0, err[-300:])
        process, lines, errors = start([pi, "--mode", "rpc", "--provider", "stub", "--model", "stub-model",
                                        "--session-dir", os.path.join(home, "pi-sessions")], env)
        events = Events(lines)
        settled = lambda event: event.get("type") == "agent_settled"
        try:
            at = len(events.seen)
            process.stdin.write((json.dumps({"id": "req-1", "type": "prompt", "message": "round 1"}) + "\n").encode())
            process.stdin.flush()
            first = events.wait(settled, after=at)
            check("recovery-pi: round 1 settles", first is not None, "")
            check("recovery-pi: the sender registers in the session's circle",
                  register_sender(env).get("ok") is True)
            after = last_seq(model)
            ask = dict(send_ask(env, peer, "defer recovery"), label="put off and recovered", after=after)
            run_at = events.wait(lambda event: event.get("type") == "agent_start", after=first)
            run_end = events.wait(settled, after=run_at) if run_at is not None else None
            check("recovery-pi: the ask runs and its run, reminder and recovery and all, settles",
                  run_end is not None, f"{[event.get('type') for event in events.seen[-12:]]}")
            result = await_ack(env, ask)
            told = shared_checks("recovery-pi", env, model, script, ask, result)
            check_named("recovery-pi", model, ask, ask["after"], last_seq(model), allows_inbox=False)
            check_asks("recovery-pi", model, script, [ask], peer, env, 1, sender_inbox=told)
        finally:
            process.stdin.close()
            end(process)
            model.stop()
            stop_hub(env)

if __name__ == "__main__":
    try:
        for host in hosts:
            print(f"---- {host}", flush=True)
            try:
                {"claude": claude_session, "codex": codex_session, "codex-live": codex_live_session, "s3": claude_asks_codex,
                 "pi": pi_session, "opencode": opencode_session, "claude-life": claude_lifecycle_session,
                 "codex-compact": codex_compact_session, "pi-life": pi_lifecycle_session,
                 "boundaries": boundaries_session, "pi-bound": pi_bound_session,
                 "codex-bound": codex_bound_session, "hub-lifetime": hub_lifetime_session, "hub-lifetime2": lambda: hub_lifetime_session(graceful=True),
                 "recovery": recovery_session, "pi-session": pi_saved_session}[host]()
            except Exception as error:  # a spike that breaks reports, and the next host still runs
                check(f"the {host} spike runs to its end", False, repr(error))
        def leftovers():
            """processes still running the run's copy of amesh"""
            if windows:
                out = subprocess.run(["powershell", "-NoProfile", "-Command",
                                      "Get-CimInstance Win32_Process | Where-Object { $_.ExecutablePath -eq '"
                                      + exe.replace("'", "''") + "' } | ForEach-Object { $_.ProcessId }"],
                                     capture_output=True, text=True).stdout.split()
                return out
            out = subprocess.run(["ps", "-axo", "pid=,command="], capture_output=True, text=True).stdout
            return [line.split(None, 1)[0] for line in out.splitlines()
                    if any(line.split(None, 1)[-1].startswith(spelling) for spelling in (exe, os.path.realpath(exe)))]

        for process in started:
            end(process)
        for env in profiles:
            stop_hub(env)
        deadline = time.monotonic() + STUCK
        while leftovers() and time.monotonic() < deadline:
            time.sleep(0.5)
        left = leftovers()
        check("nothing of the run's amesh outlives the hosts and hubs", not left,
              "; ".join(f"{pid}: {program_of(pid)}" for pid in left))
        for pid in left:
            subprocess.run(["taskkill", "/PID", pid, "/F"] if windows else ["kill", "-9", pid], capture_output=True)
    finally:
        for process in started:
            end(process)
        for env in profiles:
            stop_hub(env)
        if failures or os.environ.get("AMESH_NATIVE_KEEP"):
            print(f"kept {root}: each host's model record and amesh state are there")
        else:
            shutil.rmtree(root, ignore_errors=True)

    print(f"{len(failures)} failed" if failures else "all checks passed")
    sys.exit(1 if failures else 0)
