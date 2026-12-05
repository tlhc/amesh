"""A native check of amesh setup and uninstall for Claude Code and Codex, Windows above all.

usage: python tests/native_setup.py <path to amesh or amesh.exe>

The run copies the binary into a directory whose name holds a space and Chinese characters,
gives setup a home of its own with --home and the hub the same home, and checks what a user
relies on:
- setup twice and uninstall once leave 1, 1 and 0 entries naming amesh in each host's hooks
  and MCP config, in the form the host takes: Claude Code the program and its words apart,
  Codex one line for the platform's shell (cmd.exe on Windows, sh elsewhere);
- entries that are not amesh's stay as they were, among them hooks whose program is amesh.cmd
  with amesh's very words;
- each installed session hook runs the way its host runs it, Claude Code starting the program
  with its words and Codex handing the line to %COMSPEC% /C ($SHELL -lc elsewhere): it exits 0
  and the hub lists its peer;
- setup --from moves every entry to another copy of amesh in the same form, and the trust it
  keeps for each Codex hook is the trust a fresh setup from that copy writes;
- on Windows a program path cmd.exe would expand is refused before setup writes anything, and
  only where a hook line has to name it.
Commands write to files, so a child that holds an output open cannot keep this script waiting.
Exit status 0 when every check holds.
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
import time
import tomllib
import urllib.request

windows = os.name == "nt"
failures = []

# a failing detail names a path, and this run's path carries CJK: a runner whose stdout is
# cp1252 must lose neither the line nor the checks that follow it
for stream in (sys.stdout, sys.stderr):
    stream.reconfigure(encoding="utf-8", errors="backslashreplace")


def check(name, ok, detail=""):
    print(("ok   " if ok else "FAIL ") + name + (f": {detail}" if detail and not ok else ""))
    if not ok:
        failures.append(name)


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


root = tempfile.mkdtemp(prefix="amesh-setup-")
work = os.path.join(root, "工作区")
os.makedirs(work)


def install(directory):
    """a copy of the binary in a directory of its own under the run's root"""
    path = os.path.join(root, directory, os.path.basename(sys.argv[1]))
    os.makedirs(os.path.dirname(path))
    shutil.copy2(sys.argv[1], path)
    return path


exe = install("amesh 安装")
copies = [exe]
home = os.path.join(root, "home")
os.makedirs(home)
bind = f"127.0.0.1:{free_port()}"
env = {k: v for k, v in os.environ.items() if not k.startswith(("AMESH_", "CLAUDE_", "CODEX_"))}
env.pop("HOME" if windows else "USERPROFILE", None)
env["USERPROFILE" if windows else "HOME"] = home
env["AMESH_BIND"] = bind
env["AMESH_HUB_START_SECS"] = "20"


def run(argv, stdin=b"", timeout=60):
    """exit code, stdout and stderr of a command: a list, or on Windows a string CreateProcess
    takes as the command line just as it is"""
    out_path, err_path = os.path.join(root, "out.txt"), os.path.join(root, "err.txt")
    with open(out_path, "wb") as out, open(err_path, "wb") as err:
        try:
            process = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=out, stderr=err, env=env, cwd=work)
        except OSError as error:
            return None, "", f"could not start: {error}"
        try:
            process.stdin.write(stdin)
            process.stdin.close()
        except OSError:
            pass
        try:
            code = process.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            process.kill()
            code = None
    with open(out_path, "rb") as f:
        stdout = f.read().decode(errors="replace")
    with open(err_path, "rb") as f:
        stderr = f.read().decode(errors="replace")
    return code, stdout, stderr


def read_json(path):
    try:
        with open(path, encoding="utf-8") as f:
            return json.load(f)
    except FileNotFoundError:
        return {}


def read_toml(path):
    try:
        with open(path, "rb") as f:
            return tomllib.load(f)
    except FileNotFoundError:
        return {}


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)


def paths(base):
    return {
        "claude": os.path.join(base, ".claude", "settings.json"),
        "claude mcp": os.path.join(base, ".claude.json"),
        "codex": os.path.join(base, ".codex", "hooks.json"),
        "codex config": os.path.join(base, ".codex", "config.toml"),
    }


