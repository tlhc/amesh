"""A Windows acceptance run of the Claude Code local delivery path: amesh hook ws writes
each inbound record into the host's named pipe as an auth frame and a user frame.

usage: python tests/native_claude_inbox.py <path to amesh.exe>

The run copies the binary into a directory of its own, gives it a home of its own
(USERPROFILE), a port of its own and a working directory with a non-ASCII name, and stands in
for Claude Code with a named pipe of this run's own, created duplex like the host's own server.
It checks the bytes amesh writes, that a write which no one reads yet still arrives whole, that a
pipe held busy leaves the record queued and delivers it once when freed, what a wrong token
looks like from amesh's side (a known limit: there is no receipt), that a write only queued and
never written is not acknowledged, the two arms of the recv gate, a socket path that is a plain
file, and a write-only open on an inbound-only pipe. Whether a record was acknowledged is read
from the hub's own queue count for the peer, which recv does not hide. Commands write to files,
so a child holding an output open cannot keep this script waiting. At the end it stops the hub
it started, after checking the listening process is this run's own copy, releases its stand-in
threads, and only then removes the directory. Exit status 0 when every check holds.

The stand-in is the only Windows API here: CreateNamedPipeW, ConnectNamedPipe, ReadFile,
DisconnectNamedPipe, CreateFileW, PeekNamedPipe and CloseHandle. Nothing about amesh's internals is assumed
beyond the contract in the job text.
"""
import ctypes
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
import uuid

windows = os.name == "nt"
failures = []


def check(name, ok, detail=""):
    print(("ok   " if ok else "FAIL ") + name + (f": {detail}" if detail and not ok else ""))
    if not ok:
        failures.append(name)


def note(text):
    print("note " + text)


# ---------------------------------------------------------------- the run's sandbox

root = tempfile.mkdtemp(prefix="amesh-cc-inbox-")
exe = os.path.join(root, os.path.basename(sys.argv[1]))
shutil.copy2(sys.argv[1], exe)
home = os.path.join(root, "home")
work = os.path.join(root, "工作区")
os.makedirs(home)
os.makedirs(work)
with socket.socket() as probe:
    probe.bind(("127.0.0.1", 0))
    port = probe.getsockname()[1]
bind = f"127.0.0.1:{port}"
base_env = {k: v for k, v in os.environ.items() if not k.startswith("AMESH_")}
for inherited in ("HOME", "CLAUDE_CODE_MESSAGING_SOCKET", "CLAUDE_CODE_MESSAGING_TOKEN",
                  "CLAUDE_CODE_SESSION_ID", "CLAUDE_CONFIG_DIR", "CODEX_THREAD_ID"):
    base_env.pop(inherited, None)
base_env["USERPROFILE"] = home
base_env["AMESH_BIND"] = bind
base_env["AMESH_HUB_START_SECS"] = "20"
base_env["AMESH_WS_BEAT_SECS"] = "1"
state_dir = os.path.join(home, ".amesh")
drainer_dir = os.path.join(state_dir, "state.db.drainers")
serial = 0


def amesh(*args, stdin_bytes=None, extra_env=None, timeout=60):
    """one amesh command, its output in files of its own, waited for with a bound"""
    global serial
    serial += 1
    out_path = os.path.join(root, f"out-{serial}.bin")
    err_path = os.path.join(root, f"err-{serial}.txt")
    env = dict(base_env)
    env.update(extra_env or {})
    stdin = subprocess.PIPE if stdin_bytes is not None else subprocess.DEVNULL
    with open(out_path, "wb") as out, open(err_path, "wb") as err:
        process = subprocess.Popen([exe, *args], stdin=stdin, stdout=out, stderr=err, env=env, cwd=work)
        if stdin_bytes is not None:
            try:
                process.stdin.write(stdin_bytes)
                process.stdin.close()
            except OSError:
                pass
        try:
            code = process.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
            code = None
    with open(out_path, "rb") as f:
        stdout = f.read()
    with open(err_path, "rb") as f:
        stderr = f.read().decode(errors="replace")
    return code, stdout, stderr


