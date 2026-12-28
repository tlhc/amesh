"""A native check of amesh setup and uninstall for Claude Code and Codex, Windows above all.

usage: python tests/native_setup.py <path to amesh or amesh.exe>

The run copies the binary into a directory whose name holds a space and Chinese characters,
gives setup a home of its own with --home and the hub the same home, and checks what a user
relies on:
- setup twice and uninstall once leave 1, 1 and 0 entries naming amesh in each host's hooks
  and MCP config, in the form this platform writes: Claude Code the program and its words
  apart on Windows and one shell line elsewhere, Codex one line for its session shell
  (PowerShell on Windows, sh elsewhere);
- entries that are not amesh's stay as they were, among them hooks whose program is amesh.cmd
  with amesh's very words;
- each installed session hook runs the way its host runs it, Claude Code starting the program
  with its words on Windows and handing its line to the shell elsewhere, Codex handing the
  line to PowerShell ($SHELL -lc elsewhere): it exits 0 and the hub lists its peer;
- setup --from moves every freshly installed entry to another copy of amesh in the same form,
  and the trust it keeps for each Codex hook is the trust a fresh setup from that copy writes;
- on Windows, paths that need quoting (including characters cmd.exe would expand) are accepted
  by the PowerShell hook; a bare line also runs in cmd.exe;
- a real Codex (hooks/list over its app-server) trusts amesh's hooks after setup, and keeps a
  hook the user approved and turned off approved and off when setup or uninstall moves it,
  while a hook never approved stays so;
- Pi's and OpenCode's plugin files go in and out the same way, load in Node, and leave another
  program's plugin as it was; a real OpenCode reads its configuration where setup put the plugin;
- a hub Pi's extension starts keeps its state and log under Pi's own profile, whatever HOME
  says, and outlives the end of Pi's process tree.
Commands write to files, so a child that holds an output open cannot keep this script waiting.
Exit status 0 when every check holds.
"""
import ctypes
import json
import os
import queue
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
import urllib.request

from free_port import free_port

windows = os.name == "nt"
failures = []
# how long a check waits for what must happen: only a hang lasts this long, so the limit never
# measures the machine
STUCK = 120

# a failing detail names a path, and this run's path carries CJK: a runner whose stdout is
# cp1252 must lose neither the line nor the checks that follow it
for stream in (sys.stdout, sys.stderr):
    stream.reconfigure(encoding="utf-8", errors="backslashreplace")


def check(name, ok, detail=""):
    print(("ok   " if ok else "FAIL ") + name + (f": {detail}" if detail and not ok else ""))
    if not ok:
        failures.append(name)


root = tempfile.mkdtemp(prefix="amesh-setup-")
project = os.path.join(root, "项目 仓库")
work = os.path.join(project, "工作 目录")
os.makedirs(work)


def install(directory):
    """a copy of the binary in a directory of its own under the run's root"""
    path = os.path.join(root, directory, os.path.basename(sys.argv[1]))
    os.makedirs(os.path.dirname(path))
    shutil.copy2(sys.argv[1], path)
    return path


exe = install("amesh 安装")
copies = [exe]
home = os.path.join(root, "用户 目录")
os.makedirs(home)
bind = f"127.0.0.1:{free_port()}"
env = {k: v for k, v in os.environ.items() if not k.startswith(("AMESH_", "CLAUDE_", "CODEX_"))}
env.pop("HOME" if windows else "USERPROFILE", None)
env["USERPROFILE" if windows else "HOME"] = home
env["AMESH_BIND"] = bind
env["AMESH_HUB_START_SECS"] = "60"
env["AMESH_GIT_SECS"] = "60"
env["AMESH_REQUEST_SECS"] = "60"


def run(argv, stdin=b"", timeout=STUCK, environment=None):
    """exit code, stdout and stderr of a command: a list, or on Windows a string CreateProcess
    takes as the command line just as it is; in the run's environment unless given another"""
    out_path, err_path = os.path.join(root, "out.txt"), os.path.join(root, "err.txt")
    with open(out_path, "wb") as out, open(err_path, "wb") as err:
        try:
            process = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=out, stderr=err,
                                       env=environment or env, cwd=work)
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
        stdout = f.read().decode("utf-8")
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
                 "Notification": "notification", "PostToolUse": "tool", "StopFailure": "failure"}
CODEX_EVENTS = {"SessionStart": "session", "UserPromptSubmit": "prompt", "Stop": "stop"}


def shell_word(text):
    """a word as the platform's shell for hook lines reads it: cmd.exe's double quotes, or
    POSIX single quotes"""
    return f'"{text}"' if windows else "'" + text.replace("'", "'\"'\"'") + "'"


def claude_hook(program, subcommand, peer):
    if windows:
        hook = {"type": "command", "command": program,
                "args": ["hook", subcommand, "--backend=claude-code", f"--peer-id={peer}"], "timeout": 10}
    else:
        hook = {"type": "command",
                "command": f"{shell_word(program)} hook {subcommand} --backend=claude-code --peer-id={shell_word(peer)}",
                "timeout": 10}
    if subcommand == "tool":
        hook["async"] = True
    return hook