files = paths(home)
CLAUDE_EVENTS = {"SessionStart": "session", "UserPromptSubmit": "prompt", "Stop": "stop",
                 "Notification": "notification", "PostToolUse": "tool"}
CODEX_EVENTS = {"SessionStart": "session", "UserPromptSubmit": "prompt", "Stop": "stop"}


def shell_word(text):
    """a word as the platform's shell for hook lines reads it: cmd.exe's double quotes, or
    POSIX single quotes"""
    return f'"{text}"' if windows else "'" + text.replace("'", "'\"'\"'") + "'"


def claude_hook(program, subcommand, peer):
    hook = {"type": "command", "command": program,
            "args": ["hook", subcommand, "--backend=claude-code", f"--peer-id={peer}"], "timeout": 10}
    if subcommand == "tool":
        hook["async"] = True
    return hook


def codex_hook(program, subcommand, peer):
    line = f"{shell_word(program)} hook {subcommand} --backend=codex --peer-id={shell_word(peer)}"
    return {"type": "command", "command": line, "timeout": 10}


def handlers(settings, event):
    return [h for group in settings.get("hooks", {}).get(event, []) for h in group.get("hooks", [])]


def naming(program):
    """handlers and MCP entries per host and event whose command names this program, in any form"""
    claude, codex = read_json(files["claude"]), read_json(files["codex"])
    counts = {f"claude {e}": sum(program in h.get("command", "") for h in handlers(claude, e)) for e in CLAUDE_EVENTS}
    counts |= {f"codex {e}": sum(program in h.get("command", "") for h in handlers(codex, e)) for e in CODEX_EVENTS}
    counts["claude mcp"] = int(read_json(files["claude mcp"]).get("mcpServers", {}).get("amesh", {}).get("command") == program)
    counts["codex mcp"] = int(read_toml(files["codex config"]).get("mcp_servers", {}).get("amesh", {}).get("command") == program)
    return counts


MATCHERS = {("claude", "Notification"): "permission_prompt|idle_prompt",
            ("claude", "PostToolUse"): "*",
            ("codex", "SessionStart"): "startup|resume|clear"}


def matcher_mismatch(settings, event, handler, expected):
    """the matcher on the group that holds this handler, or why it is not the one expected"""
    for group in settings.get("hooks", {}).get(event, []):
        if handler in group.get("hooks", []):
            return None if group.get("matcher") == expected else group.get("matcher", "<absent>")
    return "<no group holds it>"


def shapes(program):
    """whether each host's amesh hook has exactly the form that host takes, matcher included"""
    claude, codex = read_json(files["claude"]), read_json(files["codex"])
    wrong = [f"claude {e}" for e, sub in CLAUDE_EVENTS.items()
             if claude_hook(program, sub, "win-claude") not in handlers(claude, e)]
    wrong += [f"codex {e}" for e, sub in CODEX_EVENTS.items()
              if codex_hook(program, sub, "win-codex") not in handlers(codex, e)]
    # an event's hook only runs when the host's own condition holds, so the group's matcher is
    # part of the form: a missing one widens when the hook fires, a wrong one can keep it from
    # firing at all (Codex re-binds a session on resume through it)
    for host, settings, events, hook, peer in (
        ("claude", claude, CLAUDE_EVENTS, claude_hook, "win-claude"),
        ("codex", codex, CODEX_EVENTS, codex_hook, "win-codex"),
    ):
        for event, sub in events.items():
            handler = hook(program, sub, peer)
            if handler not in handlers(settings, event):
                continue
            expected = MATCHERS.get((host, event))
            got = matcher_mismatch(settings, event, handler, expected)
            if got is not None:
                wrong.append(f"{host} {event} matcher {got!r}, wanted {expected!r}")
    return wrong


def counted(name, program, expected):
    counts = naming(program)
    check(name, all(n == expected for n in counts.values()), json.dumps(counts))


shim = os.path.join(root, "tools", "amesh.cmd")
foreign_claude = [{"type": "command", "command": shim, "args": ["hook", "prompt", "--backend=claude-code"]},
                  {"type": "command", "command": "keep-me"}]
foreign_codex = [{"type": "command", "command": f"{shell_word(shim)} hook prompt --backend=codex"},
                 {"type": "command", "command": "keep-me"}]