def http(path):
    try:
        with urllib.request.urlopen(f"http://{bind}{path}", timeout=4) as answer:
            return json.loads(answer.read())
    except (OSError, ValueError):
        return None


def http_post(path, payload):
    body = json.dumps(payload).encode()
    request = urllib.request.Request(f"http://{bind}{path}", data=body, method="POST",
                                     headers={"content-type": "application/json"})
    try:
        with urllib.request.urlopen(request, timeout=15) as answer:
            return json.loads(answer.read())
    except (OSError, ValueError) as error:
        return {"_error": str(error)}


def snapshot():
    return http("/snapshot") or {}


def peer_rows(snap):
    rows = []
    for field in ("peers", "roster"):
        rows.extend(snap.get(field) or [])
    return rows


def acks(peer):
    """the recv a drainer claims: the peer view's acks field, not its registration"""
    for row in peer_rows(snapshot()):
        if row.get("peer_id") == peer:
            return bool(row.get("acks"))
    return False


def queued(peer):
    """records the hub still owes this peer (PeerView.queued, hub inbox count): it only falls
    when the drainer acknowledges, so a recv-live peer cannot hide it the way pending does"""
    for row in peer_rows(snapshot()):
        if row.get("peer_id") == peer:
            return row.get("queued")
    return None


def pending(peer):
    """GET /asks/pending through the CLI: the record is claimable when its inbox is not empty"""
    code, out, err = amesh("peer", "asks", "--peer-id", peer)
    try:
        return json.loads(out)
    except ValueError:
        return {"_error": (err or out.decode(errors="replace"))[-300:]}


def wait_until(predicate, seconds, step=0.1):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if predicate():
            return True
        time.sleep(step)
    return False


def listening_pid():
    out = subprocess.run(["netstat", "-ano", "-p", "TCP"], capture_output=True, text=True).stdout
    for line in out.splitlines():
        parts = line.split()
        if len(parts) >= 5 and parts[1] == bind and parts[3] == "LISTENING":
            return parts[4]
    return None


def program_of(pid):
    """the program file a process runs: this run's copy sits in a directory no other run uses"""
    out = subprocess.run(["powershell", "-NoProfile", "-Command", f"(Get-Process -Id {pid}).Path"],
                         capture_output=True, text=True).stdout.strip()
    return out or None


def same_file(a, b):
    """one file under two spellings: the runner's TEMP is an 8.3 short name while a process
    reports the long, resolved path"""
    return os.path.normcase(os.path.realpath(a)) == os.path.normcase(os.path.realpath(b))


def register(peer, session=None):
    payload = {"session_id": session or uuid.uuid4().hex, "cwd": work}
    return amesh("hook", "session", "--backend", "claude-code", "--peer-id", peer,
                 stdin_bytes=json.dumps(payload).encode() + b"\n")


def notify(peer, body):
    return amesh("peer", "notify", peer, body, "--from-peer", "boss")


# ---------------------------------------------------------------- the host stand-in (named pipe)

PIPE_ACCESS_INBOUND = 0x00000001
PIPE_ACCESS_DUPLEX = 0x00000003  # what Claude Code's own server creates
PIPE_TYPE_BYTE = 0x00000000
PIPE_READMODE_BYTE = 0x00000000
PIPE_WAIT = 0x00000000
ERROR_PIPE_CONNECTED = 535
ERROR_PIPE_BUSY = 231
ERROR_BROKEN_PIPE = 109
ERROR_NO_DATA = 232
INVALID_HANDLE = ctypes.c_void_p(-1).value