def codex_program(line):
    """read the program of a Codex hook (including legacy quoted cmd lines for ownership tests)"""
    if windows:
        quoted = re.match(r"^& '((?:[^'‘’‚‛]|''|‘‘|’’|‚‚|‛‛)*)'(?: |$)", line)
        if quoted:
            return quoted[1].replace("''", "'").replace("‘‘", "‘").replace("’’", "’").replace("‚‚", "‚").replace("‛‛", "‛")
        if line.startswith('"'):
            return line[1:].split('"', 1)[0] if '"' in line[1:] else None
        return line.split(" ", 1)[0] or None
    try:
        return next(iter(shlex.split(line)), None)
    except ValueError:
        return None


def codex_names(handler, program):
    named = codex_program(handler.get("command", ""))
    return bool(named) and same_file(named, program)


def codex_hook_shape(handler, program, subcommand, peer):
    if not windows:
        line = f"{shell_word(program)} hook {subcommand} --backend=codex --peer-id={shell_word(peer)}"
        return handler == {"type": "command", "command": line, "timeout": 10}
    line = handler.get("command", "")
    suffix = f" hook {subcommand} --backend=codex --peer-id={peer}"
    if not line.endswith(suffix) or not codex_names(handler, program):
        return False
    word = line[:-len(suffix)]
    bare = bool(word) and not word.startswith("~") and all(c.isalnum() or c in "\\/:._-~" for c in word)
    literal = bool(re.fullmatch(r"& '((?:[^'‘’‚‛]|''|‘‘|’’|‚‚|‛‛)*)'", word))
    return (bare or literal) and handler == {"type": "command", "command": line, "timeout": 10}


def run_codex_hook(line, payload):
    if windows:
        return run(["powershell.exe", "-NoProfile", "-Command", line], payload)
    return run([os.environ.get("SHELL", "/bin/sh"), "-lc", line], payload)


def run_claude_hook(handler, payload):
    if windows:
        return run([handler.get("command", ""), *handler.get("args", [])], payload)
    return run(["sh", "-c", handler.get("command", "")], payload)


def codex_hook_ran(code, out):
    try:
        return code == 0 and json.loads(out).get("hookSpecificOutput", {}).get("hookEventName") == "SessionStart"
    except (ValueError, AttributeError):
        return False


def handlers(settings, event):
    return [h for group in settings.get("hooks", {}).get(event, []) for h in group.get("hooks", [])]


def naming(program):
    """handlers and MCP entries per host and event whose command names this program, in any form"""
    claude, codex = read_json(files["claude"]), read_json(files["codex"])
    counts = {f"claude {e}": sum(program in h.get("command", "") for h in handlers(claude, e)) for e in CLAUDE_EVENTS}
    counts |= {f"codex {e}": sum(codex_names(h, program) for h in handlers(codex, e)) for e in CODEX_EVENTS}
    counts["claude mcp"] = int(read_json(files["claude mcp"]).get("mcpServers", {}).get("amesh", {}).get("command") == program)
    counts["codex mcp"] = int(read_toml(files["codex config"]).get("mcp_servers", {}).get("amesh", {}).get("command") == program)
    return counts


# the matcher on the group that holds a Codex SessionStart handler: amesh writes the compact
# source too, so a compaction makes the hook restore what the summary dropped
MATCHERS = {("claude", "Notification"): "permission_prompt|idle_prompt",
            ("claude", "PostToolUse"): "*",
            ("claude", "StopFailure"): "rate_limit|authentication_failed|oauth_org_not_allowed|account_on_hold|"
                                       "billing_error|model_not_found|cloud_credential_error",
            ("codex", "SessionStart"): "startup|resume|clear|compact"}


def matcher_mismatch(settings, event, handler, expected):
    """the matcher on the group that holds this handler, or why it is not the one expected"""
    for group in settings.get("hooks", {}).get(event, []):
        if handler in group.get("hooks", []):
            return None if group.get("matcher") == expected else group.get("matcher", "<absent>")
    return "<no group holds it>"


def shapes(program):
    """whether each host's amesh hook has exactly the form that host takes, matcher included"""
    claude, codex = read_json(files["claude"]), read_json(files["codex"])
    wrong = []
    # an event's hook only runs when the host's own condition holds, so the group's matcher is
    # part of its shape
    for host, settings, events, peer in (
        ("claude", claude, CLAUDE_EVENTS, "win-claude"),
        ("codex", codex, CODEX_EVENTS, "win-codex"),
    ):
        for event, sub in events.items():
            handler = next((h for h in handlers(settings, event)
                            if (claude_hook(program, sub, peer) == h if host == "claude"
                                else codex_hook_shape(h, program, sub, peer))), None)
            if handler is None:
                wrong.append(f"{host} {event}")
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
        with urllib.request.urlopen(f"http://{bind}/snapshot", timeout=STUCK) as answer:
            return {row.get("peer_id"): row.get("backend") for row in json.loads(answer.read()).get("roster", [])}
    except OSError:
        return {}


