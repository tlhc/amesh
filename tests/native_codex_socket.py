"""An acceptance run of the Codex local delivery transport: an amesh drainer against the
real Codex 0.172.0 App Server over its AF_UNIX control socket, Windows above all.

usage: python tests/native_codex_socket.py <path to amesh or amesh.exe> [--expect transport|no-transport]

The run copies the binary into a directory of its own and gives it a home of its own
(USERPROFILE on Windows, HOME elsewhere), a port of its own, a working directory with a
non-ASCII name and an empty CODEX_HOME, and starts the real `codex app-server --listen unix://`
against that CODEX_HOME. A drainer (`amesh hook ws --backend codex --peer-id ...`) joins the
hub the way a hook would, with CODEX_THREAD_ID naming a thread the empty App Server has not
loaded; a plain notify then reaches it.

- expect transport (the default, a build whose sys reaches the socket, candidate 2): the
  drainer's stderr shows "trusted thread ... is not loaded" within a bounded wait. That line
  comes only after the drainer connected to the App Server socket by its plain path, upgraded
  it to a WebSocket, completed initialize and asked thread/loaded/list, so it is evidence for
  the whole chain, not for one call.
- expect no-transport (a build whose sys cannot reach the socket, candidate 1): the line must
  not appear, while the drainer stays alive and keeps its live connection, so the absence
  means the transport is missing rather than the drainer.

What the hub's pending read shows for the peer while the drainer is live is recorded as
informational lines, not assertions. Commands write to files, so a child that holds an output
open cannot keep this script waiting. Exit status 0 when every check holds.
"""
import json
import os
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import time
import urllib.request

windows = os.name == "nt"
failures = []


def check(name, ok, detail=""):
    print(("ok   " if ok else "FAIL ") + name + (f": {detail}" if detail and not ok else ""))
    if not ok:
        failures.append(name)


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


expect = "transport"
rest = sys.argv[2:]
if len(rest) == 2 and rest[0] == "--expect":
    expect = rest[1]
elif len(rest) == 1 and rest[0].startswith("--expect="):
    expect = rest[0].split("=", 1)[1]
elif rest:
    sys.exit(f"usage: {sys.argv[0]} <amesh or amesh.exe> [--expect transport|no-transport]")
if expect not in ("transport", "no-transport"):
    sys.exit(f"usage: {sys.argv[0]} <amesh or amesh.exe> [--expect transport|no-transport]")

root = tempfile.mkdtemp(prefix="amxcs-", dir=(None if windows else "/tmp"))
exe = os.path.join(root, os.path.basename(sys.argv[1]))
shutil.copy2(sys.argv[1], exe)
home = os.path.join(root, "home")
work = os.path.join(root, "工作区")
# short on purpose: the App Server socket path is root + "cx" + the fixed 42 characters of
# app-server-control\app-server-control.sock, and a client connects by its plain path, which
# an AF_UNIX address cannot hold beyond 104 bytes on macOS and 108 on Windows
codex_home = os.path.join(root, "cx")
os.makedirs(home)
os.makedirs(work)
os.makedirs(codex_home)
port = free_port()
bind = f"127.0.0.1:{port}"
thread_id = "thread-c0de-xe-tran-sp0rt-probe"
env = {k: v for k, v in os.environ.items() if not k.startswith("AMESH_")}
env.pop("HOME" if windows else "USERPROFILE", None)
env["USERPROFILE" if windows else "HOME"] = home
env["AMESH_BIND"] = bind
env["AMESH_HUB_START_SECS"] = "20"
env["CODEX_HOME"] = codex_home
env["CODEX_THREAD_ID"] = thread_id
probe_text = "transport probe: deliver me to an App Server thread"
drainer_id = "codex-transport"
sender_id = "codex-sender"
log_paths = {}


def wait_for(name, probe, timeout, detail=""):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = probe()
        if value:
            return value
        time.sleep(0.2)
    return probe() if detail == "last" else None


def health():
    try:
        with urllib.request.urlopen(f"http://{bind}/health", timeout=2) as answer:
            return json.loads(answer.read())
    except OSError:
        return None


def get(path):
    try:
        with urllib.request.urlopen(f"http://{bind}{path}", timeout=2) as answer:
            return json.loads(answer.read())
    except OSError:
        return None


