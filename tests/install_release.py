"""Exercise the installer with actual release assets over an isolated HTTP server."""
import functools
import hashlib
import http.server
import json
import os
from pathlib import Path
import platform
import shlex
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import unittest

PROJECT = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ["AMESH_TEST_RELEASE_BIN"]).resolve()
VERSION = subprocess.check_output([BINARY, "--version"], text=True).strip().split()[-1]
VERSION_CASES = json.loads((PROJECT / "tests/fixtures/release_versions.json").read_text())
INSTALLER = PROJECT / "scripts/release/install.sh"


def installer_function(name):
    lines = INSTALLER.read_text().splitlines()
    try:
        start = lines.index(f"{name}() {{")
    except ValueError:
        return ""
    return "\n".join(lines[start:lines.index("}", start) + 1])


class ReleaseVersionTests(unittest.TestCase):
    def call(self, command, *args):
        functions = "\n".join(map(installer_function, ("release_version", "no_newer")))
        return subprocess.run(["sh", "-c", functions + "\n" + command, "versions", *args],
                              capture_output=True, text=True).returncode == 0

    def test_release_version_grammar(self):
        for version in VERSION_CASES["ascending"] + VERSION_CASES["invalid"]:
            with self.subTest(version=version):
                self.assertEqual(self.call('release_version "$1"', version),
                                 version in VERSION_CASES["ascending"])

    def test_large_prerelease_ordinals_are_compared_exactly(self):
        smaller = "0.1.12-rc.9007199254740992"
        larger = "0.1.12-rc.9007199254740993"
        self.assertTrue(self.call('no_newer "$1" "$2"', smaller, larger))
        self.assertFalse(self.call('no_newer "$1" "$2"', larger, smaller))

    def test_release_version_order(self):
        for i, installed in enumerate(VERSION_CASES["ascending"]):
            for j, target in enumerate(VERSION_CASES["ascending"]):
                with self.subTest(installed=installed, target=target):
                    self.assertEqual(self.call('no_newer "$1" "$2"', installed, target), i <= j)
        for invalid in VERSION_CASES["invalid"]:
            for installed, target in ((invalid, "1.0.0"), ("0.1.11", invalid)):
                with self.subTest(installed=installed, target=target):
                    self.assertFalse(self.call('no_newer "$1" "$2"', installed, target))


