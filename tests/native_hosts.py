"""Real agent hosts in sessions against a scripted model, Windows above all.

usage: python tests/native_hosts.py <path to amesh or amesh.exe> [claude] [codex] [codex-live] [pi] [opencode] [s3]

Each host runs in a profile of its own (home, config, data and sessions under the run's root),
against tests/fake_model.py on a loopback port, with amesh set up for it the way a user sets it
up and a hub of the run's own. A scenario holds one session for many rounds, as a user does:
the model calls amesh_whoami, a peer of the run's own asks while the session is idle and while a
model call is held open, and the model acks each ask once with the nonce its sender made. s3 asks
from a Claude Code session to a Codex thread and back. The checks read what each host sent the
model, the host's own events and the hub's state. Exit status 0 when every check holds; after a
failure the run's directory stays for a look.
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

windows = os.name == "nt"
failures = []
for stream in (sys.stdout, sys.stderr):
    stream.reconfigure(encoding="utf-8", errors="backslashreplace")


def check(name, ok, detail=""):
    print(("ok   " if ok else "FAIL ") + name + (f": {detail}" if detail and not ok else ""), flush=True)
    if not ok:
        failures.append(name)


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


# short on purpose: Codex's App Server socket is CODEX_HOME + the 42 characters of
# app-server-control/app-server-control.sock, which an AF_UNIX address holds only up to 104
# bytes on macOS and 108 on Windows
root = tempfile.mkdtemp(prefix="amxh-", dir=(None if windows else "/tmp"))
work = os.path.join(root, "工作区")
os.makedirs(work)
exe = os.path.join(root, "amesh 安装", os.path.basename(sys.argv[1]))
os.makedirs(os.path.dirname(exe))
shutil.copy2(sys.argv[1], exe)
hosts = sys.argv[2:] or ["claude", "codex", "codex-live", "pi", "opencode", "s3",
                         "claude-life", "codex-compact", "pi-life", "boundaries"]
capture_hook = os.path.join(root, "capture_hook.py")
with open(capture_hook, "w", encoding="utf-8") as f:
    f.write("import json, os, sys\nwith open(os.environ['HOOK_CAPTURE_FILE'], 'a', encoding='utf-8') as out:\n"
            "    out.write(json.dumps({'stdin': sys.stdin.read()}) + '\\n')\n")
started = []
profiles = []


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
    env["AMESH_HUB_START_SECS"] = "20"
    profiles.append(env)
    return home, env


def program(name):
    found = shutil.which(name, path=os.environ.get("PATH"))
    check(f"{name} is on PATH", found is not None)
    return found


def run(argv, env, timeout=120):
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
            except ProcessLookupError:
                process.kill()
    try:
        process.wait(timeout=10)
    except subprocess.TimeoutExpired:
        pass


def peers(env):
    try:
        with urllib.request.urlopen(f"http://{env['AMESH_BIND']}/peers", timeout=2) as answer:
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
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline and any(same_file(program_of(pid), exe) for pid in listening_pids(address)):
        time.sleep(0.2)


# amesh renders a peer message as <peer-message from="@a" to="@b" type="ask" correlation-id="..."
# record-id="...">, and the OpenCode plugin as <peer-message type="ask" from_peer="a" to_peer="b"
# correlation_id="...">; a body never holds another opening tag. A hook that reminds the model
# of what it still owes lists the open asks as JSON after "Pending asks:"
PEER_MESSAGE = re.compile(r'<peer-message((?:\s+[\w-]+="[^"]*")*)>((?:(?!<peer-message).)*?)</peer-message>', re.S)
ATTRIBUTE = re.compile(r'([\w-]+)="([^"]*)"')
PENDING = re.compile(r'Pending asks:\s*(\[.*?\n\])', re.S)
# the start of the one instruction a list adds for its rows that name an ask by id and sender
READ_BACK = "Rows that name only a correlation_id and from_peer"


def peer_messages(text):
    """(type, correlation id, body, "message" or "pending") of each peer message text delivers,
    and of each open ask a hook lists"""
    for match in PEER_MESSAGE.finditer(text):
        attributes = {key.replace("_", "-"): value for key, value in ATTRIBUTE.findall(match.group(1))}
        if attributes.get("correlation-id"):
            yield attributes.get("type"), attributes["correlation-id"], match.group(2).strip(), "message"
    for match in PENDING.finditer(text):
        try:
            rows = json.loads(match.group(1))
        except ValueError:
            continue
        for row in rows if isinstance(rows, list) else []:
            if isinstance(row, dict) and row.get("open") and row.get("correlation_id"):
                yield "ask", row["correlation_id"], str(row.get("text", "")).strip(), "pending"


def peer_asks(text):
    """(correlation id, body, form) of each ask in text"""
    return [(cid, body, form) for kind, cid, body, form in peer_messages(text) if kind == "ask"]


def closes(number, text):
    """whether text carries a closing reply that names round number among what it handled"""
    return re.search(rf'done: [^"]*?\bround {number}\b', text) is not None


def asks_in(body):
    """correlation id -> how many times the request carries that ask as a peer message"""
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
    host's side calls (a title, say) and get a plain answer."""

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
            if rebuilt and cid in self.restorable and all(form == "pending" for _, form in shows):
                self.restored.append(cid)
            elif cid in self.handled:
                self.duplicates.append(f"{cid} shown again after the model had it ({where})")
            elif not side:
                fresh[cid] = shows[0][0]
        if rebuilt:
            self.restorable = set()
        return fresh

    def __call__(self, path, body):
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
            release.wait(120)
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
            self.problems.append(f"{name} is not among the tools offered: {sorted(tools)[:40]}")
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

    def wait(self, done, after=0, seconds=120):
        """the index of the first event at or past after that satisfies done, or None in time"""
        index, deadline = after, time.monotonic() + seconds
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