write(files["claude"], json.dumps({"theme": "dark", "hooks": {"UserPromptSubmit": [{"hooks": foreign_claude}]}}))
write(files["claude mcp"], json.dumps({"mcpServers": {"other": {"command": "keep-me", "args": []}}}))
write(files["codex"], json.dumps({"hooks": {"UserPromptSubmit": [{"hooks": foreign_codex}]}}))
write(files["codex config"], '[mcp_servers.other]\ncommand = "keep-me"\n')


def foreign_kept(when):
    claude, codex = read_json(files["claude"]), read_json(files["codex"])
    kept = (claude.get("theme") == "dark"
            and claude.get("hooks", {}).get("UserPromptSubmit", [{}])[0].get("hooks") == foreign_claude
            and read_json(files["claude mcp"]).get("mcpServers", {}).get("other") == {"command": "keep-me", "args": []}
            and codex.get("hooks", {}).get("UserPromptSubmit", [{}])[0].get("hooks") == foreign_codex
            and read_toml(files["codex config"]).get("mcp_servers", {}).get("other") == {"command": "keep-me"})
    check(f"entries that are not amesh's stay as they were {when}", kept,
          json.dumps({"claude": claude.get("hooks", {}).get("UserPromptSubmit"),
                      "codex": codex.get("hooks", {}).get("UserPromptSubmit")}, ensure_ascii=False)[:600])


def snapshot_peers():
    try:
        with urllib.request.urlopen(f"http://{bind}/snapshot", timeout=2) as answer:
            return {row.get("peer_id"): row.get("backend") for row in json.loads(answer.read()).get("roster", [])}
    except OSError:
        return {}


def listening_pid():
    port = bind.rsplit(":", 1)[1]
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
    """the program file a process runs"""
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
            return name.value if k32.QueryFullProcessImageNameW(process, 0, name, ctypes.byref(size)) else None
        finally:
            k32.CloseHandle(process)
    out = subprocess.run(["ps", "-o", "comm=", "-p", pid], capture_output=True, text=True).stdout.strip()
    return out or None


def same_file(a, b):
    """one file under two spellings: the runner's TEMP is an 8.3 short name and macOS's /var is
    a link, while a process reports the long, resolved path"""
    return os.path.normcase(os.path.realpath(a)) == os.path.normcase(os.path.realpath(b))


def stop_hub():
    """stops the hub on this run's port when one of this run's copies of amesh runs it; true
    once nothing listens there"""
    pid = listening_pid()
    program = program_of(pid) if pid else None
    if pid and program and any(same_file(program, copy) for copy in copies):
        os.kill(int(pid), signal.SIGTERM)  # TerminateProcess on Windows
    elif pid:
        print(f"     left pid {pid} running {program}: it is not this run's")
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline and listening_pid():
        time.sleep(0.2)
    return listening_pid() is None