def post(path, body):
    request = urllib.request.Request(
        f"http://{bind}{path}",
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(request, timeout=5) as answer:
            return json.loads(answer.read())
    except OSError as error:
        return {"error": str(error)}


def hub_ok():
    answer = health()
    return bool(answer and answer.get("ok"))


def peer_view(peer_id):
    """the hub's own row for a peer: acks is the recv claim, queued the records it still owes"""
    snapshot = get("/snapshot") or {}
    for field in ("peers", "roster"):
        for row in snapshot.get(field) or []:
            if row.get("peer_id") == peer_id:
                return row
    return None


def amesh(*args, timeout=60):
    out_path, err_path = os.path.join(root, "out.txt"), os.path.join(root, "err.txt")
    with open(out_path, "wb") as out, open(err_path, "wb") as err:
        process = subprocess.Popen([exe, *args], stdin=subprocess.DEVNULL, stdout=out, stderr=err, env=env, cwd=work)
        try:
            code = process.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            process.kill()
            code = None
    with open(out_path, "rb") as f:
        stdout = f.read()
    with open(err_path, "rb") as f:
        stderr = f.read().decode(errors="replace")
    return code, stdout, stderr


def start(log_name, argv, new_session=False, extra_env=None):
    """a long-running child of this run: output to files, the pid returned for the cleanup"""
    out_path, err_path = os.path.join(root, f"{log_name}.out"), os.path.join(root, f"{log_name}.err")
    log_paths[log_name] = (out_path, err_path)
    run_env = dict(env)
    if extra_env:
        run_env.update(extra_env)
    options = {"stdin": subprocess.DEVNULL, "env": run_env, "cwd": work}
    if new_session and not windows:
        options["start_new_session"] = True
    with open(out_path, "wb") as out, open(err_path, "wb") as err:
        options["stdout"], options["stderr"] = out, err
        return subprocess.Popen(argv, **options)


def codex_native(shim):
    """the vendor binary the official 0.172.0 shim runs, when the install is npm's: its
    bin/codex.js spawns <platform package>/vendor/<triple>/bin/codex.exe with the arguments
    it was given, unchanged, adding only CODEX_MANAGED_PACKAGE_ROOT and
    CODEX_MANAGED_BY_NPM=1 to the environment. Spawning that binary here gives the run the
    server's real pid instead of the shim chain's, so the cleanup reaches it"""
    if not windows or not shim:
        return None, None
    bin_root = os.path.dirname(shim)
    for package, triple in (("@openai/codex-win32-x64", "x86_64-pc-windows-msvc"),
                            ("@openai/codex-win32-arm64", "aarch64-pc-windows-msvc")):
        exe = os.path.join(bin_root, "node_modules", package, "vendor", triple, "bin", "codex.exe")
        if os.path.exists(exe):
            managed_root = os.path.realpath(os.path.join(bin_root, "node_modules", "@openai", "codex"))
            return exe, {"CODEX_MANAGED_PACKAGE_ROOT": managed_root, "CODEX_MANAGED_BY_NPM": "1"}
    return None, None


def read_log(log_name):
    _, err_path = log_paths[log_name]
    with open(err_path, "rb") as f:
        return f.read().decode(errors="replace")


def stop(process, label, notes):
    """ends this run's child and records how it ended, so a leftover can be told apart from
    a process the run never held"""
    if process.poll() is not None:
        notes.append(f"{label} pid {process.pid} had already exited (code {process.poll()})")
        return
    if windows:
        subprocess.run(["taskkill", "/PID", str(process.pid), "/T", "/F"], capture_output=True)
    elif hasattr(os, "killpg"):
        try:
            os.killpg(process.pid, signal.SIGTERM)
        except OSError:
            process.terminate()
    else:
        process.terminate()
    try:
        process.wait(timeout=10)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()
    notes.append(f"{label} pid {process.pid} stopped (code {process.poll()})")


def remaining_files(base, limit=8):
    """a few paths still under the root, files first: a leftover names what holds it"""
    found = []
    for dirpath, _, files in os.walk(base):
        for name in files:
            found.append(os.path.relpath(os.path.join(dirpath, name), base))
            if len(found) >= limit:
                return found
    return found


def remove_tree(path):
    """rmtree that records the errors instead of swallowing them, so a leftover can be
    told apart from a path the run never wrote. A denied entry gets its read-only bit
    cleared and one retry: git writes pack files read-only, and Windows will not delete
    a read-only file however dead every process is"""
    errors = []

    def record(function, target, excinfo):
        error = excinfo if isinstance(excinfo, BaseException) else excinfo[1]
        if isinstance(error, PermissionError) and os.path.exists(target):
            try:
                os.chmod(target, stat.S_IWRITE)
                function(target)
                return
            except OSError as retry_error:
                error = retry_error
        if len(errors) < 4:
            errors.append(f"{target}: {error}")

    try:
        shutil.rmtree(path, onexc=record)
    except TypeError:
        shutil.rmtree(path, onerror=record)
    return errors


def program_of(pid):
    """the program file a process runs: this run's copy of the binary is in a directory no other
    run uses, and the directory has no space, so the first word of a Unix command line is it"""
    if windows:
        out = subprocess.run(["powershell", "-NoProfile", "-Command", f"(Get-Process -Id {pid}).Path"],
                             capture_output=True, text=True).stdout.strip()
    else:
        words = subprocess.run(["ps", "-o", "command=", "-p", pid], capture_output=True, text=True).stdout.split()
        out = words[0] if words else ""
    return out or None


def same_file(a, b):
    """one file under two spellings: the runner's TEMP is an 8.3 short name and macOS's
    /var is a link, while a process reports the long, resolved path"""
    return os.path.normcase(os.path.realpath(a)) == os.path.normcase(os.path.realpath(b))


def listening_pid():
    if windows:
        out = subprocess.run(["netstat", "-ano", "-p", "TCP"], capture_output=True, text=True).stdout
        for line in out.splitlines():
            parts = line.split()
            if len(parts) >= 5 and parts[1] == bind and parts[3] == "LISTENING":
                return parts[4]
        return None
    out = subprocess.run(["lsof", "-nP", f"-iTCP:{port}", "-sTCP:LISTEN", "-t"], capture_output=True, text=True).stdout
    return out.split()[0] if out.split() else None


codex_bin = shutil.which("codex") or shutil.which("codex.cmd") or shutil.which("codex.exe")
check("the codex command is on PATH", codex_bin is not None,
      f"shutil.which found no codex; install it first (npm install -g @openai/codex@0.172.0)")

sock = os.path.join(codex_home, "app-server-control", "app-server-control.sock")
drainer = None
server = None
notified = False
try:
    if codex_bin:
        native_bin, native_env = codex_native(codex_bin)
        if native_bin:
            print(f"     the App Server runs its vendor binary {native_bin} (the shim's own target)")
        else:
            print(f"     the App Server runs the shim {codex_bin}; no vendor binary was found beside it")
        # plugins off: an empty profile would otherwise clone the marketplace into
        # CODEX_HOME\.tmp\plugins-clone-*, and git leaves pack files read-only, which Windows
        # refuses to delete (WinError 5) even with every process gone
        server = start("app-server",
                       [native_bin or codex_bin, "--disable", "plugins",
                        "app-server", "--listen", "unix://"],
                       new_session=True, extra_env=native_env)
        check("the App Server binds its control socket",
              wait_for("sock", lambda: os.path.exists(sock), 30) is not None,
              f"{sock} never appeared; stderr: {read_log('app-server')[-300:]}")

    if not failures:
        drainer = start("drainer", [exe, "hook", "ws", "--peer-id", drainer_id, "--backend", "codex"])
        check("a hub comes up for the drainer", wait_for("health", hub_ok, 40) is not None)
        check("the drainer joins the hub",
              wait_for("peers", lambda: any(
                  p.get("peer_id") == drainer_id and p.get("status") == "online"
                  for p in (get("/peers") or [])
              ), 30) is not None)
        check("the drainer claims recv",
              wait_for("acks", lambda: (peer_view(drainer_id) or {}).get("acks") is True, 30) is not None,
              "the drainer is online but the hub never marked its connection as taking records")

    code, out, err = amesh("peer", "register", "--name", "codex-sender", "--backend", "pi", "--peer-id", sender_id, "--path", work)
    check("a sender registers", code == 0, err[-300:])

    if not failures:
        answer = post("/notify", {"from_peer": sender_id, "to_peer": drainer_id, "message": probe_text})
        notified = "error" not in answer
        check("the hub takes the notify", notified, str(answer)[:300])

        def not_loaded():
            return f"trusted thread {thread_id} is not loaded" in read_log("drainer")

        if expect == "transport":
            check("the drainer reaches the App Server and names its unloaded thread",
                  wait_for("line", not_loaded, 40) is not None,
                  f"the line never appeared; drainer stderr: {read_log('drainer')[-500:]}")
            # the thread is not loaded, so nothing was delivered. Keeping the recv claim is what
            # makes the queue below readable: acks true says the drainer is still there, queued
            # one says it has not acknowledged a record it could not hand over.
            check("the drainer keeps claiming recv while the thread is unloaded",
                  (peer_view(drainer_id) or {}).get("acks") is True,
                  "acks went false, so a queue below could not tell 'not delivered' from 'nobody is claiming'")
            check("the undelivered record is still owed",
                  wait_for("queued", lambda: (peer_view(drainer_id) or {}).get("queued") == 1, 15) is not None,
                  f"queued reads {(peer_view(drainer_id) or {}).get('queued')}: an ack here loses the record")
        else:
            deadline = time.monotonic() + 40
            while time.monotonic() < deadline and not not_loaded():
                time.sleep(0.2)
            server_alive = server is not None and server.poll() is None
            check("a build without the transport does not claim it",
                  not not_loaded() and drainer is not None and drainer.poll() is None
                  and server_alive and os.path.exists(sock),
                  "the line appeared, or the drainer or the App Server did: "
                  f"line={not_loaded()} drainer={'alive' if drainer and drainer.poll() is None else 'gone'} "
                  f"server={'alive' if server_alive else 'gone'} socket={os.path.exists(sock)}")
        if drainer is not None:
            print(f"     the drainer is {'still running' if drainer.poll() is None else 'gone'}")

        pending = get(f"/asks/pending?peer_id={drainer_id}") or {}
        inbox, lease = pending.get("inbox") or [], pending.get("lease")
        print(f"     pending while the drainer is live: inbox {len(inbox)}, lease {lease} "
              f"(recorded, not asserted: the recv promise holds the inbox)")
finally:
    notes = []
    if drainer is not None:
        stop(drainer, "drainer", notes)
    if notified and expect == "transport":
        check("the drainer's recv claim is gone with it",
              wait_for("acks", lambda: not (peer_view(drainer_id) or {}).get("acks", False), 15) is not None,
              "acks stayed true after the drainer stopped")
        code, out, err = amesh("peer", "asks", "--peer-id", drainer_id)
        try:
            inbox = (json.loads(out) or {}).get("inbox") or []
        except ValueError:
            inbox = []
        check("the record the App Server never took is claimable again",
              any(probe_text in json.dumps(row) for row in inbox),
              f"exit {code}, inbox {len(inbox)}: {err[-200:]}")
    if server is not None:
        stop(server, "app-server", notes)
    pid = listening_pid()
    program = program_of(pid) if pid else None
    if pid and program and same_file(program, exe):
        if windows:
            subprocess.run(["taskkill", "/PID", pid, "/F"], capture_output=True)
        else:
            subprocess.run(["kill", pid], capture_output=True)
    elif pid:
        check("the process on the port is this run's hub", False, f"pid {pid} runs {program}, left running")
    for _ in range(50):
        if health() is None:
            break
        time.sleep(0.1)
    check("this run's hub is gone", health() is None,
          f"pid {pid} still answers; " + "; ".join(notes))
    errors = []
    for _ in range(20):
        if not os.path.exists(root):
            break
        errors = remove_tree(root)
        if os.path.exists(root):
            time.sleep(0.6)
    held = remaining_files(root)
    sock_note = ("the control socket is still bound" if os.path.exists(sock)
                 else "the control socket is gone")
    check("this run's files are gone", not os.path.exists(root),
          f"{root} is still held; {sock_note}; "
          + "; ".join(notes + [f"left behind: {name}" for name in held] + errors))

print(f"{len(failures)} failed" if failures else "all checks passed")
sys.exit(1 if failures else 0)
