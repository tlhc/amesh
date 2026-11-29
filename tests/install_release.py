"""Exercise the installer with actual release assets over an isolated HTTP server."""
import functools
import hashlib
import http.server
import os
from pathlib import Path
import platform
import shutil
import socket
import subprocess
import tempfile
import threading
import unittest

PROJECT = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ["AMESH_TEST_RELEASE_BIN"]).resolve()
VERSION = subprocess.check_output([BINARY, "--version"], text=True).strip().split()[-1]


class QuietServer(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *_args):
        pass


class InstallReleaseTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory(prefix="amesh-install-test-")
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.home = self.root / "user ' space"
        self.home.mkdir()
        self.cargo = self.root / "cargo custom"
        self.scratch = self.root / "tmp"
        self.scratch.mkdir()
        self.target = self.home / ".local/bin/amesh"
        self.assets = self.root / "assets"
        self.version = VERSION
        self.tag = f"v{VERSION}"
        self.env = {key: val for key, val in os.environ.items()
                    if not key.startswith(("AMESH_", "OPENCODE_", "XDG_", "PI_", "CODEX_", "CLAUDE_"))}
        self.env.update(HOME=str(self.home), CARGO_HOME=str(self.home / ".cargo"),
                        TMPDIR=str(self.scratch), AMESH_STATE=str(self.home / "custom.db"))
        self.env["PATH"] = os.pathsep.join(item for item in os.environ["PATH"].split(os.pathsep)
                                           if not (Path(item) / "amesh").exists())
        tools = self.root / "tools"
        tools.mkdir()
        cargo = shutil.which("cargo")
        rustc = shutil.which("rustc")
        if shutil.which("rustup"):
            cargo = subprocess.check_output(["rustup", "which", "cargo"], text=True).strip()
            rustc = subprocess.check_output(["rustup", "which", "rustc"], text=True).strip()
        (tools / "cargo").symlink_to(cargo)
        (tools / "rustc").symlink_to(rustc)
        self.env["PATH"] = str(tools) + os.pathsep + self.env["PATH"]
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.env["AMESH_BIND"] = f"127.0.0.1:{sock.getsockname()[1]}"
        self.env.pop("CARGO_INSTALL_ROOT", None)

        target_os = {"Darwin": "macos", "Linux": "linux"}[platform.system()]
        arch = {"arm64": "arm64", "aarch64": "arm64", "x86_64": "x86_64"}[platform.machine()]
        self.bundle = f"amesh-{self.tag}-{target_os}-{arch}"
        subprocess.run(["sh", PROJECT / "scripts/release/package.sh", self.tag, target_os, arch,
                        BINARY, PROJECT / "LICENSE", self.assets], cwd=PROJECT, check=True)
        self.archive = self.assets / f"{self.bundle}.tar.gz"
        self.checksums = self.assets / "SHA256SUMS"
        self.checksums.write_text(f"{hashlib.sha256(self.archive.read_bytes()).hexdigest()}  {self.archive.name}\n")
        server = http.server.ThreadingHTTPServer(
            ("127.0.0.1", 0), functools.partial(QuietServer, directory=self.assets))
        self.addCleanup(server.server_close)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        installer = (PROJECT / "scripts/release/install.sh").read_text()
        self.install = self.root / "install.sh"
        self.install.write_text(installer.replace("@AMESH_RELEASE_TAG@", self.tag).replace(
            "release=$repo/releases/download/$tag", f"release=http://127.0.0.1:{server.server_port}"))

    def run_installer(self, *args):
        return subprocess.run(["sh", self.install, *args], env=self.env, text=True,
                              capture_output=True, stdin=subprocess.DEVNULL, start_new_session=True,
                              timeout=65)

    def register_cargo(self, root=None):
        root = root or self.cargo
        old = root / "bin/amesh"
        crate = self.root / "cargo-src"
        (crate / "src").mkdir(parents=True)
        (crate / "Cargo.toml").write_text('[package]\nname = "amesh"\nversion = "0.1.0"\nedition = "2021"\n')
        (crate / "src/main.rs").write_text("fn main() {}\n")
        subprocess.run(["git", "init", "-q", crate], check=True)
        subprocess.run(["git", "-C", crate, "remote", "add", "origin",
                        "https://github.com/tlhc/amesh"], check=True)
        subprocess.run(["cargo", "install", "--offline", "--path", crate, "--root", root],
                       env=self.env, check=True, capture_output=True)
        shutil.copy2(BINARY, old)
        self.env["CARGO_INSTALL_ROOT"] = str(root)
        return old

    def test_verified_install_and_corrupt_download(self):
        self.checksums.write_text(f"{'0' * 64}  {self.archive.name}\n")
        rejected = self.run_installer()
        self.assertNotEqual(rejected.returncode, 0)
        self.assertFalse(self.target.exists())
        self.assertEqual(list(self.scratch.iterdir()), [])
        self.checksums.write_text(f"{hashlib.sha256(self.archive.read_bytes()).hexdigest()}  {self.archive.name}\n")
        installed = self.run_installer()
        self.assertEqual(installed.returncode, 0, installed.stderr)
        self.assertEqual(subprocess.check_output([self.target, "--version"], text=True).strip(),
                         f"amesh {self.version}")
        docs = self.home / ".local/share/doc/amesh"
        self.assertEqual({p.name for p in (docs / "docs").iterdir()},
                         {"protocol-design.md", "demo.svg", "mesh.svg", "collab.svg", "amesh-mark.png"})
        readme = (docs / "README.md").read_text()
        self.assertIn('src="docs/amesh-mark.png"', readme)
        self.assertIn("(docs/collab.svg)", readme)
        self.assertEqual(list(self.scratch.iterdir()), [])

    def test_unattended_cargo_install_requires_an_action(self):
        old = self.register_cargo()
        old_inode = old.stat().st_ino
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(old.stat().st_ino, old_inode)
        self.assertFalse(self.target.exists())
        self.assertEqual(self.run_installer("--keep").returncode, 0)

    def test_cargo_already_at_target_keeps_its_registration(self):
        old = self.register_cargo(self.home / ".local")
        self.assertEqual(old, self.target)
        inode = old.stat().st_ino
        result = self.run_installer("--migrate")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Cargo already manages the target path", result.stderr)
        self.assertEqual(old.stat().st_ino, inode)
        self.assertIn("amesh v", subprocess.check_output(
            ["cargo", "install", "--list", "--root", old.parent.parent], env=self.env, text=True))

    def test_migration_preserves_a_newer_local_install_without_confirmation(self):
        self.register_cargo()
        self.target.parent.mkdir(parents=True)
        (self.target.parent / ".amesh-release-install").write_text("amesh release installer v1\n")
        newer = "amesh " + self.version + "0"
        self.target.write_text(f"#!/bin/sh\nprintf '%s\\n' '{newer}'\n")
        self.target.chmod(0o755)
        result = self.run_installer("--migrate")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(subprocess.check_output([self.target, "--version"], text=True).strip(),
                         newer)

    def test_cleanup_ignores_unrelated_service_files(self):
        old = self.register_cargo()
        for name in ("pgrep", "lsof"):
            # The test shares a user ID with other agents. Simulate the idle check only.
            probe = self.root / "tools" / name
            probe.write_text("#!/bin/sh\nexit 1\n")
            probe.chmod(0o755)
        services = self.home / "Library/LaunchAgents"
        services.mkdir(parents=True)
        service = services / "other.plist"
        service.write_text(f"Program: {old}\n")
        result = self.run_installer("--migrate")
        self.assertEqual(result.returncode, 0, result.stderr)
        blocked = self.run_installer("--cleanup")
        self.assertIn(str(service), blocked.stderr)
        self.assertTrue(old.is_file())
        service.write_text("Program: /usr/bin/true\n")
        cleaned = self.run_installer("--cleanup")
        self.assertEqual(cleaned.returncode, 0, cleaned.stderr)
        self.assertFalse(old.exists())
        self.assertTrue(self.target.is_file())

    def test_live_hub_moves_to_local_without_losing_its_database(self):
        old = self.register_cargo()
        subprocess.run([old, "setup", "pi", "--peer-id", "migration-test"], env=self.env, check=True,
                       stdout=subprocess.DEVNULL)
        daemon = subprocess.Popen([old, "serve"], env=self.env, stderr=subprocess.PIPE, text=True)
        def stop():
            if daemon.poll() is None:
                daemon.terminate()
                daemon.wait(timeout=10)
            daemon.stderr.close()
        self.addCleanup(stop)
        for _ in range(80):
            line = daemon.stderr.readline()
            if line.startswith("amesh http"):
                break
            self.assertIsNone(daemon.poll(), line)
        state = Path(self.env["AMESH_STATE"])
        state_inode = state.stat().st_ino
        before = old.stat().st_ino
        result = self.run_installer("--migrate")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIsNone(daemon.poll())
        self.assertEqual(state.stat().st_ino, state_inode)
        self.assertNotEqual(old.stat().st_ino, before)
        self.assertTrue(old.read_text().startswith("#!/bin/sh"))
        self.assertEqual(subprocess.check_output([old, "--version"], text=True).strip(), f"amesh {self.version}")
        extension = (self.home / ".pi/agent/extensions/amesh.ts").read_text()
        self.assertIn(str(self.target), extension)
        self.assertIn('const peerId = "migration-test"', extension)
        self.assertNotEqual(self.run_installer("--cleanup").returncode, 0)
        self.assertTrue(old.exists())


if __name__ == "__main__":
    unittest.main()