def peer_rows(address=None):
    try:
        with urllib.request.urlopen(f"http://{address or bind}/peers", timeout=STUCK) as answer:
            return json.loads(answer.read())
    except OSError:
        return []


def listening_pid(address=None):
    address = address or bind
    port = address.rsplit(":", 1)[1]
    if windows:
        out = subprocess.run(["netstat", "-ano", "-p", "TCP"], capture_output=True, text=True).stdout
        for line in out.splitlines():
            parts = line.split()
            if len(parts) >= 5 and parts[1] == address and parts[3] == "LISTENING":
                return parts[4]
        return None
    out = subprocess.run(["lsof", "-nP", f"-iTCP:{port}", "-sTCP:LISTEN", "-t"], capture_output=True, text=True).stdout
    return out.split()[0] if out.split() else None


def program_of(pid):
    """the program file a process runs"""
    if sys.platform.startswith("linux"):
        try:
            return os.readlink(f"/proc/{pid}/exe")
        except OSError:
            return None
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


if sys.platform.startswith("linux"):
    own_program = program_of(str(os.getpid()))
    check("the running process is identified by its executable path",
          same_file(own_program or "", sys.executable), f"got {own_program!r}, expected {sys.executable!r}")


def answers(address):
    try:
        with urllib.request.urlopen(f"http://{address}/health", timeout=STUCK) as answer:
            return json.loads(answer.read()).get("ok") is True
    except (OSError, ValueError):
        return False


def stop_hub(address=None):
    """stops the hub on a port of this run's when one of this run's copies of amesh runs it;
    true once nothing listens there"""
    pid = listening_pid(address)
    program = program_of(pid) if pid else None
    if pid and program and any(same_file(program, copy) for copy in copies):
        os.kill(int(pid), signal.SIGTERM)  # TerminateProcess on Windows
    elif pid:
        print(f"     left pid {pid} running {program}: it is not this run's")
    deadline = time.monotonic() + STUCK
    while time.monotonic() < deadline and listening_pid(address):
        time.sleep(0.2)
    return listening_pid(address) is None


# loads a generated plugin as Pi's and OpenCode's loaders get it, a module of plain JavaScript
LOAD = ("const { readFileSync } = await import('node:fs');"
        "const source = readFileSync(process.argv[1], 'utf8');"
        "const loaded = await import('data:text/javascript;base64,' + Buffer.from(source).toString('base64'));"
        "if (loaded.default == null) { console.error('no default export'); process.exit(2); }")


# A minimal host context, using the real OpenCode plugin's session-open RPC.
OPEN = (
    "const cp = (await import('node:child_process')).default;"
    "const { syncBuiltinESMExports } = await import('node:module');"
    "const programs = [], execFile = cp.execFile;"
    "cp.execFile = (program, ...args) => { programs.push(program); return execFile(program, ...args); };"
    "syncBuiltinESMExports();"
    + LOAD +
    "const location = { directory: process.argv[2] };"
    "const registration = { dispose() {} }; let join;"
    "const cleanup = await loaded.default.setup({ location,"
    "rpc: { async register(_, handlers) { join = handlers.join; return registration; } },"
    "tool: { async transform(callback) { callback({ add() {} }); return registration; } },"
    "session: { async get({ sessionID }) { return { id: sessionID, location }; },"
    "async hook() { return registration; } }, event: { async *subscribe() {} } });"
    "try { const result = await join({ sessionID: process.argv[3], state: 'idle' }, {});"
    "console.log(JSON.stringify({ ...result, programs })); } finally { await cleanup(); }"
)


def plugin_program(path):
    """the amesh program a generated Pi or OpenCode plugin starts, read from its executable line"""
    try:
        with open(path, encoding="utf-8") as f:
            for line in f:
                if line.startswith("const executable = "):
                    return json.loads(line[len("const executable = "):].strip().rstrip(";"))
    except (OSError, ValueError):
        pass
    return None


def amesh_plugin(path):
    """whether a plugin file is amesh's, by the mark setup and uninstall know it by"""
    try:
        with open(path, encoding="utf-8") as f:
            text = f.read()
    except OSError:
        return False
    return text.startswith("/* amesh-plugin:opencode:v1 */") or "export default function AmeshHooks" in text


def within(place, folder):
    """whether a path lies in a folder, compared a directory at a time, never by its spelling's
    prefix: opencode-paths-other is not inside opencode-paths"""
    place, folder = (os.path.normcase(os.path.realpath(path)) for path in (place, folder))
    try:
        return os.path.commonpath([place, folder]) == folder
    except ValueError:
        return False


def pi_sessions(address):
    """the peers the hub on a port holds for the stand-in Pi's session"""
    try:
        with urllib.request.urlopen(f"http://{address}/peers", timeout=STUCK) as answer:
            return sorted(row.get("peer_id") for row in json.loads(answer.read())
                          if row.get("session_id") == "native-pi-session")
    except (OSError, ValueError):
        return []