if windows:
    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.CreateNamedPipeW.restype = ctypes.c_void_p
    k32.CreateNamedPipeW.argtypes = [ctypes.c_wchar_p, ctypes.c_uint32, ctypes.c_uint32,
                                     ctypes.c_uint32, ctypes.c_uint32, ctypes.c_uint32,
                                     ctypes.c_uint32, ctypes.c_void_p]
    k32.CreateFileW.restype = ctypes.c_void_p
    k32.CreateFileW.argtypes = [ctypes.c_wchar_p, ctypes.c_uint32, ctypes.c_uint32,
                                ctypes.c_void_p, ctypes.c_uint32, ctypes.c_uint32,
                                ctypes.c_void_p]
    k32.ConnectNamedPipe.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
    k32.DisconnectNamedPipe.argtypes = [ctypes.c_void_p]
    k32.ReadFile.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint32,
                             ctypes.POINTER(ctypes.c_uint32), ctypes.c_void_p]
    k32.CloseHandle.argtypes = [ctypes.c_void_p]
    k32.WaitNamedPipeW.argtypes = [ctypes.c_wchar_p, ctypes.c_uint32]
    k32.PeekNamedPipe.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint32,
                                  ctypes.c_void_p, ctypes.POINTER(ctypes.c_uint32),
                                  ctypes.c_void_p]


def last_error():
    return ctypes.get_last_error()


def create_instance(name, instances=1, in_buffer=64 * 1024, access=PIPE_ACCESS_DUPLEX):
    handle = k32.CreateNamedPipeW(name, access,
                                  PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                                  instances, 0, in_buffer, 0, None)
    if handle == INVALID_HANDLE:
        return None
    return handle


def accept(handle):
    if k32.ConnectNamedPipe(handle, None):
        return True
    return last_error() == ERROR_PIPE_CONNECTED


def peek_available(handle):
    """bytes already in the pipe, without consuming them: a write that fills the buffer has
    completed, one that cannot fit is still pending"""
    available = ctypes.c_uint32(0)
    if k32.PeekNamedPipe(handle, None, 0, None, ctypes.byref(available), None):
        return available.value
    return None


def read_until_closed(handle, seconds=30):
    chunks = []
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        buffer = ctypes.create_string_buffer(4096)
        read = ctypes.c_uint32(0)
        if k32.ReadFile(handle, buffer, 4096, ctypes.byref(read), None):
            if read.value == 0:
                break
            chunks.append(buffer.raw[: read.value])
            continue
        if last_error() in (ERROR_BROKEN_PIPE, ERROR_NO_DATA):
            break
        time.sleep(0.05)
    return b"".join(chunks)


standins = []


class StandIn:
    """the host's end of one pipe name: accept a connection, read what amesh wrote, keep it"""

    def __init__(self, name, read_delay=0.0, drop=None, connections=4, handle=None,
                 instances=2, access=PIPE_ACCESS_DUPLEX):
        self.name = name
        self.handle = handle
        self.instances = instances
        self.access = access
        self.read_delay = read_delay
        self.drop = drop or (lambda frames: None)  # returns a reason to drop, or None
        self.connections = connections
        self.received = []      # each entry: (frames, dropped_reason)
        self.error = None
        self.closed = threading.Event()
        self.pending = None      # the handle a thread is waiting on, if it is waiting
        self.lock = threading.Lock()
        self._thread = None
        standins.append(self)

    def start(self):
        self._thread = threading.Thread(target=self._serve, daemon=True)
        self._thread.start()
        return self

    def _serve(self):
        try:
            following = self.handle
            for index in range(self.connections):
                if self.closed.is_set():
                    if following is not None:
                        k32.CloseHandle(following)
                    return
                handle = following
                following = None
                while handle is None and not self.closed.is_set():
                    handle = create_instance(self.name, self.instances, access=self.access)
                    if handle is None:
                        time.sleep(0.05)
                if handle is None:
                    return
                with self.lock:
                    self.pending = handle
                if not accept(handle):
                    self.error = f"ConnectNamedPipe failed {last_error()}"
                    with self.lock:
                        self.pending = None
                    k32.CloseHandle(handle)
                    return
                if index == 0 and self.read_delay:
                    time.sleep(self.read_delay)
                data = read_until_closed(handle)
                with self.lock:
                    self.pending = None
                # the next instance exists before this one goes: the drainer probes the name on
                # every record and every beat, and a name with no instance reads as gone, so a
                # gap would make it yield instead of writing the next record. A host keeps
                # pending instances listening; so does this stand-in.
                if index + 1 < self.connections:
                    following = create_instance(self.name, self.instances, access=self.access)
                k32.DisconnectNamedPipe(handle)
                k32.CloseHandle(handle)
                frames = []
                for line in data.split(b"\n"):
                    if not line.strip():
                        continue
                    try:
                        frames.append(json.loads(line))
                    except ValueError:
                        frames.append({"_raw": line.decode(errors="replace")})
                if frames:
                    reason = self.drop(frames)
                    self.received.append((frames, reason))
        except Exception as error:  # noqa: BLE001 - the thread must not die silently
            self.error = f"{type(error).__name__}: {error}"

    def frames(self):
        return [frames for frames, reason in self.received if not reason]

    def wait(self, seconds, want=1):
        return wait_until(lambda: len(self.frames()) >= want, seconds)

    def stop(self):
        self.closed.set()

    def release(self, seconds=3.0):
        """nothing leaves holding a pipe or a directory: a client that connects and closes gives
        a thread blocked in ConnectNamedPipe an end of file, so it can close its handles and
        return. The drainers are stopped first, which ends a read that has a client."""
        self.closed.set()
        client = k32.CreateFileW(self.name, 0x40000000, 0, None, 3, 0, None)
        if client != INVALID_HANDLE:
            k32.CloseHandle(client)
        if self._thread is not None:
            self._thread.join(seconds)
        with self.lock:
            hanging = self.pending
        if hanging is not None:
            note(f"a stand-in thread is still waiting on its pipe: {self.name}")


