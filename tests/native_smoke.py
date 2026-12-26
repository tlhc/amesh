"""A smoke run of a built amesh binary on the platform it was built for, Windows above all.

usage: python tests/native_smoke.py <path to amesh or amesh.exe>

The run copies the binary into a directory of its own and gives it a home of its own
(USERPROFILE on Windows, HOME elsewhere), a port of its own and a working directory with a
non-ASCII name. It then checks what a first agent on a fresh machine relies on: a hub started
by a short-lived client outlives it, also when the host ends the client's whole process tree,
and the client's output still ends when the client does;
the hub cuts its log once it is over the cap and keeps its state under that home; MCP, a
status, a peer and an attachment go through. Commands write to files, so a child that holds
an output open cannot keep this script waiting. Exit status 0 when every check holds.
"""
import ctypes
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

windows = os.name == "nt"
failures = []
# how long a check waits for what must happen: only a hang lasts this long, so the limit never
# measures the machine
STUCK = 120


def check(name, ok, detail=""):
    print(("ok   " if ok else "FAIL ") + name + (f": {detail}" if detail and not ok else ""))
    if not ok:
        failures.append(name)


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


root = tempfile.mkdtemp(prefix="amesh-smoke-")
exe = os.path.join(root, os.path.basename(sys.argv[1]))
shutil.copy2(sys.argv[1], exe)
home = os.path.join(root, "home")
work = os.path.join(root, "工作区")
os.makedirs(home)
os.makedirs(work)
port = free_port()
bind = f"127.0.0.1:{port}"
env = {k: v for k, v in os.environ.items() if not k.startswith("AMESH_")}
env.pop("HOME" if windows else "USERPROFILE", None)
env["USERPROFILE" if windows else "HOME"] = home
env["AMESH_BIND"] = bind
env["AMESH_HUB_START_SECS"] = "60"
env["AMESH_GIT_SECS"] = "60"
env["AMESH_REQUEST_SECS"] = "60"


def amesh(*args, timeout=STUCK):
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


def wait_for(predicate):
    end = time.monotonic() + STUCK
    while time.monotonic() < end:
        if predicate():
            return True
        time.sleep(0.2)
    return False


def health():
    try:
        with urllib.request.urlopen(f"http://{bind}/health", timeout=STUCK) as answer:
            return json.loads(answer.read())
    except OSError:
        return None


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


def program_of(pid):
    """the program file a process runs: this run's copy of the binary is in a directory no other
    run uses, and the directory has no space, so the first word of a Unix command line is it"""
    if windows:
        from ctypes import wintypes
        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.OpenProcess.restype = wintypes.HANDLE
        k32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
        k32.QueryFullProcessImageNameW.argtypes = [wintypes.HANDLE, wintypes.DWORD, wintypes.LPWSTR,
                                                   ctypes.POINTER(wintypes.DWORD)]
        k32.CloseHandle.argtypes = [wintypes.HANDLE]
        process = k32.OpenProcess(0x1000, False, int(pid))  # PROCESS_QUERY_LIMITED_INFORMATION
        if not process:
            return None
        try:
            size = wintypes.DWORD(32768)
            name = ctypes.create_unicode_buffer(size.value)
            out = name.value if k32.QueryFullProcessImageNameW(process, 0, name, ctypes.byref(size)) else ""
        finally:
            k32.CloseHandle(process)
    else:
        words = subprocess.run(["ps", "-o", "command=", "-p", pid], capture_output=True, text=True).stdout.split()
        out = words[0] if words else ""
    return out or None


def same_file(a, b):
    """one file under two spellings: the runner's TEMP is an 8.3 short name and macOS's
    /var is a link, while a process reports the long, resolved path"""
    return os.path.normcase(os.path.realpath(a)) == os.path.normcase(os.path.realpath(b))


def stop_hub():
    """stops the process on this run's port when it runs this run's copy of the binary, and
    reports one that does not; true once nothing answers there"""
    pid = listening_pid()
    program = program_of(pid) if pid else None
    if pid and program and same_file(program, exe):
        os.kill(int(pid), signal.SIGTERM)  # TerminateProcess on Windows
    elif pid:
        check("the process on the port is this run's hub", False, f"pid {pid} runs {program}, left running")
    return wait_for(lambda: health() is None)