def end_tree(process):
    """ends a child of this run's and everything it started that is still in its tree"""
    if process.poll() is None:
        if windows:
            subprocess.run(["taskkill", "/PID", str(process.pid), "/T", "/F"], capture_output=True)
        else:
            os.killpg(process.pid, signal.SIGKILL)
    process.wait(timeout=STUCK)


def wait_line(lines, marker):
    """the lines a child printed until one holds the marker, and whether one did in time"""
    seen = []
    deadline = time.monotonic() + STUCK
    while time.monotonic() < deadline:
        try:
            line = lines.get(timeout=0.5)
        except queue.Empty:
            continue
        seen.append(line.decode(errors="replace").rstrip())
        if marker in line:
            return seen, True
    return seen, False


def codex_native(shim):
    """the vendor binary npm's codex shim runs on Windows, so the run stops the real server"""
    if not windows or not shim:
        return None, None
    bin_root = os.path.dirname(shim)
    for package, triple in (("@openai/codex-win32-x64", "x86_64-pc-windows-msvc"),
                            ("@openai/codex-win32-arm64", "aarch64-pc-windows-msvc")):
        program = os.path.join(bin_root, "node_modules", package, "vendor", triple, "bin", "codex.exe")
        if os.path.exists(program):
            managed_root = os.path.realpath(os.path.join(bin_root, "node_modules", "@openai", "codex"))
            return program, {"CODEX_MANAGED_PACKAGE_ROOT": managed_root, "CODEX_MANAGED_BY_NPM": "1"}
    return None, None


def codex_hooks(codex_home):
    """the hooks a real Codex lists with their trust, from one app-server run over stdio:
    initialize, initialized, then hooks/list; None when no answer comes"""
    shim = shutil.which("codex") or shutil.which("codex.cmd") or shutil.which("codex.exe")
    if not shim:
        return None
    program, extra = codex_native(shim)
    server = subprocess.Popen([program or shim, "--disable", "plugins", "app-server"],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                              env=dict(env, CODEX_HOME=codex_home, **(extra or {})), cwd=work)
    lines = queue.Queue()
    threading.Thread(target=lambda: [lines.put(line) for line in server.stdout], daemon=True).start()

    def send(message):
        server.stdin.write((json.dumps(message) + "\n").encode())
        server.stdin.flush()

    def answer(number):
        deadline = time.monotonic() + STUCK
        while time.monotonic() < deadline:
            try:
                message = json.loads(lines.get(timeout=1))
            except (queue.Empty, ValueError):
                continue
            if message.get("id") == number:
                return message
        return None

    try:
        send({"id": 1, "method": "initialize", "params": {"clientInfo": {"name": "amesh-test", "version": "1"}}})
        if not answer(1):
            return None
        send({"method": "initialized"})
        send({"id": 2, "method": "hooks/list", "params": {"cwds": [work]}})
        reply = answer(2) or {}
        data = reply.get("result", {}).get("data")
        return None if data is None else [hook for entry in data for hook in entry.get("hooks", [])]
    finally:
        server.stdin.close()
        try:
            server.wait(timeout=10)
        except subprocess.TimeoutExpired:
            if windows:
                subprocess.run(["taskkill", "/PID", str(server.pid), "/T", "/F"], capture_output=True)
            else:
                server.kill()
            server.wait(timeout=STUCK)