def amesh_json(env, *args, timeout=120):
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


def await_ack(env, ask, seconds=90):
    ask["result"] = amesh_json(env, "peer", "wait", ask["cid"], "--timeout-seconds", str(seconds), timeout=seconds + 30)
    return ask["result"]


def snapshot(env):
    try:
        with urllib.request.urlopen(f"http://{env['AMESH_BIND']}/snapshot", timeout=2) as answer:
            return json.loads(answer.read())
    except (OSError, ValueError):
        return {}


def carries_history(host, requests, last_round, first_round, asks, as_message):
    """the last of requests naming round last_round still carries every round since first_round
    before it and each of asks (once, where it came as a peer message)"""
    last = next((entry["body"] for entry in reversed(requests) if f"round {last_round}" in json.dumps(entry["body"])), {})
    history, carried = json.dumps(last), asks_in(last)
    missing = [n for n in range(first_round, last_round) if not re.search(rf"\bround {n}\b", history)]
    kept = [ask["cid"] in asks_seen(last) and (carried.get(ask["cid"]) == 1 or not as_message) for ask in asks]
    since = f" since round {first_round}" if first_round > 1 else ""
    check(f"{host}: round {last_round} still carries every earlier round{since} and each ask"
          + (" once" if as_message else ""), not missing and all(kept), f"missing rounds {missing}, asks {carried}")


def session_of(env, peer_id):
    """the session id the hub holds for a peer, from its peer list (the snapshot leaves it out)"""
    rows = amesh_json(env, "peer", "list")
    return next((row.get("session_id") for row in rows if isinstance(row, dict) and row.get("peer_id") == peer_id),
                None) if isinstance(rows, list) else None


def check_asks(host, model, script, asks, peer_id, env, last_round, as_message=True, compaction=None):
    """the hub comes to owe the session nothing, each ask reached the model after it was sent, was
    shown to it once and acked once with its own nonce, and the last round still carries every
    earlier one and each ask (once, where it came as a peer message; Codex between exec runs gets
    them from its hooks' pending lists). A compaction splits the history at its requests: of the
    requests before it, the compacted round's last carries what came before; of the requests
    after it, the last round's carries what came since. A host keeps old rounds through a
    compaction, so neither half looks into the other's requests"""
    # a drainer settles a record once it finds its receipt (a steered one on its next beat), so the
    # hub gets a while; anything delivered again meanwhile shows in the checks after it
    deadline = time.monotonic() + 30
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
    for ask in asks:
        cid, result = ask["cid"], ask.get("result") or {}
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