class QuietServer(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_GET(self):
        self.server.requests.append(self.path)
        super().do_GET()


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
        self.env.pop("CARGO_TARGET_DIR", None)

        self.target_os = {"Darwin": "macos", "Linux": "linux"}[platform.system()]
        self.arch = {"arm64": "arm64", "aarch64": "arm64", "x86_64": "x86_64"}[platform.machine()]
        self.package(BINARY, self.tag)
        server = http.server.ThreadingHTTPServer(
            ("127.0.0.1", 0), functools.partial(QuietServer, directory=self.assets))
        self.server = server
        server.requests = []
        self.addCleanup(server.server_close)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        self.install = self.root / "install.sh"
        self.install_tag(self.tag)
        self.setup_log = self.root / "setup.log"
        self.env["AMESH_TEST_SETUP_LOG"] = str(self.setup_log)
        self.receipt = self.target.parent / ".amesh-release-install"

    def package(self, binary, tag):
        self.bundle = f"amesh-{tag}-{self.target_os}-{self.arch}"
        subprocess.run(["sh", PROJECT / "scripts/release/package.sh", tag, self.target_os, self.arch,
                        binary, PROJECT / "LICENSE", self.assets], cwd=PROJECT, check=True)
        self.archive = self.assets / f"{self.bundle}.tar.gz"
        self.checksums = self.assets / "SHA256SUMS"
        self.checksums.write_text(f"{hashlib.sha256(self.archive.read_bytes()).hexdigest()}  {self.archive.name}\n")

    def install_tag(self, tag):
        self.install.write_text(INSTALLER.read_text().replace("@AMESH_RELEASE_TAG@", tag).replace(
            "release=$repo/releases/download/$tag", f"release=http://127.0.0.1:{self.server.server_port}"))

    def version_fixture(self, path, version):
        # Only the version and setup contract are simulated; the installer and downloads are real.
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("#!/bin/sh\ncase $1 in\n"
                        f"--version) printf '%s\\n' {shlex.quote('amesh ' + version)} ;;\n"
                        'setup) printf "%s\\n" "$@" >> "$AMESH_TEST_SETUP_LOG" ;;\n'
                        "*) exit 1 ;;\nesac\n")
        path.chmod(0o755)

    def fixture_release(self, version):
        binary = self.root / "fixture"
        self.version_fixture(binary, version)
        self.package(binary, "v" + version)
        self.install_tag("v" + version)

    def local_fixture(self, version):
        self.version_fixture(self.target, version)
        self.receipt.write_text("amesh release installer v1\n")

    def contents(self, path):
        return (path.read_bytes(), path.stat().st_ino) if path.exists() else None

    def protected(self, *args, paths=(), message="preserved"):
        paths = (*paths, self.target, self.receipt, self.setup_log)
        before = [self.contents(path) for path in paths]
        self.server.requests.clear()
        result = self.run_installer(*args)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn(message, result.stderr)
        self.assertEqual(self.server.requests, [])
        self.assertEqual([self.contents(path) for path in paths], before)

    def upgraded(self, version, *args, setup_from=None):
        self.server.requests.clear()
        self.setup_log.unlink(missing_ok=True)
        result = self.run_installer(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.server.requests, ["/SHA256SUMS", "/" + self.archive.name])
        self.assertEqual(subprocess.check_output([self.target, "--version"], text=True),
                         f"amesh {version}\n")
        self.assertEqual(self.receipt.read_text(), "amesh release installer v1\n")
        self.assertEqual(self.setup_log.read_text().splitlines(),
                         ["setup", "--from", str(setup_from.resolve() if setup_from else self.target)])

    def run_installer(self, *args):
        return subprocess.run(["sh", self.install, *args], env=self.env, text=True,
                              capture_output=True, stdin=subprocess.DEVNULL, start_new_session=True,
                              timeout=65)

    def register_cargo(self, root=None, version=None):
        root = root or self.cargo
        old = root / "bin/amesh"
        crate = self.root / "cargo-src"
        (crate / "src").mkdir(parents=True)
        (crate / "Cargo.toml").write_text(f'[package]\nname = "amesh"\nversion = "{version or "0.1.0"}"\nedition = "2021"\n')
        (crate / "src/main.rs").write_text(
            'fn main() { println!("amesh {}", env!("CARGO_PKG_VERSION")); }\n')
        subprocess.run(["git", "init", "-q", crate], check=True)
        subprocess.run(["git", "-C", crate, "remote", "add", "origin",
                        "https://github.com/tlhc/amesh"], check=True)
        subprocess.run(["cargo", "install", "--offline", "--path", crate, "--root", root],
                       env=self.env, check=True, capture_output=True)
        if version is None:
            shutil.copy2(BINARY, old)
        self.env["CARGO_INSTALL_ROOT"] = str(root)
        return old

    def test_fresh_prerelease_install(self):
        self.fixture_release("0.1.12-rc.1")
        self.upgraded("0.1.12-rc.1")

    def test_release_upgrade_and_reinstall(self):
        for installed, target in (
            ("0.1.11", "0.1.12-rc.1"),
            ("0.1.12-rc.2", "0.1.12"),
            ("0.1.12-rc.1", "0.1.12-rc.2"),
            ("0.1.12-rc.2", "0.1.12-rc.10"),
            ("0.1.12-alpha.3", "0.1.12-beta.1"),
            ("0.1.12-beta.1", "0.1.12-rc.1"),
            ("0.1.11", "0.1.12"),
            ("0.1.12-rc.1", "0.1.12-rc.1"),
            ("0.1.12", "0.1.12"),
            ("0.1.12", "0.1.13-rc.1"),
        ):
            with self.subTest(installed=installed, target=target):
                self.local_fixture(installed)
                self.fixture_release(target)
                self.upgraded(target)

    def test_release_downgrades_preserve_the_installation(self):
        for installed, target in (
            ("0.1.12-rc.1", "0.1.11"),
            ("0.1.12", "0.1.12-rc.3"),
            ("0.1.12-rc.10", "0.1.12-rc.2"),
            ("0.1.12-beta.1", "0.1.12-alpha.9"),
            ("0.1.12-rc.1", "0.1.12-beta.9"),
            ("0.1.12", "0.1.11"),
        ):
            with self.subTest(installed=installed, target=target):
                self.local_fixture(installed)
                self.fixture_release(target)
                self.protected()
                self.protected("--migrate")

    def test_keep_preserves_rc_without_downloading(self):
        self.local_fixture("0.1.12-rc.1")
        self.install_tag("v0.1.11")
        before = [self.contents(path) for path in (self.target, self.receipt)]
        result = self.run_installer("--keep")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.server.requests, [])
        self.assertEqual([self.contents(path) for path in (self.target, self.receipt)], before)

    def test_invalid_release_tags_are_rejected_before_downloading(self):
        for tag in ["0.1.12", *("v" + version for version in VERSION_CASES["invalid"])]:
            with self.subTest(tag=tag):
                self.local_fixture("0.1.11")
                self.install_tag(tag)
                self.protected(message="use install.sh from a GitHub release")

    def test_local_development_versions_are_protected(self):
        for target in ("0.1.12", "0.1.13-rc.1"):
            self.fixture_release(target)
            for installed in VERSION_CASES["invalid"]:
                with self.subTest(installed=installed, target=target):
                    self.local_fixture(installed)
                    self.protected()

    def test_cargo_migration_from_formal_to_rc(self):
        old = self.register_cargo(version="0.1.11")
        self.fixture_release("0.1.12-rc.1")
        self.protected(paths=(old,))
        self.upgraded("0.1.12-rc.1", "--migrate", setup_from=old)
        self.assertTrue(old.exists())

    def test_cargo_migration_from_rc_to_formal(self):
        old = self.register_cargo(version="0.1.12-rc.2")
        self.fixture_release("0.1.12")
        self.upgraded("0.1.12", "--migrate", setup_from=old)
        self.assertTrue(old.exists())

    def test_cargo_migration_preserves_newer_local_rc_or_formal(self):
        old = self.register_cargo(version="0.1.11")
        self.quiet_fixture()
        self.fixture_release("0.1.12-rc.2")
        for installed in ("0.1.12-rc.10", "0.1.12", "0.1.12-dev"):
            with self.subTest(installed=installed):
                self.local_fixture(installed)
                self.protected("--migrate", paths=(old,))

    def quiet_fixture(self):
        for name in ("pgrep", "lsof"):
            probe = self.root / "tools" / name
            probe.write_text("#!/bin/sh\nexit 1\n")
            probe.chmod(0o755)

    def test_cleanup_preserves_newer_cargo_rc(self):
        old = self.register_cargo(version="0.1.12-rc.2")
        self.quiet_fixture()
        self.local_fixture("0.1.11")
        # The target tag would allow removing Cargo, but the local version would not.
        self.install_tag("v0.1.13")
        self.protected("--cleanup", paths=(old,))

    def test_cleanup_preserves_unknown_cargo_version(self):
        old = self.register_cargo(version="0.1.12-dev")
        self.quiet_fixture()
        self.local_fixture("0.1.12")
        self.protected("--cleanup", paths=(old,))

    def test_cleanup_preserves_unknown_local_version(self):
        old = self.register_cargo(version="0.1.12-rc.2")
        self.quiet_fixture()
        self.local_fixture("0.1.12-dev")
        self.protected("--cleanup", paths=(old,))

    def test_cleanup_interactive_default_preserves_newer_cargo(self):
        old = self.register_cargo(version="0.1.12-rc.2")
        self.quiet_fixture()
        self.local_fixture("0.1.11")
        before = [self.contents(path) for path in (old, self.target, self.receipt)]
        # A separate interpreter owns the terminal; the test's HTTP server has a thread.
        result = subprocess.run(
            [sys.executable, "-c",
             "import os, pty, sys; sys.exit(os.waitstatus_to_exitcode(pty.spawn(sys.argv[1:])))",
             "/bin/sh", str(self.install), "--cleanup"],
            env=self.env, input="\n", text=True, capture_output=True, timeout=15)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("[y/N]", result.stdout)
        self.assertEqual(self.server.requests, [])
        self.assertEqual([self.contents(path) for path in (old, self.target, self.receipt)], before)

    def test_cleanup_compares_cargo_and_local_regardless_of_the_installer_tag(self):
        old = self.register_cargo(version="0.1.12-rc.2")
        self.quiet_fixture()
        self.local_fixture("0.1.12")
        self.install_tag("v0.1.11")
        before = self.contents(self.target)
        self.server.requests.clear()
        result = self.run_installer("--cleanup")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(old.exists())
        self.assertEqual(self.contents(self.target), before)
        self.assertEqual(self.server.requests, [])

    def test_cargo_in_place_upgrades_to_the_exact_rc_tag(self):
        old = self.register_cargo(version="0.1.12-rc.1")
        origin = self.root / "origin.git"
        (origin / "src").mkdir(parents=True)
        (origin / "Cargo.toml").write_text('[package]\nname="amesh"\nversion="0.1.12-rc.2"\nedition="2021"\n')
        (origin / "src/main.rs").write_text(
            'fn main() { let args = std::env::args().skip(1).collect::<Vec<_>>(); '
            'match args[0].as_str() { "--version" => println!("amesh {}", env!("CARGO_PKG_VERSION")), '
            '"setup" => std::fs::write(std::env::var("AMESH_TEST_SETUP_LOG").unwrap(), '
            'args.join("\n")).unwrap(), _ => std::process::exit(1) } }\n')
        subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=origin, env=self.env,
                       check=True, capture_output=True)
        subprocess.run(["git", "init", "-q", origin], check=True)
        subprocess.run(["git", "-C", origin, "add", "."], check=True)
        subprocess.run(["git", "-C", origin, "-c", "user.name=Installer test", "-c",
                        "user.email=installer@example.invalid", "-c", "commit.gpgSign=false", "commit", "-qm", "fixture"], check=True)
        subprocess.run(["git", "-C", origin, "tag", "v0.1.12-rc.2"], check=True)
        repo = origin.as_uri().removesuffix(".git")
        subprocess.run(["git", "-C", self.root / "cargo-src", "remote", "set-url", "origin", repo], check=True)
        for tag in ("v0.1.12-rc.0", "v0.1.12-rc.2"):
            self.install_tag(tag)
            self.install.write_text(self.install.read_text().replace(
                "repo=https://github.com/tlhc/amesh", f"repo={repo}"))
            if tag.endswith(".0"):
                self.protected("--in-place", paths=(old,))
            else:
                self.server.requests.clear()
                result = self.run_installer("--in-place")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.server.requests, [])
                self.assertEqual(subprocess.check_output([old, "--version"], text=True),
                                 "amesh 0.1.12-rc.2\n")
                self.assertEqual(self.setup_log.read_text().splitlines(), ["setup", "--from", str(old.resolve())])
                self.assertFalse(self.target.exists())
                self.assertFalse(self.receipt.exists())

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