pi_binds = []
pi_starters = []
try:
    code, _, err = run(["git", "init", "-q", project])
    check("git initializes the project with a space and Chinese characters", code == 0, err[-400:])
    for round_ in ("once", "twice"):
        for host, peer in (("claude-code", "win-claude"), ("codex", "win-codex")):
            code, out, err = run([exe, "setup", host, "--home", home, "--peer-id", peer])
            check(f"setup {host} {round_} succeeds", code == 0, err[-400:])
            if windows and host == "codex":
                check(f"setup codex {round_} gives the Windows background hub hint",
                      "To keep the hub running after the host exits, run `amesh serve --background`" in out + err,
                      (out + err)[-400:])
        counted(f"setup {round_} leaves one entry per host and event", exe, 1)
    wrong = shapes(exe)
    check("each host's amesh hook has the form that host takes", not wrong,
          f"{wrong}: claude {handlers(read_json(files['claude']), 'SessionStart')} "
          f"codex {handlers(read_json(files['codex']), 'SessionStart')}")
    foreign_kept("through two setups")

    claude_session = next((h for h in handlers(read_json(files["claude"]), "SessionStart") if exe in h.get("command", "")), {})
    payload = lambda session: json.dumps({"session_id": session, "cwd": work, "hook_event_name": "SessionStart",
                                          "source": "startup"}).encode()
    code, out, err = run_claude_hook(claude_session, payload("win-claude-session"))
    check("Claude Code's session hook runs", codex_hook_ran(code, out),
          f"exit {code}, handler {claude_session}, {err[-300:]}")
    codex_session = next((h for h in handlers(read_json(files["codex"]), "SessionStart") if codex_names(h, exe)), {})
    line = codex_session.get("command", "")
    code, out, err = run_codex_hook(line, payload("win-codex-thread"))
    check("Codex's session hook line runs in its session shell", codex_hook_ran(code, out),
          f"exit {code}, line {line!r}, stdout {out[:200]!r}, {err[-300:]}")
    if windows and not line.startswith("& "):
        comspec = os.environ.get("COMSPEC", "cmd.exe")
        code, out, err = run(f'"{comspec}" /C "{line}"', payload("win-codex-thread"))
        check("a bare Windows Codex hook also runs in cmd.exe", codex_hook_ran(code, out), f"exit {code}, {err[-300:]}")
    if windows:
        comspec = os.environ.get("COMSPEC", "cmd.exe")
        command = f'"{comspec}" /D /S /C ""{exe}" hook session --backend=codex --peer-id=win-cmd-path"'
        code, out, err = run(command, payload("win-cmd-path"))
        check("cmd.exe runs a hook from the real executable path with a space and Chinese characters",
              codex_hook_ran(code, out), f"exit {code}, {err[-300:]}")
    deadline = time.monotonic() + STUCK
    while time.monotonic() < deadline and not {"win-claude", "win-codex"} <= snapshot_peers().keys():
        time.sleep(0.2)
    peers = snapshot_peers()
    check("the hub lists both sessions' peers",
          peers.get("win-claude") == "claude-code" and peers.get("win-codex") == "codex", json.dumps(peers))

    check("the hub state and Codex profile are under the home with a space and Chinese characters",
          os.path.isfile(os.path.join(home, ".amesh", "state.db"))
          and os.path.isfile(files["codex"]) and os.path.isfile(files["codex config"]), home)
    code, out, err = run([exe, "peer", "register", "--name", "path-probe", "--backend", "pi",
                          "--peer-id", "path-probe", "--path", project])
    rows = {row.get("peer_id"): row for row in peer_rows()}
    reference = rows.get("path-probe", {})
    hook_peers = [rows.get(name, {}) for name in ("win-claude", "win-codex")]
    check("hooks in the Chinese project subdirectory register its path and share the git root's circle",
          code == 0 and bool(reference.get("circle"))
          and bool(reference.get("path")) and same_file(reference["path"], project)
          and all(row.get("circle") == reference["circle"] and row.get("path")
                  and same_file(row["path"], work) for row in hook_peers),
          f"exit {code}, root {reference}, hooks {hook_peers}, {err[-200:]}")

    old_short = windows and not line.startswith("& ") and bool(codex_program(line)) and codex_program(line) != exe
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
    code, out, err = run_claude_hook(moved_claude, payload("win-claude-moved"))
    check("the moved Claude hook runs from a path with a space and Chinese characters", codex_hook_ran(code, out),
          f"exit {code}, handler {moved_claude}, {err[-300:]}")
    moved_codex = next((h for h in handlers(read_json(files["codex"]), "SessionStart") if codex_names(h, moved)), {})
    moved_line = moved_codex.get("command", "")
    code, out, err = run_codex_hook(moved_line, payload("win-codex-moved"))
    check("the moved Codex hook line runs from a path with a space and Chinese characters", codex_hook_ran(code, out),
          f"exit {code}, line {moved_line!r}, {err[-300:]}")
    if old_short:
        check("setup --from follows the old Codex short spelling while its executable exists",
              os.path.isfile(exe) and all(naming(exe)[f"codex {event}"] == 0 and naming(moved)[f"codex {event}"] == 1
                                           for event in CODEX_EVENTS), f"old {line!r}, new {moved_line!r}")
    elif windows:
        print("     this volume had no usable short spelling for the old executable")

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
        for index, directory in enumerate(("100%", "wow!", "it's & tools", "quotes ‚‛")):
            program = install(directory)
            copies.append(program)
            base = os.path.join(root, f"special-home-{index}")
            os.makedirs(base)
            peer = f"special-codex-{index}"
            code, _, err = run([program, "setup", "codex", "--home", base, "--peer-id", peer])
            hooks = handlers(read_json(paths(base)["codex"]), "SessionStart")
            handler = next((h for h in hooks if codex_names(h, program)), {})
            check(f"setup Codex takes a program under {directory}", code == 0 and
                  codex_hook_shape(handler, program, "session", peer), f"exit {code}, hook {handler}, {err[-300:]}")
            line = handler.get("command", "")
            if line.startswith("& "):
                check(f"setup warns that the hook under {directory} needs PowerShell",
                      "require PowerShell" in err, err[-300:])
            code, out, err = run_codex_hook(line, payload(f"special-session-{index}"))
            check(f"the Codex hook under {directory} runs in PowerShell", codex_hook_ran(code, out),
                  f"exit {code}, line {line!r}, {err[-300:]}")
            if not line.startswith("& "):
                # The volume may supply short names for every path used here. Exercise the
                # literal fallback in the actual shell as well, without changing its policy.
                quoted = "".join(c * 2 if c in "'‘’‚‛" else c for c in program)
                literal = "& '" + quoted + f"' hook session --backend=codex --peer-id={peer}"
                code, out, err = run_codex_hook(literal, payload(f"special-session-{index}"))
                check(f"the PowerShell literal under {directory} also runs", codex_hook_ran(code, out),
                      f"exit {code}, line {literal!r}, {err[-300:]}")
            code, _, err = run([program, "setup", "claude-code", "--home", base])
            claude = handlers(read_json(paths(base)["claude"]), "SessionStart")
            check(f"Claude Code takes a program under {directory}, no shell reading it",
                  code == 0 and any(h.get("command") == program for h in claude), f"exit {code}, {err[-300:]}")
    approved = {"type": "command", "command": "approved-and-turned-off", "timeout": 5}
    unapproved = {"type": "command", "command": "never-approved", "timeout": 5}
    for action in ("setup", "uninstall"):
        base = os.path.join(root, f"Codex 用户 {action}")
        os.makedirs(base)
        codex_home = os.path.join(base, ".codex")
        run([exe, "setup", "codex", "--home", base, "--peer-id", "win-codex"])
        hooks_file = os.path.join(codex_home, "hooks.json")
        hooks = read_json(hooks_file)
        hooks["hooks"]["UserPromptSubmit"] += [{"hooks": [approved]}, {"hooks": [unapproved]}]
        write(hooks_file, json.dumps(hooks))
        listed = codex_hooks(codex_home) or []
        user = next((h for h in listed if h.get("command") == approved["command"]), {})
        with open(os.path.join(codex_home, "config.toml"), "a", encoding="utf-8") as config:
            config.write(f"\n[hooks.state.{json.dumps(user.get('key', ''))}]\n"
                         f"trusted_hash = {json.dumps(user.get('currentHash', ''))}\nenabled = false\n")
        before = {h.get("command"): (h.get("trustStatus"), h.get("enabled")) for h in codex_hooks(codex_home) or []}
        argv = [exe, action, "codex", "--home", base] + (
            ["--peer-id", "win-codex"] if action == "setup" else ["--apply", "true"])
        code, _, err = run(argv)
        after = codex_hooks(codex_home)
        states = {h.get("command"): (h.get("trustStatus"), h.get("enabled")) for h in after or []}
        mine = [h for h in after or [] if codex_names(h, exe)]
        check(f"a real Codex lists the hooks around {action}", after is not None and code == 0
              and before.get(approved["command"]) == ("trusted", False), f"exit {code} {err[-200:]} before {before}")
        check(f"after {action} Codex keeps the user's approved hook approved and off",
              states.get(approved["command"]) == ("trusted", False), json.dumps(states, ensure_ascii=False))
        check(f"after {action} the hook never approved has no trust",
              (states.get(unapproved["command"]) or ("?",))[0] not in ("trusted", "?"), json.dumps(states, ensure_ascii=False))
        if action == "setup":
            check("a real Codex trusts amesh's three hooks after setup",
                  len(mine) == 3 and all(h.get("trustStatus") == "trusted" for h in mine),
                  json.dumps(mine, ensure_ascii=False)[:600])
        else:
            check("a real Codex lists no amesh hook after uninstall", not mine, json.dumps(mine, ensure_ascii=False)[:600])
    # Pi and OpenCode keep amesh in a plugin file of their own: two setups leave it naming this
    # copy, uninstall takes it out, and another program's plugin beside it stays as it was
    node = shutil.which("node")
    check("node is on PATH for the plugin checks", node is not None)
    plugin_hosts = {
        "pi": ([os.path.join(".pi", "agent", "extensions", "amesh.ts")],
               os.path.join(".pi", "agent", "extensions", "other.ts")),
        "opencode": ([os.path.join(".config", "opencode", "plugins", "amesh", name) for name in ("server.js", "tui.js")],
                     os.path.join(".config", "opencode", "plugins", "other.js")),
    }
    for host, (plugin_names, foreign_name) in plugin_hosts.items():
        base = os.path.join(root, f"{host} 用户 目录")
        foreign_file = os.path.join(base, foreign_name)
        write(foreign_file, "export default {}\n")
        plugins = [os.path.join(base, name) for name in plugin_names]
        for round_ in ("once", "twice"):
            code, _, err = run([exe, "setup", host, "--home", base])
            check(f"setup {host} {round_} leaves amesh's plugin naming this copy",
                  code == 0 and plugin_program(plugins[0]) == exe and all(amesh_plugin(path) for path in plugins),
                  f"exit {code} {err[-300:]} {plugin_program(plugins[0])} {[amesh_plugin(path) for path in plugins]}")
        if host == "pi":
            code, _, err = run([exe, "setup", "pi", "--home", base, "--peer-id", "native-pinned"])
            with open(plugins[0], encoding="utf-8") as f:
                original = f.read()
            def doctor_pi():
                result, out, error = run([exe, "doctor", "--home", base])
                try:
                    extension = json.loads(out).get("runtimes", {}).get("pi", {}).get("extension", {})
                except ValueError:
                    extension = {}
                return result, extension, error
            result, extension, error = doctor_pi()
            with open(plugins[0], encoding="utf-8") as f:
                unchanged = f.read() == original
            check("doctor recognises the current Pi extension without writing it",
                  code == 0 and result == 0 and extension.get("stale") is False and unchanged, error[-300:])
            stale = re.sub(r'^const build = .*;$', 'const build = "stale";', original, count=1, flags=re.M)
            write(plugins[0], stale)
            result, extension, error = doctor_pi()
            with open(plugins[0], encoding="utf-8") as f:
                unchanged = f.read() == stale
            refresh = extension.get("refresh") or []
            check("doctor gives a pinned, profile-aware Pi refresh without writing it",
                  result == 0 and extension.get("stale") is True and unchanged
                  and len(refresh) == 7 and same_file(refresh[0], exe) and refresh[1:4] == ["setup", "pi", "--home"]
                  and same_file(refresh[4], base) and refresh[5:] == ["--peer-id", "native-pinned"]
                  and extension.get("restart") == "start new Pi sessions after setup; running Pi sessions keep the old extension",
                  str(extension) + error[-300:])
            write(plugins[0], original)
        for program in (exe, moved):
            if program == moved:
                code, _, err = run([moved, "setup", host, "--home", base, "--from", exe])
                check(f"setup {host} --from moves its plugin to a path with a space and Chinese characters",
                      code == 0 and plugin_program(plugins[0]) == moved and all(amesh_plugin(path) for path in plugins),
                      f"exit {code}, {plugin_program(plugins[0])}, {err[-300:]}")
            for path in plugins:
                code, _, err = run([node, "--input-type=module", "-e", LOAD, path]) if node else (None, "", "")
                check(f"node loads the {os.path.basename(path)} setup {host} wrote ({'moved' if program == moved else 'fresh'})",
                      code == 0, err[-300:])
            if host == "opencode" and node:
                session = "native-path-moved" if program == moved else "native-path-fresh"
                code, out, err = run([node, "--input-type=module", "-e", OPEN, plugins[0], work, session])
                try:
                    reply = json.loads(out)
                except ValueError:
                    reply = {}
                calls = reply.get("programs") or []
                peer = next((row for row in peer_rows() if row.get("peer_id") == reply.get("peerID")), {})
                check(f"OpenCode's plugin registers through the {'moved' if program == moved else 'fresh'} Chinese executable",
                      code == 0 and bool(calls) and all(same_file(call, program) for call in calls)
                      and peer.get("backend") == "opencode" and peer.get("session_id") == f"opencode:{session}"
                      and bool(peer.get("path")) and same_file(peer["path"], work),
                      f"exit {code}, reply {reply}, peer {peer}, {err[-300:]}")
        code, _, err = run([moved, "uninstall", host, "--home", base, "--apply", "true"])
        check(f"uninstall {host} takes amesh's plugin out",
              code == 0 and not any(os.path.exists(path) for path in plugins), err[-300:])
        with open(foreign_file, encoding="utf-8") as f:
            check(f"another program's {host} plugin stays through setup and uninstall", f.read() == "export default {}\n")

    # where a real OpenCode reads its configuration, asked of OpenCode itself, is where setup
    # put the plugin when nothing points either elsewhere
    opencode = shutil.which("opencode")
    check("a real OpenCode is on PATH", opencode is not None)
    if opencode:
        base = os.path.join(root, "OpenCode 默认 目录")
        os.makedirs(base)
        moved_off = ("OPENCODE_CONFIG_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME",
                     "HOME" if windows else "USERPROFILE")
        opencode_env = {k: v for k, v in env.items() if k not in moved_off}
        opencode_env["USERPROFILE" if windows else "HOME"] = base
        code, _, err = run([exe, "setup", "opencode"], environment=opencode_env)
        check("setup opencode into the default profile succeeds", code == 0, err[-300:])
        code, out, err = run([opencode, "debug", "paths"], environment=opencode_env)
        paths = dict(line.split(None, 1) for line in out.splitlines() if len(line.split(None, 1)) == 2)
        paths = {name: place.strip() for name, place in paths.items()}
        config = paths.get("config")
        check("OpenCode's own config directory holds the plugin setup wrote",
              code == 0 and config is not None
              and plugin_program(os.path.join(config, "plugins", "amesh", "server.js")) == exe
              and amesh_plugin(os.path.join(config, "plugins", "amesh", "tui.js")),
              f"exit {code}, config {config!r}, {err[-200:]}")
        check("OpenCode keeps its data, state and cache under the run's profile",
              all(name in paths and within(paths[name], base) for name in ("data", "state", "cache")),
              str({name: paths.get(name) for name in ("data", "state", "cache")}))

    # Pi's extension starts a hub itself when none answers: that hub runs this copy of amesh,
    # registers the session, keeps its state and log under the profile Pi itself uses, whatever
    # HOME says, cuts a log over its cap, and outlives the end of Pi's process tree
    driver = os.path.join(os.path.dirname(os.path.abspath(__file__)), "native_pi.mjs")
    if node:
        # what Pi's extension once did with its log: open it to append, then shorten it there
        code, out, err = run([node, "-e", "const fs = require('node:fs'), path = require('node:path');"
                              "const file = path.join(require('node:os').tmpdir(), 'amesh-append-cut-' + process.pid);"
                              "fs.writeFileSync(file, 'xx'); const fd = fs.openSync(file, 'a');"
                              "try { fs.ftruncateSync(fd, 0); console.log('works'); }"
                              "catch (error) { console.log('fails with ' + error.code); }"
                              "finally { fs.closeSync(fd); fs.rmSync(file, { force: true }); }"])
        print(f"     node {subprocess.run([node, '--version'], capture_output=True, text=True).stdout.strip()} here: "
              f"shortening a file through a handle opened to append {(out or err).strip()[-120:]}")
    pi_cases = [("the default home", None, False), ("a log over its cap", None, True)]
    if windows:
        pi_cases.append(("HOME at another Windows path", os.path.join(root, "另一 用户目录"), False))
    for label, other_home, long_log in pi_cases if node else []:
        profile = os.path.join(root, f"Pi 用户 {len(pi_binds)}")
        os.makedirs(profile)
        run([exe, "setup", "pi", "--home", profile])
        program = exe
        extension = os.path.join(profile, ".pi", "agent", "extensions", "amesh.ts")
        if label == "the default home":
            code, _, err = run([moved, "setup", "pi", "--home", profile, "--from", exe])
            check("setup Pi --from moves the extension in the Chinese profile",
                  code == 0 and plugin_program(extension) == moved, f"exit {code}, {err[-300:]}")
            program = moved
        log = os.path.join(profile, ".amesh", "serve.log")
        if long_log:
            write(log, "x" * 1_000_001)
        address = f"127.0.0.1:{free_port()}"
        pi_binds.append(address)
        pi_env = {k: v for k, v in env.items() if k not in ("PI_CODING_AGENT_DIR", "AMESH_STATE", "HOME")}
        pi_env["USERPROFILE" if windows else "HOME"] = profile
        if other_home:
            os.makedirs(other_home)
            pi_env["HOME"] = other_home
        pi_env["AMESH_BIND"] = address
        starter = subprocess.Popen([node, driver, extension, work],
                                   stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                   env=pi_env, cwd=work, start_new_session=not windows)
        pi_starters.append(starter)
        lines = queue.Queue()
        threading.Thread(target=lambda: [lines.put(line) for line in starter.stdout], daemon=True).start()
        printed, returned = wait_line(lines, b"session start returned")
        hub = listening_pid(address)
        sessions = pi_sessions(address)
        check(f"Pi's extension starts a hub of this copy of amesh and registers the session ({label})",
              returned and hub is not None and same_file(program_of(hub) or root, program) and len(sessions) == 1,
              f"hub {hub} runs {program_of(hub) if hub else None}, sessions {sessions}; the extension printed {printed[-5:]}")
        check(f"Pi's extension keeps amesh's state and log under Pi's own profile ({label})",
              os.path.exists(os.path.join(profile, ".amesh", "state.db"))
              and os.path.isdir(os.path.join(profile, ".pi", "agent", "amesh-inbox"))
              and not (other_home and os.listdir(other_home)),
              str({place: os.listdir(place) for place in (profile, other_home) if place}))
        if long_log:
            check("Pi's extension cuts a hub log over its cap and starts the hub itself",
                  os.path.exists(log) and os.path.getsize(log) < 1_000_000
                  and "Pi directly spawned serve" in printed,
                  f"{os.path.getsize(log) if os.path.exists(log) else None} bytes; the extension printed {printed[-5:]}")
        if label == "the default home":
            running = starter.poll() is None
            end_tree(starter)
            time.sleep(2)
            check("a hub Pi's extension started outlives the end of Pi's process tree, the session still on it",
                  running and hub is not None and listening_pid(address) == hub and answers(address)
                  and sessions and pi_sessions(address) == sessions,
                  f"the stand-in {'ran' if running else 'had already exited'} when its tree was ended; "
                  f"the hub was {hub} with {sessions}, the port's owner now {listening_pid(address)}")
        end_tree(starter)
        check(f"the hub Pi's extension started stops ({label})", stop_hub(address))
finally:
    for starter in pi_starters:
        end_tree(starter)
    for address in pi_binds:
        if listening_pid(address):
            check(f"the hub left on {address} stops", stop_hub(address))
    check("the hub this run started is stopped", stop_hub())
    # a process Windows is still tearing down holds its files open for a moment
    deadline = time.monotonic() + STUCK
    while os.path.exists(root) and time.monotonic() < deadline:
        shutil.rmtree(root, ignore_errors=True)
        time.sleep(0.5 if os.path.exists(root) else 0)
    check("the run's files are removed", not os.path.exists(root),
          str([os.path.join(d, f) for d, _, fs in os.walk(root) for f in fs][:5]))

print(f"{len(failures)} failed" if failures else "all checks passed")
sys.exit(1 if failures else 0)