def start_claude(name, home, env, script, peer_id):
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
    # -p has no one to ask for a tool's permission, so the three amesh tools a script calls are
    # allowed up front, and nothing else
    # a hook of the run's own beside amesh's records what each UserPromptSubmit is handed: the
    # prompt of a turn a peer message starts, or joins, is that message
    env["HOOK_CAPTURE_FILE"] = os.path.join(root, f"{peer_id}-prompts.jsonl")
    capture = {"hooks": [{"type": "command", "command": sys.executable, "args": [capture_hook]}]}
    settings = {"crossSessionInbound": "accept", "hooks": {"UserPromptSubmit": [capture], "SessionStart": [capture]}}
    process, lines, errors = start([claude, "-p", "--input-format", "stream-json", "--output-format", "stream-json",
                                    "--verbose", "--settings", json.dumps(settings),
                                    "--allowedTools", "mcp__amesh__amesh_whoami,mcp__amesh__amesh_ack,mcp__amesh__amesh_ask"], env)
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
    rows = []
    for match in PENDING.finditer(text):
        try:
            listed = json.loads(match.group(1))
        except ValueError:
            continue
        rows += [row for row in listed if isinstance(row, dict)] if isinstance(listed, list) else []
    return rows


def compaction_begins(model, script):
    """marks where the model's requests stand as the host starts summarizing"""
    script.begin_compaction()
    return {"from_seq": last_seq(model), "began": time.time()}


def compaction_ends(compaction, model, script, still_open, compacted_round):
    """marks where the summary requests end, and lets the asks still open come back once"""
    script.end_compaction(still_open)
    return dict(compaction, to_seq=last_seq(model), round=compacted_round)


def first_turn_request(model, after):
    """the first model call past seq after that offers tools: a turn's, not a side call's or a
    token count's"""
    return next((entry for entry in model.requests() if entry["seq"] > after and entry["path"] in ROUTES
                 and isinstance(entry["body"], dict) and offered_tools(entry["body"])), None)


def check_named(host, model, ask, after, before):
    """every reminder of the ask put off between seq after and seq before names it by its id and
    sender alone, its text left out, and each list naming asks that way carries the shared
    instruction for reading them back once (Claude renders a stop's reason twice, so a request
    can hold the same list twice); there is at least one such reminder"""
    exact = {"correlation_id": ask["cid"], "from_peer": "l2-sender"}
    reminders, wrong = [], []
    for entry in model.requests():
        if not (after < entry["seq"] <= before) or entry["path"] not in ROUTES or not isinstance(entry["body"], dict):
            continue
        text = "\n".join(strings(latest_input(entry["path"], entry["body"])))
        rows = [row for row in pending_rows(text) if row.get("correlation_id") == ask["cid"]]
        if not rows:
            continue
        reminders.append(entry["seq"])
        naming = sum(1 for match in PENDING.finditer(text)
                     if any(set(row) == {"correlation_id", "from_peer"} for row in pending_rows(match.group(0))))
        if not (all(row == exact for row in rows) and ask["nonce"] not in text and text.count(READ_BACK) == naming):
            wrong.append((entry["seq"], rows[:2], text.count(READ_BACK), naming))
    check(f"{host}: every reminder of the ask put off names it by id and sender alone, with one reading instruction a list",
          bool(reminders) and not wrong, f"reminders {reminders}; wrong {json.dumps(wrong)[:400]}")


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
        process.wait(timeout=20)
    except subprocess.TimeoutExpired:
        pass
    end(process)


