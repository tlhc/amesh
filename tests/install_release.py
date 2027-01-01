"""Exercise the installer with actual release assets over an isolated HTTP server."""
import functools
from contextlib import closing
import hashlib
import http.server
import json
import os
from pathlib import Path
import platform
import shlex
import shutil
import sqlite3
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import unittest
import urllib.request
from unittest.mock import patch

from free_port import free_port
import upgrade_state
from upgrade_state import (STUCK, UpgradeState, historical_repo, previous_platform_release, restore_backup, schema,
                           verify_historical_archive, version_key)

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


def compare_versions(command, *args):
    functions = "\n".join(map(installer_function, ("release_version", "no_newer")))
    return subprocess.run(["sh", "-c", functions + "\n" + command, "versions", *args],
                          capture_output=True, text=True).returncode == 0


class HistoricalReleaseTests(unittest.TestCase):
    @staticmethod
    def entry(tag, platform="macos-arm64", draft=False):
        return {"tag_name": tag, "draft": draft, "assets": [{"name": f"amesh-{tag}-{platform}.tar.gz"}]}

    def test_no_earlier_published_release_returns_none(self):
        for releases in ([], [self.entry("v0.1.11", draft=True)], [self.entry("v0.1.12")],
                         [self.entry("v0.1.11-dev")]):
            with self.subTest(releases=releases):
                self.assertIsNone(previous_platform_release(releases, "v0.1.12-rc.1", "macos", "arm64"))

    def test_missing_historical_repository_fails_in_ci_and_skips_locally(self):
        with self.subTest(case="ci"), patch.dict(os.environ, {"GITHUB_ACTIONS": "true"}, clear=True):
            try:
                historical_repo(self)
            except unittest.SkipTest as error:
                self.fail(f"CI must fail rather than skip: {error}")
            except AssertionError as error:
                self.assertIn("AMESH_TEST_HISTORICAL_REPO", str(error))
            else:
                self.fail("CI must reject a missing historical repository")
        with self.subTest(case="local"), patch.dict(os.environ, {}, clear=True), self.assertRaises(unittest.SkipTest):
            historical_repo(self)

    def test_earlier_release_without_platform_archive_fails(self):
        for target in ("v0.1.12", "v0.1.12-rc.1"):
            with self.subTest(target=target), self.assertRaisesRegex(ValueError, "earlier.*macos-arm64"):
                previous_platform_release([self.entry("v0.1.11", "linux-arm64")], target, "macos", "arm64")

    def test_formal_target_uses_the_newest_earlier_formal_release(self):
        releases = [self.entry("v0.1.10"), self.entry("v0.1.11"), self.entry("v0.1.12-rc.3")]
        self.assertEqual(previous_platform_release(releases, "v0.1.12", "macos", "arm64"), "v0.1.11")

    def test_formal_target_requires_the_newest_formal_release_for_the_platform(self):
        releases = [self.entry("v0.1.10"), self.entry("v0.1.11", "linux-arm64")]
        with self.assertRaisesRegex(ValueError, "v0.1.11.*macos-arm64"):
            previous_platform_release(releases, "v0.1.12", "macos", "arm64")

    def test_prerelease_target_uses_the_newest_earlier_release(self):
        releases = [self.entry("v0.1.12-rc.10", draft=True), self.entry("v0.1.12-rc.3"),
                    self.entry("v0.1.11"), self.entry("v0.1.12-rc.2"),
                    self.entry("v0.1.12"), self.entry("v0.1.12-dev")]
        self.assertEqual(previous_platform_release(releases, "v0.1.12-rc.4", "macos", "arm64"), "v0.1.12-rc.3")

    def test_prerelease_target_keeps_platform_fallback(self):
        releases = [self.entry("v0.1.12-rc.2"), self.entry("v0.1.12-rc.3", "linux-arm64")]
        self.assertEqual(previous_platform_release(releases, "v0.1.12-rc.4", "macos", "arm64"), "v0.1.12-rc.2")

    def test_formal_target_with_only_earlier_prereleases_uses_the_platform_archive(self):
        self.assertEqual(previous_platform_release([self.entry("v0.1.12-rc.1")], "v0.1.12", "macos", "arm64"),
                         "v0.1.12-rc.1")

    def test_historical_archive_requires_one_matching_checksum(self):
        with tempfile.TemporaryDirectory() as tmp:
            archive = Path(tmp) / "archive.tar.gz"
            checksums = Path(tmp) / "SHA256SUMS"
            archive.write_bytes(b"release")
            line = f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {archive.name}\n"
            checksums.write_text(line)
            verify_historical_archive(archive, checksums)
            for bad in ("", line * 2, line.replace(archive.name, "other.tar.gz"), "0" * 64 + "  " + archive.name):
                with self.subTest(checksums=bad), self.assertRaises(ValueError):
                    checksums.write_text(bad)
                    verify_historical_archive(archive, checksums)

    def test_windows_historical_release_selection(self):
        def entry(tag, windows=True):
            name = f"amesh-{tag}-{'windows-x86_64.zip' if windows else 'linux-x86_64.tar.gz'}"
            return {"tag_name": tag, "draft": False, "assets": [{"name": name}]}

        with self.subTest(case="empty"):
            self.assertIsNone(previous_platform_release([], "v0.1.12-rc.2", "windows", "x86_64", ".zip"))
        with self.subTest(case="no_windows_archive"), self.assertRaisesRegex(ValueError, "no eligible archive.*windows"):
            previous_platform_release([entry("v0.1.11", False)], "v0.1.12-rc.2", "windows", "x86_64", ".zip")
        releases = [entry("v0.1.11"), entry("v0.1.12-rc.1")]
        with self.subTest(case="prerelease"):
            self.assertEqual(previous_platform_release(releases, "v0.1.12-rc.2", "windows", "x86_64", ".zip"), "v0.1.12-rc.1")
        with self.subTest(case="formal"):
            self.assertEqual(previous_platform_release(releases, "v0.1.12", "windows", "x86_64", ".zip"), "v0.1.11")
        with self.subTest(case="first_windows_formal"):
            releases = [entry("v0.1.11", False), entry("v0.1.12-rc.2")]
            self.assertEqual(previous_platform_release(releases, "v0.1.12", "windows", "x86_64", ".zip"), "v0.1.12-rc.2")
        with self.subTest(case="missing_newest_formal"), self.assertRaisesRegex(ValueError, "v0.1.11.*windows-x86_64"):
            releases = [entry("v0.1.10"), entry("v0.1.11", False), entry("v0.1.12-rc.2")]
            previous_platform_release(releases, "v0.1.12", "windows", "x86_64", ".zip")


