"""Real agent hosts in sessions against a scripted model, Windows above all.

usage: python tests/native_hosts.py <path to amesh or amesh.exe> [claude] [codex] [pi] [opencode]

Each host runs in a profile of its own (home, config, data and sessions under the run's root),
against tests/fake_model.py on a loopback port, with amesh set up for it the way a user sets it
up and a hub of the run's own. This first stage runs one turn per host and reports what the host
sent the model and what amesh registered, the shapes the scenarios after it are written against.
Exit status 0 when every check holds.
"""
import json
import os
import queue
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from fake_model import FakeModel, Text  # noqa: E402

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


root = tempfile.mkdtemp(prefix="amesh-hosts-")
work = os.path.join(root, "工作区")
os.makedirs(work)
exe = os.path.join(root, "amesh 安装", os.path.basename(sys.argv[1]))
os.makedirs(os.path.dirname(exe))
shutil.copy2(sys.argv[1], exe)
hosts = sys.argv[2:] or ["claude", "codex", "pi", "opencode"]
started = []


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


def events_until(lines, done, seconds):
    """the JSON lines a child printed until one satisfies done, and whether one did in time"""
    seen = []
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            line = lines.get(timeout=0.5)
        except queue.Empty:
            continue
        try:
            event = json.loads(line)
        except ValueError:
            event = {"raw": line.decode(errors="replace").rstrip()}
        seen.append(event)
        if done(event):
            return seen, True
    return seen, False


def end(process):
    if process.poll() is None:
        if windows:
            subprocess.run(["taskkill", "/PID", str(process.pid), "/T", "/F"], capture_output=True)
        else:
            os.killpg(process.pid, signal.SIGKILL)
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


def report(name, model):
    """what the host sent the model: per path, how many, streamed or not, and the tools it offered"""
    paths = {}
    for entry in model.requests():
        paths.setdefault(entry["path"], []).append(entry)
    print(f"     {name} sent: " + ", ".join(f"{path} x{len(entries)}" for path, entries in paths.items()))
    for path, entries in paths.items():
        for entry in entries:
            body = entry["body"] or {}
            if not isinstance(body, dict):
                continue
            tools = body.get("tools") or []
            names = [tool.get("name") or (tool.get("function") or {}).get("name") for tool in tools]
            print(f"       {path} #{entry['seq']}: keys {sorted(body.keys())[:14]}, stream {body.get('stream')}, "
                  f"model {body.get('model')}, {len(names)} tools, amesh tools {[n for n in names if n and 'amesh' in n][:6]}")


def stop_hub(env):
    address = env["AMESH_BIND"]
    port = address.rsplit(":", 1)[1]
    if windows:
        out = subprocess.run(["netstat", "-ano", "-p", "TCP"], capture_output=True, text=True).stdout
        pids = [p[4] for p in (line.split() for line in out.splitlines())
                if len(p) >= 5 and p[1] == address and p[3] == "LISTENING"]
    else:
        pids = subprocess.run(["lsof", "-nP", f"-iTCP:{port}", "-sTCP:LISTEN", "-t"],
                              capture_output=True, text=True).stdout.split()
    for pid in pids:
        try:
            os.kill(int(pid), signal.SIGTERM)
        except OSError:
            pass