def claude_session():
    """eight rounds in one Claude Code session over stream-json: whoami after loading the tool
    through ToolSearch, one ask while Claude is idle, one while a closing text is held, one while
    a tool call is held, and one the model puts off to the next round, which the Stop hook's
    reminder names without its text"""
    home, env = profile_env("claude")
    script = Script(whoami_rounds={1, 6}, holds={4, 6})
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
                           and ask["cid"] in json.dumps(event), seconds=30)

    for number in range(1, 9):
        sent_at = events.drain()
        send_user(process, f"round {number}")
        busy = None
        hold = script.holds.get(number)
        if hold:
            holding, release = hold
            held = holding.wait(60)
            check(f"claude: round {number}'s model call is held open", held)
            if held:
                busy = dict(send_ask(env, "l2-claude", f"busy-{number}"), label=f"busy in round {number}")
                asks.append(busy)
                time.sleep(1.5)
            release.set()
        end_at = events.wait(result, after=sent_at, seconds=90)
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
                  at is not None and at > end_at and events.wait(result, after=at, seconds=60) is not None)
        if number == 7:
            # the seq is taken before the ask goes out: the host may run its turn, reminder and
            # all, before the sending command returns
            after = last_seq(model)
            deferred = dict(send_ask(env, "l2-claude", "defer"), label="put off to the next round", after=after)
            asks.append(deferred)
            started_at = events.wait(lambda event: event.get("type") == "assistant"
                                     and deferred["cid"] in json.dumps(event), after=end_at, seconds=60)
            ended_at = events.wait(result, after=started_at, seconds=60) if started_at is not None else None
            look = amesh_json(env, "peer", "wait", deferred["cid"], "--timeout-seconds", "0")
            check("claude: an ask the model puts off ends its turn open", ended_at is not None and look.get("open") is True,
                  json.dumps(look)[:300])
            # the user compacts while the ask is still open, and the summary drops it
            compaction = compaction_begins(model, script)
            compact_at = events.drain()
            send_user(process, "/compact")
            boundary = events.wait(lambda event: event.get("type") == "system"
                                   and event.get("subtype") == "compact_boundary", after=compact_at, seconds=90)
            done = events.wait(result, after=boundary, seconds=30) if boundary is not None else None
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
                      at is not None and at > sent_at and events.wait(result, after=at, seconds=60) is not None)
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
    quit_claude(process)
    model.stop()
    stop_hub(env)


def claude_lifecycle_session():
    """WP1 (Claude Code): an automatic compaction, /clear, and two asks open at once"""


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
    # exec has no one to approve an MCP call and cancels it, so the three amesh tools the script
    # calls are approved up front, and nothing else
    with open(os.path.join(codex_home, "config.toml"), "a", encoding="utf-8") as f:
        f.write("".join(f'\n[mcp_servers.amesh.tools.{tool}]\napproval_mode = "approve"\n'
                        for tool in ("amesh_whoami", "amesh_ack", "amesh_ask")))
    server, _, server_errors = start([codex, "--disable", "plugins", "app-server", "--listen", "unix://"], env)
    socket_path = os.path.join(codex_home, "app-server-control", "app-server-control.sock")
    deadline = time.monotonic() + 30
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
                if holding.wait(60):
                    asks.append(dict(send_ask(env, "l2-codex", "busy"), label=f"busy in round {number}"))
                    time.sleep(1.5)
                release.set()
            try:
                out, err = process.communicate(timeout=120)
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
            await_ack(env, asks[0], seconds=30)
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

    def __init__(self, codex, env, socket_path):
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
        if "method" in message and "id" in message:
            self.send({"id": message["id"], "error": {"code": -32601, "message": "this client approves nothing"}})
        return message

    def request(self, method, params, seconds=60):
        self.next_id += 1
        self.send({"id": self.next_id, "method": method, "params": params})
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            message = self.take(min(0.5, deadline - time.monotonic()))
            if message and message.get("id") == self.next_id and "method" not in message:
                return message
        return {"error": f"no answer to {method} in {seconds} s"}

    def wait(self, done, after=0, seconds=90):
        """the index in seen of the first message at or past after that satisfies done, or None"""
        index, deadline = after, time.monotonic() + seconds
        while True:
            while index < len(self.seen):
                if done(self.seen[index]):
                    return index
                index += 1
            left = deadline - time.monotonic()
            if left <= 0:
                return None
            self.take(min(0.5, left))