try:
    for round_ in ("once", "twice"):
        for host, peer in (("claude-code", "win-claude"), ("codex", "win-codex")):
            code, _, err = run([exe, "setup", host, "--home", home, "--peer-id", peer])
            check(f"setup {host} {round_} succeeds", code == 0, err[-400:])
        counted(f"setup {round_} leaves one entry per host and event", exe, 1)
    wrong = shapes(exe)
    check("each host's amesh hook has the form that host takes", not wrong,
          f"{wrong}: claude {handlers(read_json(files['claude']), 'SessionStart')} "
          f"codex {handlers(read_json(files['codex']), 'SessionStart')}")
    foreign_kept("through two setups")

    claude_session = next((h for h in handlers(read_json(files["claude"]), "SessionStart") if exe in h.get("command", "")), {})
    payload = lambda session: json.dumps({"session_id": session, "cwd": work, "hook_event_name": "SessionStart",
                                          "source": "startup"}).encode()
    code, _, err = run([claude_session.get("command", exe), *claude_session.get("args", [])], payload("win-claude-session"))
    check("Claude Code's session hook runs as its program and words", code == 0 and "args" in claude_session,
          f"exit {code}, handler {claude_session}, {err[-300:]}")
    codex_session = next((h for h in handlers(read_json(files["codex"]), "SessionStart") if exe in h.get("command", "")), {})
    line = codex_session.get("command", "")
    if windows:
        comspec = os.environ.get("COMSPEC", "cmd.exe")
        code, _, err = run(f'"{comspec}" /C "{line}"', payload("win-codex-thread"))
    else:
        code, _, err = run([os.environ.get("SHELL", "/bin/sh"), "-lc", line], payload("win-codex-thread"))
    check("Codex's session hook line runs in the platform's shell", code == 0, f"exit {code}, line {line!r}, {err[-300:]}")
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline and not {"win-claude", "win-codex"} <= snapshot_peers().keys():
        time.sleep(0.2)
    peers = snapshot_peers()
    check("the hub lists both sessions' peers",
          peers.get("win-claude") == "claude-code" and peers.get("win-codex") == "codex", json.dumps(peers))

    moved = install("第二份 amesh")
    copies.append(moved)
    for host in ("claude-code", "codex"):
        code, _, err = run([moved, "setup", host, "--home", home, "--from", exe])
        check(f"setup {host} --from moves to another copy", code == 0, err[-400:])
    counted("setup --from leaves nothing on the earlier copy", exe, 0)
    counted("setup --from leaves one entry per host and event on the new copy", moved, 1)
    wrong = shapes(moved)
    check("setup --from keeps each host's form and peer id", not wrong, str(wrong))
    foreign_kept("through setup --from")
    moved_claude = next((h for h in handlers(read_json(files["claude"]), "SessionStart") if moved in h.get("command", "")), {})
    code, _, err = run([moved_claude.get("command", moved), *moved_claude.get("args", [])], payload("win-claude-moved"))
    check("the moved Claude hook runs from a path with a space", code == 0,
          f"exit {code}, handler {moved_claude}, {err[-300:]}")
    moved_codex = next((h for h in handlers(read_json(files["codex"]), "SessionStart") if moved in h.get("command", "")), {})
    moved_line = moved_codex.get("command", "")
    if windows:
        code, _, err = run(f'"{os.environ.get("COMSPEC", "cmd.exe")}" /C "{moved_line}"', payload("win-codex-moved"))
    else:
        code, _, err = run([os.environ.get("SHELL", "/bin/sh"), "-lc", moved_line], payload("win-codex-moved"))
    check("the moved Codex hook line runs from a path with a space", code == 0,
          f"exit {code}, line {moved_line!r}, {err[-300:]}")

    fresh = os.path.join(root, "fresh")
    os.makedirs(fresh)
    code, _, err = run([moved, "setup", "codex", "--home", fresh, "--peer-id", "win-codex"])
    trust = lambda base: sorted(entry.get("trusted_hash") for entry in
                                read_toml(paths(base)["codex config"]).get("hooks", {}).get("state", {}).values())
    check("Codex trust after setup --from is the trust a fresh setup writes",
          code == 0 and len(trust(home)) == 3 and trust(home) == trust(fresh),
          f"exit {code} {err[-200:]} moved {trust(home)} fresh {trust(fresh)}")

    code, _, err = run([moved, "uninstall", "--home", home, "--apply", "true"])
    check("uninstall succeeds", code == 0, err[-400:])
    counted("uninstall leaves no entry naming amesh", moved, 0)
    foreign_kept("through uninstall")

    if windows:
        for directory in ("100%", "wow!"):
            program = install(directory)
            bare = os.path.join(root, f"home-{len(failures)}-{directory.strip('%!')}")
            os.makedirs(bare)
            code, _, err = run([program, "setup", "--home", bare])
            written = [os.path.join(d, f) for d, _, fs in os.walk(bare) for f in fs]
            check(f"setup refuses a program under {directory} and writes nothing",
                  code not in (0, None) and not written, f"exit {code}, wrote {written}, {err[-300:]}")
            code, _, err = run([program, "setup", "claude-code", "--home", bare])
            claude = handlers(read_json(paths(bare)["claude"]), "SessionStart")
            check(f"Claude Code alone takes a program under {directory}, no shell reading it",
                  code == 0 and any(h.get("command") == program for h in claude), f"exit {code}, {err[-300:]}")
finally:
    check("the hub this run started is stopped", stop_hub())
    shutil.rmtree(root, ignore_errors=True)
    check("the run's files are removed", not os.path.exists(root))

print(f"{len(failures)} failed" if failures else "all checks passed")
sys.exit(1 if failures else 0)