def file_system(path):
    """the file system a path lives on, as Windows names it; the runners' drives are not all NTFS"""
    name = ctypes.create_unicode_buffer(64)
    drive = os.path.splitdrive(os.path.abspath(path))[0] + "\\"
    ok = ctypes.windll.kernel32.GetVolumeInformationW(drive, None, 0, None, None, None, name, 64)
    return name.value if ok else None


if windows:
    print(f"     the run's files are on {file_system(root)}")
state_dir = os.path.join(home, ".amesh")
os.makedirs(state_dir)
log = os.path.join(state_dir, "serve.log")
with open(log, "wb") as f:
    f.write(b"x" * 1_200_000)

try:
    runner_denies_breakaway = False
    if windows:
        # The runner must exercise the same rejected creation flags as the first MCP spawn.
        try:
            subprocess.run([sys.executable, "-c", "pass"], timeout=STUCK,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                           creationflags=subprocess.DETACHED_PROCESS | subprocess.CREATE_NEW_PROCESS_GROUP
                           | subprocess.CREATE_BREAKAWAY_FROM_JOB)
        except OSError as error:
            if error.winerror == 5:
                runner_denies_breakaway = True
                print(f"     runner denies breakaway: {error}")
            else:
                print(f"UNAVAILABLE job lifetime stderr check: breakaway probe failed: {error}")
        else:
            print("UNAVAILABLE job lifetime stderr check: runner permits breakaway")
    requests = [
        {"jsonrpc": "2.0", "id": 1, "method": "initialize",
         "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "smoke", "version": "0"}}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
    ]
    started = time.monotonic()
    with open(os.path.join(root, "mcp-err.txt"), "wb") as err:
        mcp = subprocess.Popen([exe, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=err, env=env, cwd=work)
        lines = []
        ended = threading.Event()

        def collect():
            for line in mcp.stdout:
                lines.append(line)
            ended.set()

        reader = threading.Thread(target=collect, daemon=True)
        reader.start()
        mcp.stdin.write("".join(json.dumps(r) + "\n" for r in requests).encode())
        mcp.stdin.close()
        closed = time.monotonic()
        try:
            code = mcp.wait(timeout=STUCK)
        except subprocess.TimeoutExpired:
            mcp.kill()
            code = None
    check("mcp exits once its input ends", code == 0, f"exit {code}")
    reader.join(timeout=STUCK)
    check("mcp's output ends when mcp does", ended.is_set(),
          "still open after mcp exited: a process it started holds it" if reader.is_alive()
          else "reading it failed")
    replies = {}
    for line in lines:
        try:
            reply = json.loads(line)
        except ValueError:
            continue
        if "id" in reply:
            replies[reply["id"]] = reply
    check("mcp answers initialize", "result" in replies.get(1, {}), str(replies.get(1))[:300])
    tools = replies.get(2, {}).get("result", {}).get("tools", [])
    check("mcp lists its tools", any(t.get("name") == "amesh_whoami" for t in tools), f"{len(tools)} tools")
    alive = health()
    check("a hub started by mcp outlives it", bool(alive and alive.get("ok") and alive.get("name") == "amesh"), str(alive))
    print(f"     cold start and mcp took {time.monotonic() - started:.1f} s")
    if runner_denies_breakaway:
        marker = "the job that started this process keeps its children"
        with open(os.path.join(root, "mcp-err.txt"), encoding="utf-8", errors="replace") as f:
            stderr = f.read()
        with open(log, encoding="utf-8", errors="replace") as f:
            serve_log = f.read()
        check("the job lifetime warning is in serve.log",
              marker in serve_log and "amesh serve --background" in serve_log, serve_log[-600:])
        check("the job lifetime warning is not in the MCP stderr", marker not in stderr, stderr[-600:])
    check("the hub cut the log that was over its cap", os.path.getsize(log) < 1_000_000, f"{os.path.getsize(log)} bytes")
    check("the state lands under the home", os.path.exists(os.path.join(state_dir, "state.db")), os.listdir(state_dir))
    marker_path = os.path.join(state_dir, "state.db.pid")
    marker = ""
    if os.path.isfile(marker_path):
        with open(marker_path, encoding="utf-8") as f:
            marker = f.readline().strip()
    pid = listening_pid()
    check("the state marker names the listening hub", bool(pid) and marker.split(":", 1)[0] == pid,
          f"marker {marker!r}, listener {pid}")

    code, out, err = amesh("status")
    try:
        daemon = json.loads(out)["daemon"]
    except (ValueError, KeyError):
        daemon = {}
    check("status reaches the hub", code == 0 and daemon.get("ok") is True, err[-300:])

    code, out, err = amesh("peer", "register", "--name", "smoke", "--backend", "pi", "--peer-id", "smoke-1", "--path", work)
    check("a peer registers", code == 0, err[-300:])
    code, out, err = amesh("peer", "list")
    try:
        peers = json.loads(out)
    except ValueError:
        peers = []
    check("the peer is listed", any(p.get("peer_id") == "smoke-1" for p in peers), out[:300])

    blob = bytes(range(256)) * 4 + b"tail"
    upload = os.path.join(work, "附件.bin")
    with open(upload, "wb") as f:
        f.write(blob)
    code, out, err = amesh("peer", "attach", upload)
    try:
        stored = json.loads(out)["path"]
        with open(stored, "rb") as f:
            same = f.read() == blob
    except (ValueError, KeyError, OSError) as error:
        same, stored = False, str(error)
    check("an attachment arrives byte for byte", code == 0 and same, f"{stored} {err[-300:]}")

    # how long an idle mcp takes to exit once its input closes, with the hub already up
    idle_out = os.path.join(root, "idle-out.txt")
    with open(idle_out, "wb") as out, open(os.path.join(root, "idle-err.txt"), "wb") as err:
        idle = subprocess.Popen([exe, "mcp"], stdin=subprocess.PIPE, stdout=out, stderr=err, env=env, cwd=work)
        idle.stdin.write((json.dumps(requests[0]) + "\n").encode())
        idle.stdin.flush()

        def answered():
            with open(idle_out, "rb") as f:
                return b'"id":1' in f.read()

        replied = wait_for(answered)
        idle.stdin.close()
        closed = time.monotonic()
        try:
            idle.wait(timeout=STUCK)
        except subprocess.TimeoutExpired:
            idle.kill()
        exit_ms = (time.monotonic() - closed) * 1000
    print(f"     an idle mcp exited {exit_ms:.0f} ms after its input closed (answered first: {replied}); "
          f"Claude Code ends the tree of one still running at 300 ms")

    # Claude Code ends the whole process tree of an MCP server still running 300 ms after its
    # input closed, and before v2.1.296 at once; a hub that mcp started must not go with it
    check("the hub stops for the next check", stop_hub(), "this run's hub still answers")
    with open(os.path.join(root, "tree-err.txt"), "wb") as err:
        tree = subprocess.Popen([exe, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=err,
                                env=env, cwd=work, start_new_session=not windows)
        tree.stdin.write("".join(json.dumps(r) + "\n" for r in requests).encode())
        tree.stdin.flush()
        check("a fresh mcp starts the hub again", wait_for(lambda: bool((health() or {}).get("ok"))),
              "no hub answered")
        before = listening_pid()
        if windows:
            subprocess.run(["taskkill", "/PID", str(tree.pid), "/T", "/F"], capture_output=True)
        else:
            os.killpg(tree.pid, signal.SIGKILL)
        tree.wait(timeout=STUCK)
        try:
            tree.stdin.close()
        except OSError:
            pass
    time.sleep(1)
    after = listening_pid()
    check("a hub started by mcp outlives the host ending mcp's process tree",
          bool((health() or {}).get("ok")) and before is not None and after == before,
          f"the hub went with mcp's tree (port owner before {before}, after {after})")
finally:
    stop_hub()
    shutil.rmtree(root, ignore_errors=True)

print(f"{len(failures)} failed" if failures else "all checks passed")
sys.exit(1 if failures else 0)