def start_codex_live(name, env, script, peer_id, codex_home):
    """a Codex App Server set up by amesh, against a scripted model of its own, and a thread on it
    held loaded by an AppClient: (model, server, server stderr lines, client, thread id), or None
    without Codex"""
    codex = program("codex")
    if not codex:
        return None
    model = FakeModel(script, os.path.join(root, f"{peer_id}-model.jsonl")).start()
    os.makedirs(codex_home)
    env = dict(env, CODEX_HOME=codex_home, STUB_API_KEY="not-a-real-key")
    with open(os.path.join(codex_home, "config.toml"), "w", encoding="utf-8") as f:
        f.write('model = "stub-model"\nmodel_provider = "stub"\n\n[model_providers.stub]\nname = "stub"\n'
                f'base_url = "http://127.0.0.1:{model.port}/v1"\nenv_key = "STUB_API_KEY"\nwire_api = "responses"\n'
                'requires_openai_auth = false\nsupports_websockets = false\n')
    code, _, err = run([exe, "setup", "codex", "--peer-id", peer_id], env)
    check(f"{name}: amesh setup codex succeeds", code == 0, err[-300:])
    # no one approves an MCP call for this client, so the three amesh tools a script calls are
    # approved up front, and nothing else
    with open(os.path.join(codex_home, "config.toml"), "a", encoding="utf-8") as f:
        f.write("".join(f'\n[mcp_servers.amesh.tools.{tool}]\napproval_mode = "approve"\n'
                        for tool in ("amesh_whoami", "amesh_ack", "amesh_ask")))
    socket_path = os.path.join(codex_home, "app-server-control", "app-server-control.sock")
    check(f"{name}: the App Server socket path fits an AF_UNIX address", len(os.path.realpath(socket_path).encode()) < 100,
          f"{len(os.path.realpath(socket_path).encode())} bytes: {os.path.realpath(socket_path)}")
    server, _, server_errors = start([codex, "--disable", "plugins", "app-server", "--listen", "unix://"], env)
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline and not os.path.exists(socket_path) and server.poll() is None:
        time.sleep(0.2)
    client = AppClient(codex, env, socket_path)
    answer = client.request("initialize", {"clientInfo": {"name": "amesh-native-check", "title": "amesh native check",
                                                          "version": "0"}})
    check(f"{name}: the App Server takes a client through the proxy", "result" in answer, str(answer)[:300])
    client.send({"method": "initialized", "params": {}})
    answer = client.request("thread/start", {"cwd": work})
    thread = ((answer.get("result") or {}).get("thread") or {}).get("id")
    check(f"{name}: a thread starts", thread is not None, str(answer)[:300])
    return model, server, server_errors, client, thread


def user_turn(client, thread, text):
    """starts a turn with text and returns where in client.seen it began"""
    sent_at = len(client.seen)
    client.request("turn/start", {"threadId": thread, "input": [{"type": "text", "text": text, "textElements": []}]})
    return sent_at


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
            if holding.wait(60):
                asks.append(dict(send_ask(env, "l2-codex-live", "busy"), label=f"busy in round {number}"))
                time.sleep(1.5)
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
            started_at = client.wait(lambda message: message.get("method") == "turn/started", after=end_at + 1, seconds=60)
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
            started_at = client.wait(lambda message: message.get("method") == "turn/started", after=end_at + 1, seconds=60)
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
                                    and "contextCompaction" in json.dumps(message), after=compact_seen, seconds=90)
            finished = client.wait(lambda message: completed(message) and on_thread(message),
                                   after=compacted, seconds=30) if compacted is not None else None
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
    end(client.process)
    end(server)
    model.stop()
    stop_hub(env)


def codex_compact_session():
    """WP2 (Codex): an automatic compaction in the middle of a turn, a resumed exec run with an ask
    put off, and two asks open at once"""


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
    turn_at = client.wait(lambda message: message.get("method") == "turn/started", after=codex_at, seconds=60)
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
                          after=asked_at or 0, seconds=60)
    check("s3: the answer reaches Claude's model as an ack peer message",
          back_at is not None and (cid, f"got {nonce}") in claude_script.acks,
          f"acks {claude_script.acks}; last events {[event.get('type') for event in events.seen[-8:]]}")
    check("s3: Claude's turn for the answer ends", back_at is not None and events.wait(result, after=back_at) is not None)
    check("s3: each ask and ack is shown to each model once", not codex_script.duplicates and not claude_script.duplicates,
          "; ".join(codex_script.duplicates + claude_script.duplicates)[:600])
    deadline = time.monotonic() + 30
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
            if holding.wait(60):
                asks.append(dict(send_ask(env, "l2-pi", "busy-text" if number == 10 else "busy-tool"), label=f"busy in round {number}"))
                time.sleep(1.5)
            released_at = events.drain()
            release.set()
        end_at = events.wait(settled, after=prompt_at, seconds=90)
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
            run_at = events.wait(lambda event: event.get("type") == "agent_start", after=end_at + 1, seconds=60)
            check("pi: an ask to an idle session starts a run of its own", run_at is not None)
            if run_at is not None:
                events.wait(settled, after=run_at, seconds=90)
        if number == 12:
            # the seq is taken before the ask goes out: the host may run its turn, reminder and
            # all, before the sending command returns
            after = last_seq(model)
            deferred = dict(send_ask(env, "l2-pi", "defer"), label="put off to the next round", after=after)
            asks.append(deferred)
            run_at = events.wait(lambda event: event.get("type") == "agent_start", after=end_at + 1, seconds=60)
            done_at = events.wait(settled, after=run_at, seconds=90) if run_at is not None else None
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
                                    and event.get("id") == "compact-1", after=compact_at, seconds=90)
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
        check_named("pi", model, deferred, deferred["after"], compaction["from_seq"])
        check_restored("pi", model, script, deferred, "l2-pi", compaction)
    check_asks("pi", model, script, asks, "l2-pi", env, 20, compaction=compaction)
    process.stdin.close()
    end(process)
    model.stop()
    stop_hub(env)


