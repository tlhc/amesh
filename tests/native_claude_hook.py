"""Exercise Claude's SessionStart hook with a real host and an isolated scripted model.

Usage: python3 tests/native_claude_hook.py <amesh> <claude> <expected-version>
"""
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest

from fake_model import FakeModel, Text, strings


AMESH, CLAUDE, EXPECTED_VERSION = map(str, sys.argv[1:4])
sys.argv = sys.argv[:1]
# how long a check waits for what must happen: only a hang lasts this long, so the limit never
# measures the machine
STUCK = 120


class ClaudeHookAcceptance(unittest.TestCase):
    def run_hook(self, upgrade):
        with tempfile.TemporaryDirectory(prefix="amesh-claude-hook-") as temporary:
            root = Path(temporary)
            home = root / "home"
            home.mkdir()
            exe = root / "amesh tools" / "amesh"
            exe.parent.mkdir()
            shutil.copy2(AMESH, exe)
            with socket.socket() as probe:
                probe.bind(("127.0.0.1", 0))
                port = probe.getsockname()[1]
            env = {key: value for key, value in os.environ.items()
                   if not key.startswith(("AMESH_", "CLAUDE_", "CODEX_", "ANTHROPIC_", "OPENAI_", "XDG_"))}
            env.update(HOME=str(home), CLAUDE_CONFIG_DIR=str(home / ".claude"),
                       AMESH_BIND=f"127.0.0.1:{port}", AMESH_STATE=str(home / "state.db"), AMESH_HUB_START_SECS="60",
                       AMESH_GIT_SECS="60", AMESH_REQUEST_SECS="60",
                       AMESH_UNREACHABLE_HUB_SECS="1", AMESH_UNANSWERED_INBOX_SECS="1",
                       DISABLE_AUTOUPDATER="1", CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1",
                       ANTHROPIC_API_KEY="sk-ant-test-not-a-real-key")
            model = FakeModel(lambda _path, _body: Text("probe done"), str(root / "model.jsonl")).start()
            env["ANTHROPIC_BASE_URL"] = f"http://127.0.0.1:{model.port}"
            try:
                version = subprocess.check_output([CLAUDE, "--version"], text=True).strip()
                self.assertTrue(version.startswith(EXPECTED_VERSION + " "), version)
                setup = subprocess.run([exe, "setup", "claude-code", "--peer-id", "hook-probe"],
                                       cwd=root, env=env, capture_output=True, text=True, timeout=STUCK)
                self.assertEqual(setup.returncode, 0, setup.stderr)
                settings_path = home / ".claude" / "settings.json"
                settings = json.loads(settings_path.read_text())
                if upgrade:
                    for groups in settings["hooks"].values():
                        for group in groups:
                            for handler in group["hooks"]:
                                if "args" not in handler:
                                    program, *words = shlex.split(handler["command"])
                                    handler["command"], handler["args"] = program, words
                    settings_path.write_text(json.dumps(settings))
                    setup = subprocess.run([exe, "setup", "claude-code", "--from", str(exe)],
                                           cwd=root, env=env, capture_output=True, text=True, timeout=STUCK)
                    self.assertEqual(setup.returncode, 0, setup.stderr)
                host = subprocess.run([CLAUDE, "-p", "reply briefly"], cwd=root, env=env,
                                      capture_output=True, text=True, timeout=STUCK)
                self.assertEqual(host.returncode, 0, host.stderr)
                requests = [entry for entry in model.requests() if entry["path"] == "/v1/messages"]
                self.assertTrue(requests, host.stderr)
                messages = requests[0]["body"].get("messages", [])
                expected = "SessionStart hook additional context: amesh: you are hook-probe in circle"
                context = "\n".join(strings(messages))
                if expected not in context:
                    hooks = []
                    for transcript in (home / ".claude/projects").glob("*/*.jsonl"):
                        for line in transcript.read_bytes().splitlines():
                            try:
                                entry = json.loads(line)
                            except (json.JSONDecodeError, UnicodeDecodeError):
                                continue
                            hook = entry.get("attachment") if isinstance(entry, dict) else None
                            if isinstance(hook, dict) and hook.get("hookEvent") == "SessionStart":
                                hooks.append({k: str(hook[k])[:300] for k in
                                              ("type", "hookName", "exitCode", "stderr", "stdout", "content") if k in hook})
                    self.fail(f"Missing {expected!r}. SessionStart hooks: {hooks[-10:]}")
            finally:
                model.stop()
                pids = subprocess.run(["lsof", "-nP", f"-iTCP:{port}", "-sTCP:LISTEN", "-t"],
                                      capture_output=True, text=True).stdout.split()
                for pid in pids:
                    command = subprocess.run(["ps", "-p", pid, "-o", "command="],
                                             capture_output=True, text=True).stdout.strip()
                    if command.startswith(str(exe)) and command.endswith("serve"):
                        os.kill(int(pid), signal.SIGTERM)
                deadline = time.monotonic() + STUCK
                while time.monotonic() < deadline:
                    if not subprocess.run(["lsof", "-nP", f"-iTCP:{port}", "-sTCP:LISTEN", "-t"],
                                          capture_output=True).stdout:
                        break
                    time.sleep(0.1)

    def test_fresh_install(self):
        self.run_hook(False)

    def test_upgrade_from_args_form(self):
        self.run_hook(True)


if __name__ == "__main__":
    unittest.main(verbosity=2)
