"""A smoke run of a built amesh binary on the platform it was built for, Windows above all.

usage: python tests/native_smoke.py <path to amesh or amesh.exe>

It gives the run a home of its own (USERPROFILE on Windows, HOME elsewhere), a port of its
own and a working directory with a non-ASCII name, then checks what a first agent on a fresh
machine relies on: a hub started by a short-lived client outlives it, its log is cut once it
is over the cap, its state lands under that home, MCP answers, and a peer, a status and an
attachment go through. Exit status 0 when every check holds.
"""
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request

exe = os.path.abspath(sys.argv[1])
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


root = tempfile.mkdtemp(prefix="amesh-smoke-")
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
env["AMESH_HUB_START_SECS"] = "20"


def amesh(*args, stdin=None, timeout=60):
    return subprocess.run([exe, *args], input=stdin, capture_output=True, env=env, cwd=work, timeout=timeout)


def health():
    try:
        with urllib.request.urlopen(f"http://{bind}/health", timeout=2) as answer:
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
    """the program file of a process, to tell this run's hub from whatever else took the port"""
    if windows:
        out = subprocess.run(["powershell", "-NoProfile", "-Command", f"(Get-Process -Id {pid}).Path"],
                             capture_output=True, text=True).stdout.strip()
        return os.path.normcase(os.path.abspath(out)) if out else None
    out = subprocess.run(["ps", "-o", "command=", "-p", pid], capture_output=True, text=True).stdout.split()
    return os.path.abspath(out[0]) if out else None


def file_system(path):
    """the file system a path lives on, as Windows names it; the runners' drives are not all NTFS"""
    if not windows:
        return None
    import ctypes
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
    requests = [
        {"jsonrpc": "2.0", "id": 1, "method": "initialize",
         "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "smoke", "version": "0"}}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
    ]
    feed = "".join(json.dumps(r) + "\n" for r in requests).encode()
    started = time.monotonic()
    mcp = amesh("mcp", stdin=feed)
    replies = {}
    for line in mcp.stdout.decode(errors="replace").splitlines():
        try:
            reply = json.loads(line)
        except ValueError:
            continue
        if "id" in reply:
            replies[reply["id"]] = reply
    check("mcp exits once its input ends", mcp.returncode == 0, mcp.stderr.decode(errors="replace")[-400:])
    check("mcp answers initialize", "result" in replies.get(1, {}), str(replies.get(1))[:300])
    tools = replies.get(2, {}).get("result", {}).get("tools", [])
    check("mcp lists its tools", any(t.get("name") == "amesh_whoami" for t in tools), f"{len(tools)} tools")
    alive = health()
    check("a hub started by mcp outlives it", bool(alive and alive.get("ok") and alive.get("name") == "amesh"), str(alive))
    print(f"     cold start and mcp took {time.monotonic() - started:.1f} s")
    check("the hub cut the log that was over its cap", os.path.getsize(log) < 1_000_000, f"{os.path.getsize(log)} bytes")
    check("the state lands under the home", os.path.exists(os.path.join(state_dir, "state.db")), os.listdir(state_dir))

    status = amesh("status")
    try:
        daemon = json.loads(status.stdout)["daemon"]
    except (ValueError, KeyError):
        daemon = {}
    check("status reaches the hub", status.returncode == 0 and daemon.get("ok") is True, status.stderr.decode(errors="replace")[-300:])

    register = amesh("peer", "register", "--name", "smoke", "--backend", "pi", "--peer-id", "smoke-1", "--path", work)
    check("a peer registers", register.returncode == 0, register.stderr.decode(errors="replace")[-300:])
    listed = amesh("peer", "list")
    try:
        peers = json.loads(listed.stdout)
    except ValueError:
        peers = []
    check("the peer is listed", any(p.get("peer_id") == "smoke-1" for p in peers), listed.stdout[:300])

    blob = bytes(range(256)) * 4 + b"tail"
    upload = os.path.join(work, "附件.bin")
    with open(upload, "wb") as f:
        f.write(blob)
    attach = amesh("peer", "attach", upload)
    try:
        stored = json.loads(attach.stdout)["path"]
        with open(stored, "rb") as f:
            same = f.read() == blob
    except (ValueError, KeyError, OSError) as error:
        same, stored = False, str(error)
    check("an attachment arrives byte for byte", attach.returncode == 0 and same, f"{stored} {attach.stderr.decode(errors='replace')[-300:]}")
finally:
    pid = listening_pid()
    program = program_of(pid) if pid else None
    mine = os.path.normcase(exe) if windows else exe
    if pid and program == mine:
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
    shutil.rmtree(root, ignore_errors=True)

print(f"{len(failures)} failed" if failures else "all checks passed")
sys.exit(1 if failures else 0)