class LifecycleScript(Script):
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
    script = LifecycleScript(holds={4})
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

    def wait_settle(at, seconds=180):
        return events.wait(settled, after=at, seconds=seconds)

    def prompt(number, seconds=180):
        at = send(number)
        return at, wait_settle(at, seconds)

    def run_after(index, seconds=120):
        """the run an ask starts on an idle session, waited for its settle"""
        at = events.wait(lambda event: event.get("type") == "agent_start", after=index + 1, seconds=60)
        return events.wait(settled, after=at, seconds=seconds) if at is not None else None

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
        deadline = time.monotonic() + 30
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
        check_named("pi-life", model, deferred, deferred["after"], compactions[0]["from_seq"])
        await_ack(env, deferred)
        check_asks("pi-life", model, script, [deferred], peer, env, 2, compaction=compactions[0])

        # 2. two asks open at once: one list naming both, and the next overflow hands each back once
        third_at, third_end = prompt(3)
        check("pi-life: round 3 settles", third_end is not None,
              f"{[event.get('type') for event in events.seen[third_at:]][:12]}")
        holding, release = script.holds[4]
        fourth_at = send(4)
        held = holding.wait(60)
        check("pi-life: the round that carries two asks reaches the model call it holds", held,
              f"{[event.get('type') for event in events.seen[fourth_at:]][:16]}")
        if not held:
            return
        one, two = put_off("defer two one"), put_off("defer two two")
        time.sleep(1.5)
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
            check_named("pi-life", model, ask, ask["after"], compactions[1]["from_seq"])
        exact = [{"correlation_id": ask["cid"], "from_peer": "l2-sender"} for ask in (one, two)]
        together = []
        for entry in model.requests():
            if entry["seq"] >= compactions[1]["from_seq"] or entry["path"] not in ROUTES:
                continue
            text = new_input(entry)
            lists = [pending_rows(match.group(0)) for match in PENDING.finditer(text)]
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
                                and event.get("command") == "new_session", after=switch_at, seconds=60)
        answer = events.seen[answer_at] if answer_at is not None else {}
        check("pi-life: the session switches",
              answer.get("success") is True and not (answer.get("data") or {}).get("cancelled"),
              json.dumps(answer)[:300])
        # the switch registers the new session with the hub on its own: only then is the ask of the
        # old one closed, and only then can a prompt be asked what the new session is owed
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline and session_of(env, peer) in (None, old_session):
            time.sleep(0.2)
        sixth_at, sixth_end = prompt(6)
        check("pi-life: the round in the new session settles", sixth_end is not None,
              f"{[event.get('type') for event in events.seen[sixth_at:]][:16]}")
        check("pi-life: the hub holds the session that replaced the old one",
              bool(session_of(env, peer)) and session_of(env, peer) != old_session,
              f"{old_session} -> {session_of(env, peer)}")
        closed = await_ack(env, gate, seconds=30)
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
    deadline = time.monotonic() + 30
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
            if holding.wait(60):
                asks.append(dict(send_ask(env, peer_id, "busy"), label=f"busy in round {number}"))
                time.sleep(1.5)
            release.set()
        try:
            out, err = process.communicate(timeout=120)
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


def boundaries_session():
    """WP4: a hub restarted while an ask it showed is open, and a peer's name taken by a new session"""


try:
    for host in hosts:
        print(f"---- {host}", flush=True)
        try:
            {"claude": claude_session, "codex": codex_session, "codex-live": codex_live_session, "s3": claude_asks_codex,
             "pi": pi_session, "opencode": opencode_session, "claude-life": claude_lifecycle_session,
             "codex-compact": codex_compact_session, "pi-life": pi_lifecycle_session,
             "boundaries": boundaries_session}[host]()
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
    deadline = time.monotonic() + 30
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
