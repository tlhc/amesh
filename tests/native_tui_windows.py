"""Check the TUI against a private hub in a Windows ConPTY."""
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

from winpty import Backend, PtyProcess


EXE = Path(sys.argv[1]).resolve()
os.environ["PYWINPTY_BACKEND"] = str(Backend.ConPTY)
# how long a check waits for what must happen: only a hang lasts this long, so the limit never
# measures the machine
STUCK = 120


def wait_for(predicate):
    deadline = time.monotonic() + STUCK
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.05)
    return None


class Terminal:
    def __init__(self, env, cwd):
        self.output = []
        self.process = PtyProcess.spawn([str(EXE), "tui", "--all", "--ascii", "--no-color", "--no-anim"],
                                        cwd=str(cwd), env=env, dimensions=(40, 120), backend=Backend.ConPTY)
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader.start()

    def read(self):
        try:
            while True:
                self.output.append(self.process.read(4096))
        except (EOFError, OSError):
            return

    def text(self):
        return "".join(self.output)

    def expect(self, predicate, name):
        if not wait_for(predicate):
            raise AssertionError(f"{name}; output tail: {self.text()[-6000:]!r}")
        print(f"ok   {name}", flush=True)

    def key(self, text):
        start = len(self.text())
        self.process.write(text)
        return start

    def exit(self, key):
        start = time.monotonic()
        before = self.key(key)
        self.expect(lambda: not self.process.isalive(), f"{key!r} exits")
        elapsed = time.monotonic() - start
        if self.process.exitstatus != 0:
            raise AssertionError(f"{key!r} exit status {self.process.exitstatus}")
        self.expect(lambda: "\x1b[?1049l" in self.text()[before:] and "\x1b[?25h" in self.text()[before:],
                    f"{key!r} leaves alternate screen and shows cursor")
        print(f"     exit elapsed {elapsed:.3f}s", flush=True)

    def close(self):
        if self.process.isalive():
            self.process.terminate(force=True)
        self.process.close(force=True)


with tempfile.TemporaryDirectory(prefix="amesh-tui-") as tmp:
    root = Path(tmp)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        bind = f"127.0.0.1:{sock.getsockname()[1]}"
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("AMESH_", "PI_", "CODEX_", "CLAUDE_", "OPENCODE_", "XDG_"))}
    env.update(USERPROFILE=str(root), HOME=str(root), AMESH_STATE=str(root / "state.db"), AMESH_BIND=bind,
               AMESH_TOKEN="tui-private-token", AMESH_PEER_ONLINE_SECS="3600", AMESH_GIT_SECS="60",
               AMESH_REQUEST_SECS="60")
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with (root / "hub.log").open("wb") as log:
        hub = subprocess.Popen([EXE, "serve"], cwd=root, env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        try:
            def health():
                try:
                    with opener.open(f"http://{bind}/health", timeout=1) as response:
                        return json.load(response).get("ok")
                except OSError:
                    return False

            if not wait_for(health):
                raise RuntimeError("private hub did not start")

            def cli(*args):
                result = subprocess.run([EXE, *args], cwd=root, env=env, capture_output=True, timeout=STUCK)
                if result.returncode:
                    raise RuntimeError(f"{args}: {result.stderr!r}")
                return json.loads(result.stdout)

            for peer in ("sender", "readerfixed"):
                cli("peer", "register", "--name", peer, "--backend", "pi", "--peer-id", peer, "--path", str(root))
            ask = cli("peer", "ask", "readerfixed", "tui private ask", "--from-peer", "sender", "--watch", "false")
            opened = cli("peer", "wait", ask["correlation_id"], "--timeout-seconds", "0")["opened_at"]
            clock = time.strftime("%H:%M", time.localtime(opened))
            for key in ("q", "\x03"):
                terminal = Terminal(env, root)
                try:
                    terminal.expect(lambda: "readerfixed" in terminal.text(), "private peer rendered")
                    terminal.expect(lambda: "\x1b[?1049h" in terminal.text() and "\x1b[?25l" in terminal.text(),
                                    "alternate screen entered and cursor hidden")
                    if key == "q":
                        start = terminal.key("a")
                        terminal.expect(lambda: all(word in terminal.text()[start:] for word in ("sender", "readerfixed")),
                                        "ask list opened")
                        start = terminal.key("\r")
                        terminal.expect(lambda: clock in terminal.text()[start:], "ask local time rendered")
                        start = terminal.key("\x1b")
                        terminal.expect(lambda: all(word in terminal.text()[start:] for word in ("events", "notes")),
                                        "Esc returns to the ask list")
                    terminal.exit(key)
                finally:
                    terminal.close()
        finally:
            if hub.poll() is None:
                hub.terminate()
                hub.wait(timeout=STUCK)