def hold_instance(name):
    """one instance, connected to this script, so a second connect gets ERROR_PIPE_BUSY"""
    server = create_instance(name, instances=1)
    if server is None:
        return None, None
    client = k32.CreateFileW(name, 0x40000000, 0, None, 3, 0, None)  # GENERIC_WRITE: this side never reads
    if client == INVALID_HANDLE:
        k32.CloseHandle(server)
        return None, None
    if not accept(server):
        error = last_error()
        k32.CloseHandle(client)
        k32.CloseHandle(server)
        return None, error
    return server, client


def probe_pipe_form():
    """the host names its pipe under \\.\\pipe\\LOCAL\\; a Windows that refuses that directory
    would fail every check for one reason, so the form is probed once and the flat one used
    with a note rather than hiding the answer"""
    if not windows:
        return "LOCAL\\"
    for form in ("LOCAL\\", ""):
        name = "\\\\.\\pipe\\" + form + "cc-msg-probe-" + uuid.uuid4().hex
        handle = create_instance(name)
        if handle is not None:
            k32.CloseHandle(handle)
            if form != "LOCAL\\":
                note("this Windows refuses a named pipe under \\.\\pipe\\LOCAL\\; using \\.\\pipe\\ directly")
            return form
    return "LOCAL\\"


PIPE_FORM = probe_pipe_form()


def pipe_name():
    """the name the drainer is handed: the host's own shape, built the same way"""
    return "\\\\.\\pipe\\" + PIPE_FORM + "cc-msg-" + uuid.uuid4().hex


TOKEN = uuid.uuid4().hex
drainers = []


def start_drainer(peer, pipe, token=TOKEN, timeout=30):
    extra = {"CLAUDE_CODE_MESSAGING_SOCKET": pipe}
    if token is not None:
        extra["CLAUDE_CODE_MESSAGING_TOKEN"] = token
    env = dict(base_env)
    env.update(extra)
    out_path = os.path.join(root, f"drainer-{peer}-out.txt")
    err_path = os.path.join(root, f"drainer-{peer}-err.txt")
    out = open(out_path, "wb")
    err = open(err_path, "wb")
    process = subprocess.Popen([exe, "hook", "ws", "--peer-id", peer], stdin=subprocess.DEVNULL,
                               stdout=out, stderr=err, env=env, cwd=work)
    drainers.append((process, out, err))
    return process, err_path