def spike_claude():
    claude = program("claude")
    if not claude:
        return
    home, env = profile_env("claude")
    model = FakeModel(lambda path, request: Text("stub reply from the model"), os.path.join(root, "claude-model.jsonl")).start()
    env["CLAUDE_CONFIG_DIR"] = os.path.join(home, ".claude")
    code, _, err = run([exe, "setup", "claude-code"], env)
    check("amesh setup claude-code succeeds", code == 0, err[-300:])
    env.update({"ANTHROPIC_BASE_URL": f"http://127.0.0.1:{model.port}", "ANTHROPIC_API_KEY": "sk-ant-test-not-a-real-key",
                "DISABLE_AUTOUPDATER": "1", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1"})
    process, lines, errors = start([claude, "-p", "--input-format", "stream-json", "--output-format", "stream-json",
                                    "--verbose", "--settings", json.dumps({"crossSessionInbound": "accept"})], env)
    process.stdin.write((json.dumps({"type": "user", "message": {"role": "user", "content": "round 1"},
                                     "parent_tool_use_id": None}) + "\n").encode())
    process.stdin.flush()
    seen, done = events_until(lines, lambda event: event.get("type") == "result", 120)
    result = seen[-1] if done else {}
    check("Claude Code finishes a turn against the scripted model",
          done and result.get("subtype") == "success" and "stub reply" in str(result.get("result")),
          f"result {result}; events {[event.get('type') for event in seen][-8:]}; stderr {b''.join(errors)[-300:]}")
    print(f"     claude events: {[event.get('type') + ('/' + event.get('subtype') if event.get('subtype') else '') for event in seen][:12]}")
    init = next((event for event in seen if event.get("type") == "system" and event.get("subtype") == "init"), {})
    print(f"     claude init: mcp_servers {init.get('mcp_servers')}, tools {init.get('tools')}")
    report("claude", model)
    first = (model.requests("/v1/messages") or [{}])[0].get("body") or {}
    print(f"     claude request tools: {[tool.get('name') for tool in first.get('tools') or []]}")
    print(f"     claude request deferred hints: {[k for k in first if 'defer' in k or 'tool' in k]}")
    registered = [(peer.get("backend"), peer.get("peer_id")) for peer in peers(env)]
    check("amesh registers the Claude Code session", any(backend == "claude-code" for backend, _ in registered), str(registered))
    process.stdin.close()
    end(process)
    model.stop()
    stop_hub(env)


def spike_codex():
    codex = program("codex")
    if not codex:
        return
    home, env = profile_env("codex")
    model = FakeModel(lambda path, request: Text("stub reply from the model"), os.path.join(root, "codex-model.jsonl")).start()
    codex_home = os.path.join(home, ".codex")
    os.makedirs(codex_home)
    env["CODEX_HOME"] = codex_home
    env["STUB_API_KEY"] = "not-a-real-key"
    with open(os.path.join(codex_home, "config.toml"), "w", encoding="utf-8") as f:
        f.write('model = "stub-model"\nmodel_provider = "stub"\n\n[model_providers.stub]\nname = "stub"\n'
                f'base_url = "http://127.0.0.1:{model.port}/v1"\nenv_key = "STUB_API_KEY"\nwire_api = "responses"\n'
                'requires_openai_auth = false\nsupports_websockets = false\n')
    code, _, err = run([exe, "setup", "codex"], env)
    check("amesh setup codex succeeds", code == 0, err[-300:])
    server, _, server_errors = start([codex, "--disable", "plugins", "app-server", "--listen", "unix://"], env)
    socket_path = os.path.join(codex_home, "app-server-control", "app-server-control.sock")
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline and not os.path.exists(socket_path) and server.poll() is None:
        time.sleep(0.2)
    check("Codex's App Server listens on its control socket", os.path.exists(socket_path),
          f"exit {server.poll()}, stderr {b''.join(server_errors)[-300:]}")
    code, out, err = run([codex, "exec", "--remote", "unix://", "--json", "round 1"], env, timeout=120)
    events = []
    for line in out.splitlines():
        try:
            events.append(json.loads(line))
        except ValueError:
            pass
    check("codex exec --remote finishes a turn against the scripted model",
          code == 0 and "stub reply" in out, f"exit {code}; events {[e.get('type') for e in events][-8:]}; stderr {err[-400:]}")
    print(f"     codex events: {[e.get('type') for e in events][:12]}")
    print(f"     codex thread: {next((e.get('thread_id') for e in events if e.get('thread_id')), None)}")
    report("codex", model)
    first = (model.requests("/v1/responses") or [{}])[0].get("body") or {}
    amesh_tool = next((tool for tool in first.get("tools") or [] if "amesh" in str(tool.get("name"))), {})
    print(f"     codex amesh tool: keys {sorted(amesh_tool.keys())}, type {amesh_tool.get('type')}, "
          f"inner {[t.get('name') for t in amesh_tool.get('tools') or []][:8]}")
    print(f"     codex input roles: {[item.get('role') or item.get('type') for item in first.get('input') or []]}")
    registered = [(peer.get("backend"), peer.get("peer_id")) for peer in peers(env)]
    check("amesh registers the Codex session", any(backend == "codex" for backend, _ in registered), str(registered))
    end(server)
    model.stop()
    stop_hub(env)


def spike_pi():
    pi = program("pi")
    if not pi:
        return
    home, env = profile_env("pi")
    model = FakeModel(lambda path, request: Text("stub reply from the model"), os.path.join(root, "pi-model.jsonl")).start()
    agent = os.path.join(home, ".pi", "agent")
    os.makedirs(agent)
    env["PI_CODING_AGENT_DIR"] = agent
    with open(os.path.join(agent, "models.json"), "w", encoding="utf-8") as f:
        json.dump({"providers": {"stub": {"baseUrl": f"http://127.0.0.1:{model.port}/v1", "api": "openai-completions",
                                          "apiKey": "not-a-real-key", "models": [{"id": "stub-model"}]}}}, f)
    code, _, err = run([exe, "setup", "pi"], env)
    check("amesh setup pi succeeds", code == 0, err[-300:])
    process, lines, errors = start([pi, "--mode", "rpc", "--provider", "stub", "--model", "stub-model",
                                    "--session-dir", os.path.join(home, "pi-sessions")], env)
    process.stdin.write((json.dumps({"id": "req-1", "type": "prompt", "message": "round 1"}) + "\n").encode())
    process.stdin.flush()
    seen, settled = events_until(lines, lambda event: event.get("type") == "agent_settled", 120)
    check("Pi settles a turn against the scripted model", settled and "stub reply" in json.dumps(seen),
          f"events {[event.get('type') for event in seen][-10:]}; stderr {b''.join(errors)[-300:]}")
    print(f"     pi events: {[event.get('type') for event in seen][:16]}")
    report("pi", model)
    registered = [(peer.get("backend"), peer.get("peer_id")) for peer in peers(env)]
    check("amesh registers the Pi session", any(backend == "pi" for backend, _ in registered), str(registered))
    process.stdin.close()
    end(process)
    model.stop()
    stop_hub(env)


def spike_opencode():
    opencode = program("opencode")
    if not opencode:
        return
    home, env = profile_env("opencode")
    model = FakeModel(lambda path, request: Text("stub reply from the model"), os.path.join(root, "opencode-model.jsonl")).start()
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
    check("amesh setup opencode succeeds", code == 0, err[-300:])
    code, out, err = run([opencode, "run", "--model", "stub/stub-model", "--format", "json", "round 1"], env, timeout=180)
    check("opencode run finishes a turn against the scripted model", code == 0 and "stub reply" in out,
          f"exit {code}; stdout {out[-300:]}; stderr {err[-400:]}")
    report("opencode", model)
    registered = [(peer.get("backend"), peer.get("peer_id")) for peer in peers(env)]
    check("amesh registers the OpenCode session", any(backend == "opencode" for backend, _ in registered), str(registered))
    model.stop()
    stop_hub(env)


try:
    for host in hosts:
        print(f"---- {host}", flush=True)
        try:
            {"claude": spike_claude, "codex": spike_codex, "pi": spike_pi, "opencode": spike_opencode}[host]()
        except Exception as error:  # a spike that breaks reports, and the next host still runs
            check(f"the {host} spike runs to its end", False, repr(error))
finally:
    for process in started:
        end(process)
    shutil.rmtree(root, ignore_errors=True)

print(f"{len(failures)} failed" if failures else "all checks passed")
sys.exit(1 if failures else 0)