class ReleaseVersionTests(unittest.TestCase):
    def call(self, command, *args):
        return compare_versions(command, *args)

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
                    self.assertEqual(version_key("v" + installed) <= version_key("v" + target), i <= j)
        for invalid in VERSION_CASES["invalid"]:
            for installed, target in ((invalid, "1.0.0"), ("0.1.11", invalid)):
                with self.subTest(installed=installed, target=target):
                    self.assertFalse(self.call('no_newer "$1" "$2"', installed, target))
                    with self.assertRaises(ValueError):
                        version_key("v" + invalid)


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
                        TMPDIR=str(self.scratch), AMESH_STATE=str(self.home / "custom.db"), AMESH_GIT_SECS="60",
                        AMESH_REQUEST_SECS="60")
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
        self.env["AMESH_BIND"] = f"127.0.0.1:{free_port()}"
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
        upgrade = setup_from or self.target.exists()
        result = self.run_installer(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.splitlines()[-1],
                         "Open agent sessions keep their old clients until reopened (OpenCode: opencode reload)." if upgrade else "Next step: amesh setup")
        self.assertEqual(self.server.requests, ["/SHA256SUMS", "/" + self.archive.name])
        self.assertEqual(subprocess.check_output([self.target, "--version"], text=True),
                         f"amesh {version}\n")
        self.assertEqual(self.receipt.read_text(), "amesh release installer v1\n")
        self.assertEqual(self.setup_log.read_text().splitlines(),
                         ["setup", "--from", str(setup_from.resolve() if setup_from else self.target)])

    def run_installer(self, *args):
        return subprocess.run(["sh", self.install, *args], env=self.env, text=True,
                              capture_output=True, stdin=subprocess.DEVNULL, start_new_session=True,
                              timeout=STUCK)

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
            env=self.env, input="\n", text=True, capture_output=True, timeout=STUCK)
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

    def test_historical_release_upgrades_live_hub(self):
        self.historical_upgrade()

    def test_legacy_schema_upgrades_live_hub(self):
        self.historical_upgrade("v0.1.1")

    def historical_upgrade(self, legacy_tag=None):
        repo = historical_repo(self)
        pages = upgrade_state.release_pages(repo)
        releases = [entry for page in pages for entry in page]
        if legacy_tag:
            legacy = next((entry for entry in releases if entry.get("tag_name") == legacy_tag and not entry.get("draft")), None)
            self.assertIsNotNone(legacy, f"legacy release {legacy_tag} is missing")
            asset = f"amesh-{legacy_tag}-{self.target_os}-{self.arch}.tar.gz"
            self.assertTrue(any(item.get("name") == asset for item in legacy.get("assets", [])),
                            f"legacy release asset {asset} is missing")
            tag = legacy_tag
        else:
            tag = previous_platform_release(releases, self.tag, self.target_os, self.arch)
            if tag is None:
                print("historical upgrade skipped: no earlier published release", flush=True)
                self.skipTest("no earlier published release")
        print(f"historical upgrade: {tag} -> {self.tag} ({self.target_os}-{self.arch})", flush=True)
        bundle = f"amesh-{tag}-{self.target_os}-{self.arch}"
        download = self.root / "previous"
        download.mkdir()
        subprocess.run(["gh", "release", "download", tag, "--repo", repo, "--dir", download,
                        "--pattern", bundle + ".tar.gz", "--pattern", "SHA256SUMS"], check=True, timeout=STUCK)
        archive = download / (bundle + ".tar.gz")
        verify_historical_archive(archive, download / "SHA256SUMS")
        self.target.parent.mkdir(parents=True)
        with tarfile.open(archive) as package, self.target.open("wb") as output:
            member = package.getmember(f"{bundle}/amesh")
            self.assertTrue(member.isfile())
            with package.extractfile(member) as binary:
                shutil.copyfileobj(binary, output)
        self.target.chmod(0o755)
        self.receipt.write_text("amesh release installer v1\n")

        def cli(*args):
            result = subprocess.run([self.target, *args], env=self.env, cwd=self.home,
                                    capture_output=True, text=True, timeout=STUCK)
            self.assertEqual(result.returncode, 0, result.stderr)
            return result.stdout

        self.assertEqual(cli("--version").strip(), f"amesh {tag[1:]}")
        cli("setup", "pi", "--peer-id", "historical-worker")
        extension = self.home / ".pi/agent/extensions/amesh.ts"
        log = (self.root / "hub.log").open("w+")
        daemon = subprocess.Popen([self.target, "serve"], env=self.env, cwd=self.home, stdout=log, stderr=log)

        def stop():
            if daemon.poll() is None:
                daemon.terminate()
                daemon.wait(timeout=STUCK)
            log.close()

        self.addCleanup(stop)
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

        def health():
            with opener.open(f"http://{self.env['AMESH_BIND']}/health", timeout=STUCK) as answer:
                return json.load(answer)

        def wait_healthy(process, version):
            deadline = time.monotonic() + STUCK
            while True:
                try:
                    answer = health()
                    self.assertEqual(answer["version"], version)
                    return answer
                except OSError:
                    if process.poll() is not None or time.monotonic() >= deadline:
                        log.seek(0)
                        self.fail(f"hub {version} did not start: {log.read()}")
                    time.sleep(0.1)

        old_health = wait_healthy(daemon, tag[1:])
        state = Path(self.env["AMESH_STATE"])
        inode = state.stat().st_ino
        old_binary = self.root / "previous-amesh"
        shutil.copy2(self.target, old_binary)
        sample = UpgradeState(self, self.target, self.env, self.home)
        sample.seed()

        daemon.terminate()
        daemon.wait(timeout=STUCK)
        sample.capture_timer(state)
        if legacy_tag:
            with closing(sqlite3.connect(state)) as database:
                columns = {row[1] for row in database.execute("PRAGMA table_info(jobs)")}
            self.assertNotIn("remote_assignee", columns, "v0.1.1 must have the older jobs schema")
        backup = self.root / "before-upgrade.db"
        with closing(sqlite3.connect(state)) as source, closing(sqlite3.connect(backup)) as destination:
            source.backup(destination)
        daemon = subprocess.Popen([self.target, "serve"], env=self.env, cwd=self.home, stdout=log, stderr=log)
        old_health = wait_healthy(daemon, tag[1:])
        result = self.run_installer()
        self.assertEqual(result.returncode, 0, result.stderr)
        new_health = health()
        self.assertEqual(new_health["version"], self.version)
        self.assertNotEqual(new_health["build"], old_health["build"])
        self.assertIsNone(daemon.poll(), "the original hub process must exec the new binary")
        self.assertEqual(int(state.with_name(state.name + ".pid").read_text().splitlines()[0]), daemon.pid)
        self.assertEqual(state.stat().st_ino, inode)
        if legacy_tag:
            with closing(sqlite3.connect(state)) as database:
                columns = {row[1] for row in database.execute("PRAGMA table_info(jobs)")}
            self.assertIn("remote_assignee", columns, "the old jobs schema must be migrated")
            fresh_state = self.root / "fresh.db"
            fresh_bind = f"127.0.0.1:{free_port()}"
            fresh_env = dict(self.env, AMESH_STATE=str(fresh_state), AMESH_BIND=fresh_bind)
            fresh = subprocess.Popen([BINARY, "serve"], env=fresh_env, cwd=self.home, stdout=log, stderr=log)
            try:
                deadline = time.monotonic() + STUCK
                while not fresh_state.exists():
                    self.assertIsNone(fresh.poll(), "fresh reference hub exited")
                    self.assertLess(time.monotonic(), deadline, "fresh reference hub did not start")
                    time.sleep(0.1)
                while True:
                    try:
                        with opener.open(f"http://{fresh_bind}/health", timeout=STUCK):
                            break
                    except OSError:
                        self.assertIsNone(fresh.poll(), "fresh reference hub exited")
                        self.assertLess(time.monotonic(), deadline, "fresh reference hub did not become ready")
                        time.sleep(0.1)
            finally:
                if fresh.poll() is None:
                    fresh.terminate()
                fresh.wait(timeout=STUCK)
            migrated_schema = schema(state)
            for table, expected_columns in schema(fresh_state).items():
                self.assertEqual(migrated_schema.get(table), expected_columns, f"legacy schema {table}")
        sample.check(self.target)
        opened = sample.acknowledge_open(self.target)
        expected = self.root / "expected-profile"
        expected.mkdir()
        cli("setup", "pi", "--home", str(expected), "--peer-id", "historical-worker")
        self.assertIn('const peerId = "historical-worker"', extension.read_text())

        # each extension carries the directory it was installed into, checked for the upgraded one;
        # the rest is one text
        def apart(path):
            lines = path.read_text().splitlines(keepends=True)
            named = [line for line in lines if line.startswith("const agentDir = ")]
            self.assertEqual(len(named), 1, f"{path} names its agent directory once")
            directory = json.loads(named[0].removeprefix("const agentDir = ").rstrip().removesuffix(";"))
            return "".join(line for line in lines if line != named[0]), Path(directory)

        upgraded, directory = apart(extension)
        fresh, _ = apart(expected / ".pi/agent/extensions/amesh.ts")
        self.assertEqual(directory.resolve(), extension.parents[1].resolve(),
                         "the upgraded Pi extension names its own agent directory")
        self.assertTrue(upgraded == fresh, "the upgraded Pi extension must match a fresh setup by the new binary")

        daemon.terminate()
        daemon.wait(timeout=STUCK)
        daemon = subprocess.Popen([old_binary, "serve"], env=self.env, cwd=self.home, stdout=log, stderr=log)
        wait_healthy(daemon, tag[1:])
        sample.check(old_binary, drain=False)
        written = sample.cli("peer", "notify", "worker", "old version writes after upgrade", "--from-peer", "sender")
        daemon.terminate()
        daemon.wait(timeout=STUCK)
        daemon = subprocess.Popen([old_binary, "serve"], env=self.env, cwd=self.home, stdout=log, stderr=log)
        wait_healthy(daemon, tag[1:])
        saved = sample.request("/asks/pending?peer_id=worker")
        self.assertEqual([row["id"] for row in saved["inbox"]], [written["id"]], "old hub's write persisted")
        daemon.terminate()
        daemon.wait(timeout=STUCK)
        print("old hub read and wrote upgraded state", flush=True)
        restore_backup(self, backup, state)
        daemon = subprocess.Popen([old_binary, "serve"], env=self.env, cwd=self.home, stdout=log, stderr=log)
        wait_healthy(daemon, tag[1:])
        sample.expected["asks"][1] = opened
        sample.check(old_binary)

    def test_live_hub_moves_to_local_without_losing_its_database(self):
        old = self.register_cargo()
        subprocess.run([old, "setup", "pi", "--peer-id", "migration-test"], env=self.env, check=True,
                       stdout=subprocess.DEVNULL)
        daemon = subprocess.Popen([old, "serve"], env=self.env, stderr=subprocess.PIPE, text=True)
        def stop():
            if daemon.poll() is None:
                daemon.terminate()
                daemon.wait(timeout=STUCK)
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