def stop_drainer(process):
    """a drainer that refused its target has already exited; killing it then is not an event"""
    if process.poll() is None:
        process.kill()
    process.wait()


def drainer_log_text(peer):
    path = os.path.join(drainer_dir, f"hook-ws-{peer}.log")
    try:
        with open(path, "rb") as f:
            return f.read().decode(errors="replace")
    except OSError:
        return ""


def scenario(tag, token=TOKEN, read_delay=0.0, drop=None):
    """a peer, a pipe of its own, and a drainer claiming recv for it"""
    peer = f"cc-{tag}"
    name = pipe_name()
    side = StandIn(name, read_delay=read_delay, drop=drop).start()
    register(peer)
    process, err_path = start_drainer(peer, name, token)
    claimed = wait_until(lambda: acks(peer), 20)
    if not claimed:
        note(f"{tag}: the drainer never claimed recv; its stderr is {err_path}")
    return peer, name, side, process, claimed


try:
    # a short-lived client starts the hub: `status` only reads /health and would fail cold
    code, out, err = register("cc-warm")
    check("a claude-code session registers and starts the hub", code == 0, err[-300:])
    code, out, err = amesh("status")
    check("the hub answers status", code == 0 and b'"ok"' in out, (err or out.decode(errors="replace"))[-300:])
    code, out, err = amesh("peer", "register", "--name", "boss", "--backend", "pi",
                           "--peer-id", "boss", "--path", work)
    check("a sender registers", code == 0, err[-300:])

    # (1) the frames, in order, with the exact token
    peer, name, side, process, claimed = scenario("frames")
    check("1 the drainer claims recv with a token", claimed,
          "no acks in the snapshot (peers/roster)")
    body = "hello-from-the-stand-in-c1"
    notify(peer, body)
    got = side.wait(20)
    frames = side.frames()[0] if got else []
    check("1 the stand-in receives two frames", got and len(frames) == 2,
          f"{len(frames)} frames, stand-in error {side.error}")
    auth = frames[0] if frames else {}
    check("1 the first frame authenticates with the drainer's token",
          auth.get("type") == "auth" and auth.get("token") == TOKEN, str(frames[:1])[:300])
    second = frames[1] if len(frames) > 1 else {}
    check("1 the second frame carries the notified body",
          second.get("type") == "user"
          and second.get("message", {}).get("role") == "user"
          and body in second.get("message", {}).get("content", ""), str(second)[:300])
    check("1 an acknowledged record leaves the hub's queue",
          wait_until(lambda: queued(peer) == 0, 15), f"queued reads {queued(peer)}")
    side.stop()
    stop_drainer(process)

    # (2) a host that starts reading late still gets both lines: the write is one stream
    peer, name, side, process, claimed = scenario("late", read_delay=1.2)
    body = "hello-from-the-stand-in-c2"
    notify(peer, body)
    got = side.wait(20)
    frames = side.frames()[0] if got else []
    check("2 frames written before the host reads arrive whole",
          got and len(frames) == 2, f"{len(frames)} frames, stand-in error {side.error}")
    check("2 the late read still holds the body",
          bool(frames) and body in json.dumps(frames[-1]), str(frames)[:300])
    side.stop()
    stop_drainer(process)

    # (3) a pipe held busy: the record waits, then arrives exactly once
    peer = "cc-busy"
    name = pipe_name()
    busy_server, busy_client = hold_instance(name)
    if busy_server is None:
        check("3 the stand-in holds one instance busy", False, "CreateNamedPipeW/CreateFileW failed")
    else:
        register(peer)
        process, err_path = start_drainer(peer, name)
        wait_until(lambda: acks(peer), 20)
        body = "hello-from-the-stand-in-c3"
        notify(peer, body)
        time.sleep(1.5)  # several inject attempts inside the 2 s busy budget
        # a busy pipe still exists: WaitNamedPipeW has to tell busy from gone, or the drainer
        # yields on the first record and the walk below is never reached
        check("3 a busy inbox does not read as gone", process.poll() is None,
              "the drainer exited while the pipe was busy")
        # the instance is freed without closing it: the name never has zero instances, so the
        # drainer's probe cannot read this handover as gone either
        k32.CloseHandle(busy_client)
        k32.DisconnectNamedPipe(busy_server)
        side = StandIn(name, handle=busy_server, instances=1).start()
        got = side.wait(30)
        frames = side.frames()[0] if got else []
        tail = ""
        if not got:
            with open(err_path, "rb") as err_file:
                tail = " drainer stderr: " + err_file.read().decode(errors="replace")[-300:]
        check("3 the record arrives once the pipe is free", got and body in json.dumps(frames),
              f"{len(frames)} frames, stand-in error {side.error}{tail}")
        time.sleep(3)
        holds = sum(1 for frames in side.frames() if body in json.dumps(frames))
        check("3 the record arrives exactly once", holds == 1, f"{holds} deliveries")
        side.stop()
        stop_drainer(process)

    # (4) a wrong token: the stand-in drops it as the host would; amesh cannot tell (no receipt)
    seen = {}

    def drop_on_mismatch(frames):
        if frames and frames[0].get("type") == "auth" and frames[0].get("token") != TOKEN:
            seen["token"] = frames[0].get("token")
            seen["frames"] = frames
            return "wrong token"
        return None

    peer = "cc-token"
    name = pipe_name()
    side = StandIn(name, drop=drop_on_mismatch).start()
    register(peer)
    process, err_path = start_drainer(peer, name, token="wrong-token-" + uuid.uuid4().hex[:8])
    wait_until(lambda: acks(peer), 20)
    body = "hello-from-the-stand-in-c4"
    notify(peer, body)
    got = wait_until(lambda: "token" in seen, 20)
    check("4 the drainer sends the token it was given", got and seen.get("token", "").startswith("wrong-token-"),
          str(seen.get("token"))[:120])
    time.sleep(3)
    retries = len(side.received)
    note(f"known limit: the stand-in dropped a wrong-token record; amesh heard nothing "
         f"(connections seen: {retries}) — the protocol has no receipt")
    check("4 a dropped wrong token is not retried (known limit)", retries == 1, f"{retries} connections")
    side.stop()
    stop_drainer(process)

    # (5a) the gate, positive: recv claimed, so the hook inbox is empty while it is held
    peer, name, side, process, claimed = scenario("gate-yes")
    check("5a the drainer claims recv", claimed, "no acks in the snapshot")
    body = "gate-positive-body"
    notify(peer, body)
    side.wait(20)
    held = pending(peer)
    check("5a a plain notify is not claimable while recv is held", held.get("inbox") == [],
          str(held)[:300])
    # the drainer is still alive here: reading pending before stopping it is the point
    side.stop()
    stop_drainer(process)

    # (5b) the gate, negative: no token, no drainer, the hook inbox delivers
    peer = "cc-gate-no"
    register(peer)
    code, out, err = amesh("hook", "ws", "--peer-id", peer,
                           extra_env={"CLAUDE_CODE_MESSAGING_SOCKET": pipe_name()}, timeout=10)
    text = (out.decode(errors="replace") + err)
    check("5b without a token hook ws exits 0",
          code == 0, "still draining after 10 s: recv would be claimed" if code is None else f"exit {code}: {text[-300:]}")
    check("5b without a token it names CLAUDE_CODE_MESSAGING_TOKEN",
          "CLAUDE_CODE_MESSAGING_TOKEN" in text, text[-300:])
    listed = any(row.get("peer_id") == peer for row in peer_rows(snapshot()))
    check("5b the peer is registered before the gate is read", listed, "the peer is missing from the snapshot")
    check("5b without a token no recv is claimed", not acks(peer), "acks turned true")
    body = "gate-negative-body"
    notify(peer, body)
    claimable, inbox = {}, []
    for _ in range(20):
        claimable = pending(peer)
        inbox = claimable.get("inbox") or []
        if inbox:
            break
        time.sleep(0.5)
    check("5b the notify is claimable through the hook inbox",
          any(body in json.dumps(row) for row in inbox), str(claimable)[:300])

    # (6) an overlapped write that is only queued must not be acked: a record the host never
    #     reads has to survive, and arrive once, when a reading instance appears
    peer = "cc-pend"
    name = pipe_name()
    small = create_instance(name, instances=2, in_buffer=512)
    if small is None:
        check("6 the stand-in makes an instance with a small buffer", False,
              f"CreateNamedPipeW failed {last_error()}")
    else:
        register(peer)
        process, err_path = start_drainer(peer, name)
        check("6 the drainer claims recv before the write", wait_until(lambda: acks(peer), 20),
              "no acks in the snapshot")
        # over any pipe buffer, and too long for a Windows command line: the hub's own endpoint
        body = "pend-" + uuid.uuid4().hex + "-" + "x" * (64 * 1024)
        posted = http_post("/notify", {"from_peer": "boss", "to_peer": peer, "message": body})
        check("6 the large notify is accepted", "error" not in posted and "_error" not in posted,
              str(posted)[:200])
        connected = threading.Event()

        def accept_small():
            if accept(small):
                connected.set()

        threading.Thread(target=accept_small, daemon=True).start()
        check("6 the drainer connects to the small instance", connected.wait(20), "no client arrived")
        # the hub's own count of records it still owes: it does not fall when a record goes onto
        # the socket, only when the drainer acknowledges it
        check("6 the record waits in the hub's queue", wait_until(lambda: queued(peer) == 1, 15),
              f"queued reads {queued(peer)}")
        time.sleep(3)  # well past the 2 s budget an overlapped write is given
        check("6 the queued record is still owed after the write budget", queued(peer) == 1,
              f"queued reads {queued(peer)} while the write could not have completed")
        available = peek_available(small)
        written = len(body.encode())
        note(f"fixture only, not a verdict: {available} of {written} bytes had reached the pipe, "
             "and fewer than written means the write cannot have completed")
        with open(err_path, "rb") as err_file:
            drainer_err = err_file.read().decode(errors="replace")
        note("drainer reported a failed inject: "
             + ("yes" if "inbox inject failed" in drainer_err else "no")
             + " (the P1 report says f917020 treats a queued write as done; if so this line is "
             "what a fix adds, and its absence is not by itself a verdict)")
        # a reading instance exists before the pending one closes: the name never disappears,
        # so the drainer cannot read the handover as "inbox socket gone"
        second = create_instance(name, instances=2)
        k32.CloseHandle(small)  # closed without reading: the pending write fails
        check("6 the record is still owed after the pipe closed", queued(peer) == 1,
              f"queued reads {queued(peer)}")
        side = StandIn(name, handle=second, instances=2).start()
        got = side.wait(40)
        frames = side.frames()[0] if got else []
        content = frames[-1].get("message", {}).get("content", "") if frames else ""
        check("6 the record arrives complete once the pipe is read",
              got and len(frames) == 2 and body in content,
              f"{len(frames)} frames, content {len(content)} chars of body {len(body)}, "
              f"stand-in error {side.error}, drainer exit {process.poll()}")
        time.sleep(3)
        holds = sum(1 for seen_frames in side.frames()
                    if seen_frames and body in seen_frames[-1].get("message", {}).get("content", ""))
        check("6 the record arrives exactly once", holds == 1, f"{holds} deliveries")
        check("6 the acknowledged record leaves the hub's queue",
              wait_until(lambda: queued(peer) == 0, 15), f"queued reads {queued(peer)}")
        side.stop()
        stop_drainer(process)

    # (7) a socket path that is a regular file: it is not a pipe, so nothing may be opened at it
    #     or written into it, and the record has to stay owed when that drainer is gone
    peer = "cc-file"
    path = os.path.join(root, "inbox-not-a-pipe.bin")
    planted = b"this is a regular file, not a pipe\n"
    with open(path, "wb") as planted_file:
        planted_file.write(planted)
    register(peer)
    process, err_path = start_drainer(peer, path)
    wait_until(lambda: acks(peer), 10)  # refusing the target outright is also a pass here
    body = "regular-file-body"
    notify(peer, body)
    time.sleep(3)  # beats in which an open or a write would have happened
    with open(path, "rb") as changed_file:
        after = changed_file.read()
    check("7 a path that is a regular file is left untouched", after == planted,
          f"{len(after)} bytes now, {len(planted)} planted")
    stop_drainer(process)
    # stopping the drainer is what lets the hub show the record again: recv hides it while live
    check("7 the drainer stops holding recv", wait_until(lambda: not acks(peer), 15),
          "acks stayed true, so an owed record would be hidden")
    held = pending(peer)
    rows = held.get("inbox") or []
    check("7 the record is still owed after that drainer stops",
          any(body in json.dumps(row) for row in rows), str(held)[:300])
    with open(err_path, "rb") as err_file:
        said = err_file.read().decode(errors="replace").strip().splitlines()
    note("drainer last line for the regular file: " + (said[-1][:200] if said else "(nothing)"))

    # (8) a write-only client on an inbound-only pipe: a fix that opens write-only reaches this
    #     pipe, while an open asking for read and write cannot, which is where the control stops
    #     before any check above can say anything about completion
    peer = "cc-inbound"
    name = pipe_name()
    inbound = create_instance(name, access=PIPE_ACCESS_INBOUND)
    if inbound is None:
        check("8 the stand-in makes an inbound-only instance", False,
              f"CreateNamedPipeW failed {last_error()}")
    else:
        side = StandIn(name, handle=inbound, instances=1, access=PIPE_ACCESS_INBOUND).start()
        register(peer)
        process, err_path = start_drainer(peer, name)
        check("8 the drainer claims recv", wait_until(lambda: acks(peer), 20),
              "no acks in the snapshot")
        body = "inbound-only-body"
        notify(peer, body)
        got = side.wait(20)
        frames = side.frames()[0] if got else []
        content = frames[-1].get("message", {}).get("content", "") if frames else ""
        with open(err_path, "rb") as err_file:
            said = err_file.read().decode(errors="replace").strip().splitlines()
        check("8 a write-only open reaches an inbound-only pipe",
              got and len(frames) == 2 and body in content,
              f"{len(frames)} frames, stand-in error {side.error}, drainer said "
              + (said[-1][:200] if said else "(nothing)"))
        side.stop()
        stop_drainer(process)

