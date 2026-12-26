"""Exercise the native Windows release installer in a disposable Windows CI account.

Usage: python tests/install_windows.py AMESH_EXE [--archive RELEASE_ZIP]
The product script is rendered only into the test's private directory. Both shells run
serially because the real HKCU Path value is shared. Upgrades also visit the actual
account's Codex profile; run only on a disposable CI account.
"""
import argparse
from contextlib import closing
import ctypes
from ctypes import wintypes
import functools
import hashlib
import http.server
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import shlex
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.request
import winreg
import zipfile
from unittest.mock import patch

from upgrade_state import (STUCK, UpgradeState, historical_repo, previous_platform_release, release_pages, restore_backup,
                           verify_historical_archive, version_key)

PROJECT = Path(__file__).resolve().parents[1]
INSTALLER = PROJECT / "scripts/release/install.ps1"
VECTORS = PROJECT / "tests/fixtures/release_versions.json"
HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}))
RECEIPT = "amesh release installer v1"


def get_path():
    with winreg.OpenKey(winreg.HKEY_CURRENT_USER, "Environment") as key:
        try:
            return winreg.QueryValueEx(key, "Path")
        except FileNotFoundError:
            return None


def environment_names():
    with winreg.OpenKey(winreg.HKEY_CURRENT_USER, "Environment") as key:
        return {winreg.EnumValue(key, i)[0] for i in range(winreg.QueryInfoKey(key)[1])}


def set_path(value):
    with winreg.CreateKey(winreg.HKEY_CURRENT_USER, "Environment") as key:
        if value is None:
            try:
                winreg.DeleteValue(key, "Path")
            except FileNotFoundError:
                pass
        else:
            winreg.SetValueEx(key, "Path", 0, value[1], value[0])


class QuietServer(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.server.requests.append(self.path)
        if self.path in self.server.redirects:
            self.send_response(302)
            self.send_header("Location", self.server.redirects[self.path])
            self.end_headers()
            return
        super().do_GET()


def version_of(executable, env=None):
    return subprocess.check_output([executable, "--version"], env=env, text=True).strip()


def wait_for(predicate):
    deadline = time.monotonic() + STUCK
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.1)
    return None


def listener_pid(port, address="127.0.0.1"):
    out = subprocess.check_output(["netstat", "-ano", "-p", "TCP"], text=True, timeout=STUCK)
    for line in out.splitlines():
        fields = line.split()
        if len(fields) == 5 and fields[1] == f"{address}:{port}" and fields[3] == "LISTENING":
            return int(fields[4])
    return None


def program_of(pid):
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    kernel.OpenProcess.restype = wintypes.HANDLE
    kernel.QueryFullProcessImageNameW.argtypes = [wintypes.HANDLE, wintypes.DWORD,
                                                   wintypes.LPWSTR, ctypes.POINTER(wintypes.DWORD)]
    kernel.CloseHandle.argtypes = [wintypes.HANDLE]
    handle = kernel.OpenProcess(0x1000, False, pid)
    if not handle:
        return None
    try:
        buf = ctypes.create_unicode_buffer(32768)
        size = wintypes.DWORD(len(buf))
        if kernel.QueryFullProcessImageNameW(handle, 0, buf, ctypes.byref(size)):
            return Path(buf.value)
    finally:
        kernel.CloseHandle(handle)
    return None


def pack_zip(path, executable, version):
    bundle = f"amesh-v{version}-windows-x86_64"
    with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_DEFLATED) as z:
        z.write(executable, f"{bundle}/amesh.exe")


class PathSafetyTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="amesh-installer-safety-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.home = self.root / "home"
        self.home.mkdir()
        self.local = self.root / "local"
        self.local.mkdir()
        self.source = INSTALLER.read_text(encoding="ascii").replace("@AMESH_RELEASE_TAG@", f"v{VERSION}")
        self.assertTrue(self.source.rstrip().endswith("Install-Amesh"))
        self.functions = self.source.rsplit("\nInstall-Amesh", 1)[0]
        self.env = {key: os.environ[key] for key in ("SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT") if key in os.environ}
        system = Path(self.env["SYSTEMROOT"])
        self.env.update(PATH=os.pathsep.join([str(system / "System32"), str(system)]),
                        HOME=str(self.home), USERPROFILE=str(self.home),
                        LOCALAPPDATA=str(self.local), APPDATA=str(self.root / "appdata"),
                        TEMP=str(self.root), TMP=str(self.root), OS="Windows_NT",
                        AMESH_STATE=str(self.root / "state.db"))
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.port = sock.getsockname()[1]
        self.env["AMESH_BIND"] = f"127.0.0.1:{self.port}"

    def powershell(self, body, env=None):
        script = self.root / f"probe-{time.time_ns()}.ps1"
        script.write_text(self.functions + "\n" + body, encoding="ascii")
        return subprocess.run([SHELL, "-NoProfile", "-NonInteractive", "-File", script],
                              cwd=self.root, env=env or self.env, capture_output=True,
                              text=True, timeout=STUCK)

    def image(self):
        directory = self.root / "Install Directory With Spaces"
        directory.mkdir()
        executable = directory / "amesh.exe"
        shutil.copyfile(BINARY, executable)
        get_short = ctypes.windll.kernel32.GetShortPathNameW
        get_short.argtypes = [wintypes.LPCWSTR, wintypes.LPWSTR, wintypes.DWORD]
        get_short.restype = wintypes.DWORD
        buffer = ctypes.create_unicode_buffer(32768)
        count = get_short(str(executable), buffer, len(buffer))
        self.assertTrue(count and count < len(buffer), "GetShortPathNameW failed")
        short = buffer.value
        self.assertNotEqual(short.casefold(), str(executable).casefold(), "8.3 alias unavailable")
        return executable, short

    def start_hub(self, image):
        child = subprocess.Popen([str(image), "serve"], cwd=self.root, env=self.env,
                                 stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                 stderr=subprocess.DEVNULL)
        def stop():
            if child.poll() is None:
                child.kill()
                child.wait(timeout=STUCK)
        self.addCleanup(stop)
        def healthy():
            try:
                with HTTP.open(f"http://127.0.0.1:{self.port}/health", timeout=STUCK) as response:
                    return json.load(response).get("ok") is True and (self.root / "state.db.pid").exists()
            except OSError:
                return False
        self.assertTrue(wait_for(healthy), "private hub did not start")
        return child

    def get_hub(self, path, before=""):
        env = dict(self.env, AMESH_TEST_EXECUTABLE=str(path))
        return self.powershell(before + '''$profile = Get-Profile
$probe = Get-MarkerProcess $profile.Marker
try { Write-Output ("running image: " + $probe.Process.MainModule.FileName) }
finally { $probe.Process.Dispose() }
try { $hub = Get-Hub $profile $env:AMESH_TEST_EXECUTABLE }
catch { Write-Output $_.Exception.Message; exit 1 }
if (!$hub) { throw "expected the private hub" }
try { Write-Output ("verified image: " + $hub.Process.MainModule.FileName) }
finally { $hub.Process.Dispose() }
''', env)

    def test_long_image_short_executable_verifies(self):
        long, short = self.image()
        self.start_hub(long)
        result = self.get_hub(short)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_short_image_long_executable_verifies(self):
        # Windows reports the long image path even after a short-path launch.
        long, short = self.image()
        self.start_hub(short)
        result = self.get_hub(long)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_identical_copy_is_not_the_running_image(self):
        long, _ = self.image()
        copy = self.root / "copy.exe"
        shutil.copyfile(long, copy)
        self.start_hub(long)
        result = self.get_hub(copy)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Cannot verify hub identity", result.stdout + result.stderr)

    def test_type_load_failure_has_identity_guidance(self):
        image, _ = self.image()
        self.start_hub(image)
        result = self.get_hub(image, 'function Add-Type { throw "test type-loader failure" }\n')
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Stop the correct hub and rerun", result.stdout + result.stderr)
        self.assertIn("test type-loader failure", result.stdout + result.stderr)

    def assert_path_rejected_before_any_change(self, local_name, reason):
        local = self.root / local_name
        env = dict(self.env, LOCALAPPDATA=str(local), AMESH_AUDIT_SENTINEL="EXPANDED")
        body = '''$script:downloads = 0
$script:pathWrites = 0
$script:pathValue = "original"
$script:pathKind = "ExpandString"
function Invoke-WebRequest { $script:downloads++; throw "download reached" }
function Update-UserPath { $script:pathWrites++; $script:pathValue = "changed"; $script:pathKind = "String" }
$message = ""
try { Install-Amesh; $message = "accepted" } catch { $message = $_.Exception.Message }
[pscustomobject]@{ message=$message; downloads=$script:downloads; writes=$script:pathWrites;
                  value=$script:pathValue; kind=$script:pathKind } | ConvertTo-Json -Compress
'''
        result = self.powershell(body, env)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        data = json.loads(result.stdout.strip().splitlines()[-1])
        expected = str(local / "Programs/amesh")
        self.assertIn(expected.casefold(), data["message"].casefold())
        self.assertIn("path", data["message"].lower())
        self.assertIn("zip", data["message"].lower())
        self.assertIn(reason, data["message"].lower())
        self.assertEqual(data["downloads"], 0, data)
        self.assertEqual(data["writes"], 0, data)
        self.assertEqual((data["value"], data["kind"]), ("original", "ExpandString"))
        self.assertFalse(local.exists(), "installer created a directory before refusing")

    def test_expandable_directory_is_rejected_before_any_change(self):
        self.assert_path_rejected_before_any_change("local-%AMESH_AUDIT_SENTINEL%", "environment")

    def test_semicolon_directory_is_rejected_before_any_change(self):
        self.assert_path_rejected_before_any_change("local;semicolon", "semicolon")


class InstallTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not INSTALLER.is_file():
            raise AssertionError("Windows release installer is missing")
        cls.source = INSTALLER.read_text(encoding="ascii")
        cls.temp = tempfile.TemporaryDirectory(prefix="amesh-win-install-fixtures-")
        cls.addClassCleanup(cls.temp.cleanup)
        cls.fixtures = Path(cls.temp.name).resolve()
        cls.normal_zip = cls.fixtures / f"amesh-v{VERSION}-windows-x86_64.zip"
        if ARCHIVE:
            shutil.copyfile(ARCHIVE, cls.normal_zip)
        else:
            pack_zip(cls.normal_zip, BINARY, VERSION)
        cls.fixture_binaries = {}

    @classmethod
    def fixture(cls, version):
        if version in cls.fixture_binaries:
            return cls.fixture_binaries[version]
        path = cls.fixtures / f"fixture-{len(cls.fixture_binaries)}.exe"
        source = path.with_suffix(".rs")
        source.write_text(
            'fn main() { match std::env::args().nth(1).as_deref() { '
            f'Some("--version") => println!("amesh {version}"), '
            'Some("setup") => (), _ => std::process::exit(1) } }\n',
            encoding="ascii")
        subprocess.run(["rustc", source, "--crate-name", "install_fixture", "-o", path],
                       check=True, capture_output=True, timeout=STUCK)
        cls.fixture_binaries[version] = path
        return path

    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="amesh-win-install-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.home = self.root / "profile"
        self.local = self.root / "local"
        self.home.mkdir()
        self.local.mkdir()
        self.target = self.local / "Programs/amesh/amesh.exe"
        self.receipt = self.target.with_name(".amesh-release-install")
        self.state = self.home / ".amesh/state.db"
        self.marker = self.state.with_suffix(".db.pid")
        self.assets = self.root / "assets"
        self.assets.mkdir()
        self.env = {k: v for k, v in os.environ.items()
                    if not k.startswith(("AMESH_", "PI_", "CODEX_", "CLAUDE_", "OPENCODE_", "XDG_"))}
        self.env.pop("GH_TOKEN", None)
        # Python can inherit pwsh's module path even when it starts Windows PowerShell.
        self.env.pop("PSMODULEPATH", None)
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]
        self.env.update(USERPROFILE=str(self.home), HOME=str(self.home), LOCALAPPDATA=str(self.local),
                        APPDATA=str(self.home / "appdata"), AMESH_STATE=str(self.state),
                        AMESH_BIND=f"127.0.0.1:{self.port}", AMESH_HUB_START_SECS="60", AMESH_GIT_SECS="60",
                        AMESH_REQUEST_SECS="60",
                        NO_PROXY="127.0.0.1", no_proxy="127.0.0.1")
        self.original_path = get_path()
        self.addCleanup(set_path, self.original_path)
        self.seed_path = ("%USERPROFILE%\\fixture-bin;C:\\Windows\\System32", winreg.REG_EXPAND_SZ)
        set_path(self.seed_path)
        server = http.server.ThreadingHTTPServer(
            ("127.0.0.1", 0), functools.partial(QuietServer, directory=self.assets))
        self.server = server
        server.requests = []
        server.redirects = {}
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        self.addCleanup(self.stop_hub)
        self.release(VERSION)

    def release(self, version, binary=None):
        self.version = version
        self.archive = self.assets / f"amesh-v{version}-windows-x86_64.zip"
        if binary is None and version == VERSION:
            shutil.copyfile(self.normal_zip, self.archive)
        else:
            pack_zip(self.archive, binary or self.fixture(version), version)
        with zipfile.ZipFile(self.archive) as archive:
            self.expected_digest = hashlib.sha256(
                archive.read(f"amesh-v{version}-windows-x86_64/amesh.exe")).hexdigest()
        self.checksums = self.assets / "SHA256SUMS"
        self.checksums.write_text(f"{hashlib.sha256(self.archive.read_bytes()).hexdigest()}  {self.archive.name}\n",
                                  encoding="ascii")

    def render(self, transform=None):
        text = self.source.replace("@AMESH_RELEASE_TAG@", f"v{self.version}")
        remote = 'https://github.com/tlhc/amesh/releases/download/$tag'
        self.assertEqual(text.count(remote), 1)
        text = text.replace(remote, f"http://127.0.0.1:{self.server.server_port}")
        return transform(text) if transform else text

    def run_captured(self, argv, label, *, env=None, timeout=STUCK):
        # A descendant must not keep a subprocess.PIPE open after a timeout on Windows.
        # Files let us reap the direct child and inspect whatever it wrote.
        with tempfile.NamedTemporaryFile(dir=self.root, delete=False) as out, \
             tempfile.NamedTemporaryFile(dir=self.root, delete=False) as err:
            started = time.monotonic()
            print(f"\n  {self._testMethodName}: {label} start", flush=True)
            process = subprocess.Popen(argv, env=env or self.env, cwd=self.root,
                                       stdin=subprocess.DEVNULL, stdout=out, stderr=err)
            timed_out = False
            try:
                code = process.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                timed_out = True
                process.kill()
                code = process.wait(timeout=STUCK)
        stdout = Path(out.name).read_bytes().decode(errors="replace")
        stderr = Path(err.name).read_bytes().decode(errors="replace")
        print(f"  {label} ended in {time.monotonic()-started:.1f}s, exit {code}", flush=True)
        if timed_out:
            self.fail(f"{label} timed out after {timeout}s: {stdout}\n{stderr}")
        return subprocess.CompletedProcess(argv, code, stdout, stderr)

    def install(self, *, env=None, transform=None):
        text = self.render(transform)
        script = self.root / "install.ps1"
        script.write_text(text, encoding="ascii")
        self.server.requests.clear()
        return self.run_captured([SHELL, "-NoProfile", "-NonInteractive", "-File", script],
                                 "installer", env=env)

    def assert_success(self, result, bootstrap=False):
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(version_of(self.target, self.env), f"amesh {self.version}")
        self.assertEqual(hashlib.sha256(self.target.read_bytes()).hexdigest(), self.expected_digest)
        self.assertEqual(self.receipt.read_text().strip(), RECEIPT)
        expected = ["/SHA256SUMS", "/" + self.archive.name]
        self.assertEqual(self.server.requests, ["/install.ps1", "/download.ps1.bin", *expected] if bootstrap else expected)

    def health(self):
        try:
            with HTTP.open(f"http://127.0.0.1:{self.port}/health", timeout=STUCK) as r:
                data = json.load(r)
                return data if data.get("name") == "amesh" and data.get("ok") is True else None
        except OSError:
            return None

    def identity(self):
        # a listener that answers nothing has no marker either: its port is not read
        data = self.health() if self.marker.exists() else None
        if not data:
            return None
        try:
            token = self.marker.read_text().strip()
        except OSError:
            return None  # the hub that answered is being replaced
        return token, data.get("build"), data.get("version")

    def start_hub(self, env=None):
        out = self.run_captured([self.target, "serve", "--background"], "start hub", env=env)
        self.assertEqual(out.returncode, 0, out.stdout + out.stderr)
        identity = wait_for(self.identity)
        self.assertIsNotNone(identity)
        self.assertEqual(listener_pid(self.port), int(identity[0].split(":")[0]))
        return identity

    def stop_hub(self, address="127.0.0.1"):
        pid = listener_pid(self.port, address)
        image = program_of(pid) if pid else None
        if image:
            image = Path(os.path.realpath(image))
            directory = os.path.normcase(os.path.realpath(self.target.parent))
            owns_name = (image.name.lower() == "amesh.exe" or
                         re.fullmatch(r"\.amesh-backup-[0-9a-f]{32}\.exe", image.name))
            if os.path.normcase(str(image.parent)) == directory and owns_name:
                subprocess.run(["taskkill", "/PID", str(pid), "/F"], capture_output=True, timeout=STUCK)
                wait_for(lambda: listener_pid(self.port, address) is None and program_of(pid) is None)

    def snapshot(self):
        paths = self.target, self.receipt
        return [(hashlib.sha256(p.read_bytes()).hexdigest(), p.stat().st_ino) if p.is_file() else None
                for p in paths], get_path(), self.identity()

    def protected(self, *, env=None, transform=None, message=None, no_download=False):
        before = self.snapshot()
        result = self.install(env=env, transform=transform)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        if message:
            self.assertIn(message, result.stderr + result.stdout)
        if no_download:
            self.assertEqual(self.server.requests, [])
        self.assertEqual(self.snapshot(), before)

    def test_version_vectors(self):
        cases = json.loads(VECTORS.read_text())
        for i, left in enumerate(cases["ascending"]):
            for j, right in enumerate(cases["ascending"]):
                with self.subTest(left=left, right=right):
                    self.assertEqual(version_key("v" + left) <= version_key("v" + right), i <= j)
        for invalid in cases["invalid"]:
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                version_key("v" + invalid)
        functions = self.source.rsplit("\nInstall-Amesh", 1)[0]
        script = self.root / "versions.ps1"
        path = str(VECTORS).replace("'", "''")
        script.write_text(functions + f"""
$cases = Get-Content -Raw -LiteralPath '{path}' | ConvertFrom-Json
for ($i = 0; $i -lt $cases.ascending.Count; $i++) {{
    for ($j = 0; $j -lt $cases.ascending.Count; $j++) {{
        $a = $cases.ascending[$i]; $b = $cases.ascending[$j]
        $ok = Test-NoNewer $a $b
        if ($ok -ne ($i -le $j)) {{ throw "wrong order: $a $b" }}
    }}
}}
foreach ($invalid in $cases.invalid) {{
    if ((Test-NoNewer $invalid '1.0.0') -or (Test-NoNewer '0.1.11' $invalid)) {{
        throw "invalid version accepted: $invalid"
    }}
}}
""", encoding="ascii")
        result = subprocess.run([SHELL, "-NoProfile", "-NonInteractive", "-File", script],
                                capture_output=True, text=True, timeout=STUCK)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_fresh_and_cold_reinstall_preserve_path(self):
        original_names = environment_names()
        self.assert_success(self.install())
        self.assertEqual(environment_names(), original_names)
        self.assertIsNone(self.health())
        self.assertFalse((self.home / ".pi/agent/extensions/amesh.ts").exists())
        expected = (self.seed_path[0] + ";" + str(self.target.parent), self.seed_path[1])
        self.assertEqual(get_path(), expected)
        self.assert_success(self.install())
        self.assertEqual(get_path(), expected)
        self.assertIsNone(self.health())
        self.assertEqual(list(self.target.parent.glob(".amesh-backup-*.exe")), [])

    def test_documented_bootstrap_and_failed_download(self):
        served = self.assets / "download.ps1.bin"
        served.write_text(self.render(), encoding="ascii")
        self.server.redirects.update({"/install.ps1": "/download.ps1.bin",
                                      "/missing.ps1": "/missing.ps1.bin"})
        spec = importlib.util.spec_from_file_location("installer_publish", PROJECT / "scripts/release/publish.py")
        publish = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(publish)
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": "tlhc/amesh"}), \
             patch.object(publish, "notes", return_value=("Notes.", "Notes.")):
            body = publish.release_body([], f"v{VERSION}", "a" * 40, windows=True)
        commands = re.findall(r"^powershell -NoProfile .*install\.ps1.*$", body, re.M)
        self.assertEqual(len(commands), 2, body)
        self.assertEqual(commands[0], commands[1])
        documented = commands[0]
        remote = re.search(r"https://[^ ]+/install\.ps1", documented).group()
        def bootstrap(asset):
            self.server.requests.clear()
            url = f"http://127.0.0.1:{self.server.server_port}/{asset}"
            argv = shlex.split(documented.replace(remote, url))
            self.assertEqual(argv[0], "powershell")
            argv[0] = SHELL
            return self.run_captured(argv, "documented bootstrap")
        sentinel = self.root / "install.ps1"
        sentinel.write_text("throw 'local file must remain untouched'\n", encoding="ascii")
        self.assert_success(bootstrap("install.ps1"), bootstrap=True)
        self.start_hub()
        before = self.snapshot()
        original = sentinel.read_bytes()
        result = bootstrap("missing.ps1")
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertEqual(self.server.requests, ["/missing.ps1", "/missing.ps1.bin"])
        self.assertEqual(self.snapshot(), before)
        self.assertEqual(sentinel.read_bytes(), original)

    def test_stale_marker_allows_cold_install(self):
        child = subprocess.Popen(["cmd", "/c", "exit", "0"])
        child.wait()
        self.marker.parent.mkdir(parents=True)
        self.marker.write_text(f"{child.pid}:1\n")
        self.assert_success(self.install())
        self.assertIsNone(self.health())

    def test_historical_release_upgrade_and_rollback(self):
        repo = historical_repo(self)
        pages = release_pages(repo)
        tag = previous_platform_release([entry for page in pages for entry in page],
                                        f"v{VERSION}", "windows", "x86_64", ".zip")
        if tag is None:
            print("historical upgrade skipped: no earlier published release", flush=True)
            self.skipTest("no earlier published release")
        print(f"historical Windows upgrade: {tag} -> v{VERSION}", flush=True)
        name = f"amesh-{tag}-windows-x86_64"
        download = self.root / "previous"
        download.mkdir()
        subprocess.run(["gh", "release", "download", tag, "--repo", repo, "--dir", download,
                        "--pattern", name + ".zip", "--pattern", "SHA256SUMS"], check=True, timeout=STUCK)
        archive = download / (name + ".zip")
        verify_historical_archive(archive, download / "SHA256SUMS")
        self.target.parent.mkdir(parents=True)
        with zipfile.ZipFile(archive) as package, self.target.open("wb") as output:
            with package.open(f"{name}/amesh.exe") as binary:
                shutil.copyfileobj(binary, output)
        self.receipt.write_text(RECEIPT + "\n")
        self.assertEqual(version_of(self.target, self.env), f"amesh {tag[1:]}")
        setup = self.run_captured([self.target, "setup", "pi", "--peer-id", "historical-worker"], "old Pi setup")
        self.assertEqual(setup.returncode, 0, setup.stdout + setup.stderr)
        extension = self.home / ".pi/agent/extensions/amesh.ts"
        previous = self.root / "previous-amesh.exe"
        shutil.copy2(self.target, previous)
        self.start_hub()
        sample = UpgradeState(self, self.target, self.env, self.home)
        sample.seed()

        self.stop_hub()
        self.assertTrue(wait_for(lambda: self.health() is None), "old hub did not stop")
        sample.capture_timer(self.state)
        backup = self.root / "before-upgrade.db"
        with closing(sqlite3.connect(self.state)) as source, closing(sqlite3.connect(backup)) as destination:
            source.backup(destination)
        old = self.start_hub()
        self.assert_success(self.install())
        current = wait_for(self.identity)
        self.assertIsNotNone(current)
        self.assertEqual(current[2], VERSION)
        self.assertNotEqual(current[0], old[0])
        self.assertNotEqual(current[0].split(":")[0], old[0].split(":")[0])
        self.assertEqual(listener_pid(self.port), int(current[0].split(":")[0]))
        pi_source = extension.read_text(encoding="utf-8")
        peer = re.search(r'^const peerId = (.+);$', pi_source, re.M)
        executable = re.search(r'^const executable = (.+);$', pi_source, re.M)
        self.assertIsNotNone(peer, "the upgraded Pi extension must keep the peer ID")
        self.assertIsNotNone(executable, "the upgraded Pi extension must name the executable")
        self.assertEqual(json.loads(peer.group(1)), "historical-worker")
        self.assertEqual(os.path.normcase(os.path.realpath(json.loads(executable.group(1)))),
                         os.path.normcase(os.path.realpath(self.target)))
        sample.check(self.target)
        opened = sample.acknowledge_open(self.target)

        self.stop_hub()
        self.assertTrue(wait_for(lambda: self.health() is None), "new hub did not stop")
        log = (self.root / "rollback-hub.log").open("w+")
        self.addCleanup(log.close)
        def start_previous():
            log.seek(0, os.SEEK_END)
            position = log.tell()
            process = subprocess.Popen([previous, "serve"], cwd=self.home, env=self.env,
                                       stdout=log, stderr=log)
            def stop():
                if process.poll() is None:
                    process.terminate()
                    process.wait(timeout=STUCK)
            self.addCleanup(stop)
            self.assertTrue(wait_for(lambda: self.health() or process.poll() is not None),
                            "old hub did not start")
            if process.poll() is not None:
                log.flush()
                log.seek(position)
                output = log.read()
                self.fail(f"old hub cannot read restored state: {output}")
            self.assertEqual(self.health()["version"], tag[1:])
            return process

        daemon = start_previous()
        sample.check(previous, drain=False)
        written = sample.cli("peer", "notify", "worker", "old version writes after upgrade", "--from-peer", "sender")
        daemon.terminate()
        daemon.wait(timeout=STUCK)
        daemon = start_previous()
        saved = sample.request("/asks/pending?peer_id=worker")
        self.assertEqual([row["id"] for row in saved["inbox"]], [written["id"]], "old hub's write persisted")
        daemon.terminate()
        daemon.wait(timeout=STUCK)
        print("old hub read and wrote upgraded state", flush=True)
        restore_backup(self, backup, self.state)
        daemon = start_previous()
        sample.expected["asks"][1] = opened
        sample.check(previous)
        daemon.terminate()
        daemon.wait(timeout=STUCK)

    def test_hot_reinstall_refreshes_only_existing_integration(self):
        self.assert_success(self.install())
        initial = subprocess.run([self.target, "setup", "pi", "--peer-id", "install-pin"],
                                 env=self.env, capture_output=True, text=True)
        self.assertEqual(initial.returncode, 0, initial.stderr)
        extension = self.home / ".pi/agent/extensions/amesh.ts"
        good = extension.read_bytes()
        extension.write_bytes(re.sub(rb'const build = [^;]+;', b'const build = "stale";', good, count=1))
        self.assertNotEqual(extension.read_bytes(), good)
        old = self.start_hub()
        register = subprocess.run([self.target, "peer", "register", "--name", "install-check",
                                   "--backend", "pi", "--peer-id", "install-check", "--path", self.home],
                                  env=self.env, capture_output=True, text=True)
        self.assertEqual(register.returncode, 0, register.stderr)
        result = self.install()
        self.assert_success(result)
        self.assertIn("Restarting the hub with this terminal's environment", result.stdout + result.stderr)
        new = self.identity()
        self.assertIsNotNone(new)
        self.assertNotEqual(old[0], new[0])
        self.assertNotEqual(old[1], new[1])
        self.assertEqual(new[2], VERSION)
        self.assertEqual(listener_pid(self.port), int(new[0].split(":")[0]))
        self.assertEqual(hashlib.sha256(extension.read_bytes()).digest(), hashlib.sha256(good).digest())
        self.assertFalse((self.home / ".codex/hooks.json").exists())
        self.assertFalse((self.home / ".claude/settings.json").exists())
        with HTTP.open(f"http://127.0.0.1:{self.port}/peers", timeout=STUCK) as response:
            self.assertTrue(any(peer["peer_id"] == "install-check" for peer in json.load(response)))

    def test_open_mcp_survives_reinstall_and_reaches_new_hub(self):
        self.assert_success(self.install())
        old = self.start_hub()
        mcp = subprocess.Popen([self.target, "mcp"], env=self.env, stdin=subprocess.PIPE,
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        def stop():
            if mcp.poll() is None:
                mcp.kill()
                mcp.wait(timeout=STUCK)
        self.addCleanup(stop)
        self.assertIsNone(mcp.poll())
        self.assert_success(self.install())
        self.assertIsNone(mcp.poll())
        self.assertNotEqual(self.identity()[0], old[0])
        # The already-running client must still route real requests to the new hub.
        requests = [
            {"jsonrpc": "2.0", "id": 1, "method": "initialize",
             "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                        "clientInfo": {"name": "installer-test", "version": "0"}}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
        ]
        output, error = mcp.communicate("".join(json.dumps(item) + "\n" for item in requests), timeout=STUCK)
        self.assertEqual(mcp.returncode, 0, error)
        replies = {item["id"]: item for line in output.splitlines()
                   if "id" in (item := json.loads(line))}
        self.assertIn("result", replies[1])
        self.assertTrue(any(tool["name"] == "amesh_whoami" for tool in replies[2]["result"]["tools"]))

    def test_checksum_failure_does_not_stop_hub(self):
        self.assert_success(self.install())
        self.start_hub()
        self.checksums.write_text(f"{'0'*64}  {self.archive.name}\n")
        self.protected(message="checksum")

    def test_duplicate_checksum_does_not_stop_hub(self):
        self.assert_success(self.install())
        self.start_hub()
        self.checksums.write_text(self.checksums.read_text() * 2)
        self.protected(message="checksum")

    def test_checksum_filename_must_match_exactly(self):
        self.assert_success(self.install())
        self.start_hub()
        checksum = hashlib.sha256(self.archive.read_bytes()).hexdigest()
        self.checksums.write_text(f"{checksum}  another name  {self.archive.name}\n")
        self.protected(message="checksum")

    def test_wrong_downloaded_version_does_not_stop_hub(self):
        self.assert_success(self.install())
        self.start_hub()
        self.release("999.0.0-rc.1", BINARY)
        self.protected(message="version")

    def test_unowned_executable_is_preserved(self):
        self.target.parent.mkdir(parents=True)
        shutil.copyfile(BINARY, self.target)
        self.protected(message="receipt", no_download=True)

    def test_downgrade_and_unknown_versions_are_preserved(self):
        self.target.parent.mkdir(parents=True)
        self.receipt.write_text(RECEIPT + "\n")
        for version in ("999.0.0-rc.1", "0.1.12-dev"):
            with self.subTest(version=version):
                shutil.copyfile(self.fixture(version), self.target)
                self.protected(message="version", no_download=True)

    def test_pre_release_and_formal_upgrade(self):
        self.target.parent.mkdir(parents=True)
        self.receipt.write_text(RECEIPT + "\n")
        for old, new in (("0.1.11", "0.1.12-rc.1"), ("0.1.12-rc.1", "0.1.12"),
                         ("0.1.12-rc.2", "0.1.12-rc.10")):
            with self.subTest(old=old, new=new):
                shutil.copyfile(self.fixture(old), self.target)
                self.release(new, self.fixture(new))
                self.assert_success(self.install())

    def wrong_marker(self, transform):
        self.assert_success(self.install())
        original = self.start_hub()[0]
        pid, started = original.split(":")
        try:
            self.marker.write_text(transform(pid, started) + "\n")
            self.protected(message="hub")
        finally:
            self.marker.write_text(original + "\n")

    def test_pid_only_marker_is_not_ownership(self):
        self.wrong_marker(lambda pid, started: pid)

    def test_marker_creation_time_must_match(self):
        self.wrong_marker(lambda pid, started: f"{pid}:{int(started)+1}")

    def test_marker_pid_must_match_listener(self):
        self.assert_success(self.install())
        old = self.start_hub()
        peer = subprocess.Popen([self.target, "mcp"], env=self.env, stdin=subprocess.PIPE,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        def stop():
            if peer.poll() is None:
                peer.stdin.close()
                try:
                    peer.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    peer.kill()
                    peer.wait(timeout=STUCK)
        self.addCleanup(stop)
        command = f"(Get-Process -Id {peer.pid}).StartTime.ToFileTimeUtc()"
        started = subprocess.check_output([SHELL, "-NoProfile", "-Command", command], text=True).strip()
        try:
            self.marker.write_text(f"{peer.pid}:{started}\n")
            self.protected(message="hub")
            self.assertIsNone(peer.poll())
        finally:
            if self.health() and listener_pid(self.port) == int(old[0].split(":")[0]):
                self.marker.write_text(old[0] + "\n")

    def test_auth_environment_mismatch_preserves_hub(self):
        self.assert_success(self.install())
        self.start_hub(env={**self.env, "AMESH_TOKEN": "installer-test-secret"})
        self.protected(message="auth")
        self.protected(env={**self.env, "AMESH_TOKEN": "wrong"}, message="auth")
        self.assert_success(self.install(env={**self.env, "AMESH_TOKEN": "installer-test-secret"}))

    def test_unprotected_hub_does_not_match_a_token_environment(self):
        self.assert_success(self.install())
        self.start_hub()
        self.protected(env={**self.env, "AMESH_TOKEN": "not-used-by-hub"}, message="auth")

    def test_reparse_install_path_is_refused(self):
        actual = self.root / "actual-install"
        actual.mkdir()
        self.target.parent.parent.mkdir(parents=True)
        output = subprocess.run(["cmd", "/c", "mklink", "/J", str(self.target.parent), str(actual)],
                                capture_output=True, text=True)
        self.assertEqual(output.returncode, 0, output.stdout + output.stderr)
        self.addCleanup(os.rmdir, self.target.parent)
        self.protected(message="reparse", no_download=True)

    def test_state_directory_junction_allows_hot_upgrade(self):
        actual = self.root / "actual-state"
        actual.mkdir()
        junction = self.root / "junction"
        output = subprocess.run(["cmd", "/c", "mklink", "/J", str(junction), str(actual)],
                                capture_output=True, text=True)
        self.assertEqual(output.returncode, 0, output.stdout + output.stderr)
        def cleanup():
            self.stop_hub()
            os.rmdir(junction)
        self.addCleanup(cleanup)
        self.state = junction / "state.db"
        self.marker = junction / "state.db.pid"
        self.env["AMESH_STATE"] = str(self.state)
        self.assert_success(self.install())
        old = self.start_hub()
        self.assert_success(self.install())
        new = self.identity()
        self.assertIsNotNone(new)
        self.assertNotEqual(old[0], new[0])
        self.assertNotEqual(old[1], new[1])
        self.assertTrue((actual / "state.db.pid").exists())

    def test_other_address_listener_does_not_block_upgrade(self):
        self.assert_success(self.install())
        old = self.start_hub()
        with socket.socket(socket.AF_INET6, socket.SOCK_STREAM) as other:
            other.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
            other.bind(("::1", self.port))
            other.listen()
            self.assert_success(self.install())
            new = self.identity()
            self.assertIsNotNone(new)
            self.assertNotEqual(old[0], new[0])
            self.assertNotEqual(old[1], new[1])
            with socket.create_connection(("::1", self.port), timeout=STUCK):
                pass

    def test_ipv4_wildcard_listener_without_marker_refuses_upgrade(self):
        self.assert_success(self.install())
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as other:
            other.bind(("0.0.0.0", self.port))
            other.listen()
            with socket.create_connection(("127.0.0.1", self.port), timeout=STUCK):
                pass
            self.assertFalse(self.marker.exists())
            self.protected(message="hub")
            self.assertEqual(other.getsockname()[1], self.port)

    def test_dual_stack_wildcard_listener_without_marker_refuses_upgrade(self):
        self.assert_success(self.install())
        with socket.socket(socket.AF_INET6, socket.SOCK_STREAM) as other:
            other.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
            other.bind(("::", self.port))
            other.listen()
            with socket.create_connection(("127.0.0.1", self.port), timeout=STUCK):
                pass
            self.assertFalse(self.marker.exists())
            self.protected(message="hub")
            self.assertEqual(other.getsockname()[1], self.port)

    def test_bind_scope_change_refuses_hot_upgrade(self):
        self.assert_success(self.install())
        env = {**self.env, "AMESH_TOKEN": "bind-scope-test"}
        self.start_hub(env)
        self.addCleanup(self.stop_hub, "0.0.0.0")
        self.protected(env={**env, "AMESH_BIND": f"0.0.0.0:{self.port}"}, message="hub")

    def state_alias(self):
        alias = self.state.with_name("alias.db")
        os.symlink(self.state.name, alias, target_is_directory=False)
        self.assertTrue(alias.is_symlink())
        self.assertEqual(os.readlink(alias), self.state.name)
        self.assertFalse(alias.with_suffix(".db.pid").exists())
        return alias

    def test_state_file_symlink_other_port_refuses_upgrade(self):
        self.assert_success(self.install())
        self.start_hub()
        alias = self.state_alias()
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            other_port = probe.getsockname()[1]
        self.assertNotEqual(other_port, self.port)
        self.protected(env={**self.env, "AMESH_STATE": str(alias),
                            "AMESH_BIND": f"127.0.0.1:{other_port}"}, message="hub")
        self.assertFalse(alias.with_suffix(".db.pid").exists())

    def test_state_file_symlink_matching_hub_allows_hot_upgrade(self):
        self.assert_success(self.install())
        self.start_hub()
        self.stop_hub()
        alias = self.state_alias()
        self.env["AMESH_STATE"] = str(alias)
        old = self.start_hub()
        self.assert_success(self.install())
        new = self.identity()
        self.assertIsNotNone(new)
        self.assertNotEqual(old[0], new[0])
        self.assertNotEqual(old[1], new[1])
        self.assertTrue(alias.is_symlink())
        self.assertFalse(alias.with_suffix(".db.pid").exists())

    def test_remote_bind_allows_cold_upgrade(self):
        self.assert_success(self.install())
        before = self.target.stat().st_ino
        with socket.socket() as other:
            other.bind(("0.0.0.0", self.port))
            other.listen()
            self.assert_success(self.install(env={
                **self.env, "AMESH_BIND": f"192.0.2.1:{self.port}", "AMESH_TOKEN": "test-remote-token"
            }))
            self.assertNotEqual(self.target.stat().st_ino, before)
            self.assertFalse(self.marker.exists())
            self.assertEqual(other.getsockname()[1], self.port)

    def test_lan_hub_is_preserved_when_background_restart_is_unsupported(self):
        self.assert_success(self.install())
        addresses = {entry[4][0] for entry in socket.getaddrinfo(socket.gethostname(), None, socket.AF_INET)}
        lan = next((address for address in addresses if not address.startswith("127.")), None)
        if not lan:
            self.skipTest("runner has no non-loopback IPv4 address")
        with socket.socket() as probe:
            probe.bind((lan, 0))
            port = probe.getsockname()[1]
        env = {**self.env, "AMESH_BIND": f"{lan}:{port}", "AMESH_TOKEN": "test-lan-token"}
        hub = subprocess.Popen([self.target, "serve"], env=env, stdin=subprocess.DEVNULL,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        def cleanup():
            if hub.poll() is None:
                hub.terminate()
                hub.wait(timeout=STUCK)
        self.addCleanup(cleanup)
        def healthy():
            try:
                with HTTP.open(f"http://{lan}:{port}/health", timeout=STUCK) as reply:
                    return json.load(reply).get("ok")
            except OSError:
                return None
        self.assertTrue(wait_for(healthy))
        old_marker = self.marker.read_bytes()
        self.protected(env=env, message="automatically restart")
        self.assertIsNone(hub.poll())
        self.assertEqual(self.marker.read_bytes(), old_marker)
        self.assertTrue(healthy())

    def test_health_and_marker_of_a_foreign_process_are_not_ownership(self):
        self.assert_success(self.install())
        server_code = """
import http.server, json, sys
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200); self.end_headers()
        self.wfile.write(json.dumps({"name":"amesh","ok":True,"build":"foreign","version":sys.argv[2]}).encode())
    def log_message(self, *_): pass
http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), Handler).serve_forever()
"""
        child = subprocess.Popen([sys.executable, "-c", server_code, str(self.port), VERSION],
                                 stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        def stop():
            if child.poll() is None:
                child.terminate()
                child.wait(timeout=STUCK)
        self.addCleanup(stop)
        self.assertIsNotNone(wait_for(self.health))
        command = f"(Get-Process -Id {child.pid}).StartTime.ToFileTimeUtc()"
        started = subprocess.check_output([SHELL, "-NoProfile", "-Command", command], text=True).strip()
        self.marker.parent.mkdir(parents=True, exist_ok=True)
        self.marker.write_text(f"{child.pid}:{started}\n")
        self.protected(message="hub")
        self.assertIsNone(child.poll())

    def test_foreign_listener_is_left_alone(self):
        self.assert_success(self.install())
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", self.port))
            listener.listen()
            self.protected(message="hub")
            self.assertEqual(listener.getsockname()[1], self.port)

    def test_first_install_with_foreign_listener(self):
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", self.port))
            listener.listen()
            self.assert_success(self.install())
            self.assertFalse(self.marker.exists())
            self.assertEqual(listener.getsockname()[1], self.port)

    def test_locked_executable_leaves_old_hub_running(self):
        self.assert_success(self.install())
        self.start_hub()
        # Windows CRT's read handle cannot be deleted or renamed while open.
        with self.target.open("rb"):
            self.protected(message="close")
        self.assertEqual(list(self.target.parent.glob(".amesh-backup-*.exe")), [])

    def test_failed_placement_restores_old_file_and_hub(self):
        self.assert_success(self.install())
        self.start_hub()
        def fail_placement(text):
            old = "try { Move-InstallFile $staged $executable }"
            self.assertIn(old, text)
            return text.replace(old, "try { throw 'simulated placement failure' }", 1)
        self.protected(transform=fail_placement, message="simulated placement failure")
        self.assertEqual(list(self.target.parent.glob(".amesh-backup-*.exe")), [])

    def test_failed_placement_recovers_an_old_hub_that_exited(self):
        self.assert_success(self.install())
        original = self.start_hub()
        before = hashlib.sha256(self.target.read_bytes()).digest(), self.receipt.read_bytes(), get_path()
        def fail_placement(text):
            old = "try { Move-InstallFile $staged $executable }"
            self.assertIn(old, text)
            return text.replace(old, "try { $oldHub.Process.Kill(); $null = $oldHub.Process.WaitForExit(10000); "
                                "throw 'simulated placement failure' }", 1)
        result = self.install(transform=fail_placement)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("simulated placement failure", result.stdout + result.stderr)
        self.assertEqual((hashlib.sha256(self.target.read_bytes()).digest(), self.receipt.read_bytes(), get_path()), before)
        restored = wait_for(self.identity)
        self.assertIsNotNone(restored)
        self.assertNotEqual(restored[0], original[0])
        self.assertEqual(restored[1:], original[1:])

    def test_raced_new_hub_is_accepted(self):
        self.assert_success(self.install())
        old = self.start_hub()
        winner = []
        errors = []
        raced = self.root / "raced"
        def race():
            try:
                if not wait_for(lambda: listener_pid(self.port) != int(old[0].split(":")[0])):
                    raise AssertionError("old hub did not leave the port")
                output = subprocess.run([self.target, "serve", "--background"], env=self.env,
                                        capture_output=True, text=True, timeout=STUCK)
                if output.returncode != 0 or "hub ready at" not in output.stdout:
                    raise AssertionError(output.stdout + output.stderr)
                winner.append(wait_for(self.identity))
            except BaseException as error:
                errors.append(error)
            finally:
                raced.touch()
        worker = threading.Thread(target=race)
        worker.start()
        def pause(text):
            anchor = "    & $Executable serve --background"
            self.assertIn(anchor, text)
            # the installer starts its hub only once the race for the port is over
            wait = "    while (!(Test-Path -LiteralPath $env:AMESH_TEST_RACED)) { Start-Sleep -Milliseconds 50 }\n"
            return text.replace(anchor, wait + anchor, 1)
        try:
            self.assert_success(self.install(transform=pause, env={**self.env, "AMESH_TEST_RACED": str(raced)}))
        finally:
            worker.join()
        self.assertEqual(errors, [])
        self.assertEqual(winner, [self.identity()])
        self.assertNotEqual(winner[0][0], old[0])

    def test_old_hub_cannot_pass_same_version_restart_check(self):
        self.assert_success(self.install())
        original = self.start_hub()
        def keep_old(text):
            anchor = "if (!$Old.Process.HasExited) {"
            self.assertIn(anchor, text)
            return text.replace(anchor, "if ($false) {", 1)
        result = self.install(transform=keep_old)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("New hub not verified", result.stderr + result.stdout)
        self.assertEqual(self.identity(), original)
        self.assertEqual(len(list(self.target.parent.glob(".amesh-backup-*.exe"))), 1)

    def test_new_user_path_and_other_install_on_path(self):
        set_path(None)
        other = self.home / ".cargo/bin/amesh.exe"
        other.parent.mkdir(parents=True)
        shutil.copyfile(self.fixture("999.0.0-rc.1"), other)
        before = other.read_bytes()
        self.env["PATH"] = str(other.parent) + os.pathsep + self.env["PATH"]
        result = self.install()
        self.assert_success(result)
        self.assertIn("Another amesh on PATH", result.stdout + result.stderr)
        self.assertEqual(other.read_bytes(), before)
        self.assertEqual(get_path(), (str(self.target.parent), winreg.REG_EXPAND_SZ))

    def test_existing_path_entry_is_not_rewritten(self):
        self.seed_path = (self.seed_path[0] + ";%LOCALAPPDATA%\\Programs\\amesh;", winreg.REG_EXPAND_SZ)
        set_path(self.seed_path)
        self.assert_success(self.install())
        self.assertEqual(get_path(), self.seed_path)

    def test_literal_percent_directory_installs_without_duplicate_path(self):
        self.local = self.root / "local%"
        self.target = self.local / "Programs/amesh/amesh.exe"
        self.receipt = self.target.with_name(".amesh-release-install")
        self.env["LOCALAPPDATA"] = str(self.local)
        # Use the nondefault kind to catch an updater that resets it to ExpandString.
        self.seed_path = (self.seed_path[0], winreg.REG_SZ)
        set_path(self.seed_path)
        self.assert_success(self.install())
        directory = str(self.target.parent)
        expected = (f"{self.seed_path[0]};{directory}", self.seed_path[1])
        self.assertEqual(get_path(), expected)

        def update_again(text):
            self.assertTrue(text.rstrip().endswith("Install-Amesh"))
            return text.rsplit("\nInstall-Amesh", 1)[0] + """
$directory = Join-Path $env:LOCALAPPDATA 'Programs\\amesh'
Update-UserPath $directory
if (!(Test-PathEntry $env:Path $directory)) { throw "Missing installed process Path entry" }
"""

        result = self.install(transform=update_again)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(get_path(), expected)
        self.assertEqual(self.server.requests, [])


def main():
    global SHELL, BINARY, ARCHIVE, VERSION
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=Path)
    parser.add_argument("--archive", type=Path)
    parser.add_argument("--shell", choices=("powershell.exe", "pwsh"))
    parser.add_argument("--case", action="append")
    opts = parser.parse_args()
    if os.name != "nt" or os.environ.get("GITHUB_ACTIONS") != "true" or not os.environ.get("RUNNER_TEMP"):
        raise SystemExit("The Windows installer tests write the real user Path; run only in disposable Windows CI.")
    BINARY = opts.binary.resolve()
    ARCHIVE = opts.archive.resolve() if opts.archive else None
    VERSION = version_of(BINARY).removeprefix("amesh ")
    failed = False
    for SHELL in ([opts.shell] if opts.shell else ["powershell.exe", "pwsh"]):
        print(f"Testing native installer with {SHELL}", flush=True)
        classes = (PathSafetyTests, InstallTests)
        if opts.case:
            suite = unittest.TestSuite(next(cls(name) for cls in classes if hasattr(cls, name)) for name in opts.case)
        else:
            suite = unittest.TestSuite(unittest.defaultTestLoader.loadTestsFromTestCase(cls) for cls in classes)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        failed |= not result.wasSuccessful()
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