except Exception as error:  # noqa: BLE001 - a crashed script must still report
    check("the run reached its end", False, f"{type(error).__name__}: {error}")
finally:
    # drainers first: stopping one ends a read a stand-in is waiting on, which is what lets that
    # thread close its handles instead of sitting in ReadFile while the run tears down
    for process, out, err in drainers:
        if process.poll() is None:
            process.kill()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                pass
        out.close()
        err.close()
    for side in standins:
        side.release()
    # the hub this run started, and only that one: the port is this run's own, and the process
    # has to be the copy this run made before anything is stopped
    pid = listening_pid()
    program = program_of(pid) if pid else None
    stopped = False
    if pid and program and same_file(program, exe):
        subprocess.run(["taskkill", "/PID", pid, "/F"], capture_output=True)
        stopped = True
    elif pid:
        check("the process on this run's port is this run's hub", False,
              f"pid {pid} runs {program}, left running")
    for _ in range(50):
        if http("/health") is None:
            break
        time.sleep(0.1)
    if stopped and http("/health") is not None:
        note("the hub on this run's port still answers after it was stopped")
    if os.path.exists(state_dir):
        log = drainer_log_text("cc-frames")
        if log.strip():
            note("drainer log (cc-frames) tail: " + log.strip().splitlines()[-1][:200])
    shutil.rmtree(root, ignore_errors=True)

print(f"{len(failures)} failed" if failures else "all checks passed")
sys.exit(1 if failures else 0)
