"""Seed and check a real hub across installer upgrades."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
from contextlib import closing
import sqlite3
import subprocess
import time
import urllib.request

_spec = importlib.util.spec_from_file_location(
    "upgrade_publish", Path(__file__).resolve().parents[1] / "scripts/release/publish.py")
_publish = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_publish)

# how long a check waits for what must happen: only a hang lasts this long, so the limit never
# measures the machine
STUCK = 120


def version_key(tag):
    return _publish.version(tag)


def release_pages(repo):
    return json.loads(subprocess.check_output(
        ["gh", "api", "--paginate", "--slurp", f"repos/{repo}/releases?per_page=100"], timeout=STUCK))


def verify_historical_archive(archive, checksums):
    hashes = [fields[0] for line in checksums.read_text().splitlines() if len(fields := line.split()) == 2
              and fields[1] == archive.name]
    if len(hashes) != 1 or hashlib.sha256(archive.read_bytes()).hexdigest() != hashes[0].lower():
        raise ValueError(f"missing, ambiguous or wrong checksum for {archive.name}")


def restore_backup(test, backup, state):
    with closing(sqlite3.connect(backup)) as source, closing(sqlite3.connect(state)) as destination:
        source.backup(destination)
        test.assertEqual(destination.execute("PRAGMA integrity_check").fetchone()[0], "ok", "restored state integrity")


def schema(state):
    with closing(sqlite3.connect(state)) as db:
        names = [row[0] for row in db.execute(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")]
        return {name: sorted(row[1] for row in db.execute(f'PRAGMA table_info("{name}")')) for name in names}


def historical_repo(test):
    repo = os.environ.get("AMESH_TEST_HISTORICAL_REPO")
    if not repo:
        if os.environ.get("GITHUB_ACTIONS") == "true":
            test.fail("AMESH_TEST_HISTORICAL_REPO is required in CI")
        test.skipTest("set AMESH_TEST_HISTORICAL_REPO to run the historical upgrade")
    return repo


def previous_platform_release(entries, target, os_name, arch, extension=".tar.gz"):
    target_version = version_key(target)
    earlier = []
    for entry in entries:
        tag = entry.get("tag_name", "")
        try:
            version = version_key(tag)
        except ValueError:
            continue
        if not entry.get("draft") and version < target_version:
            earlier.append((version, entry))
    if not earlier:
        return None
    formal = not _publish.prerelease(target)
    candidates = []
    formal_candidates = []
    for version, entry in earlier:
        tag = entry["tag_name"]
        name = f"amesh-{tag}-{os_name}-{arch}{extension}"
        available = any(asset.get("name") == name for asset in entry.get("assets", []))
        if not _publish.prerelease(tag):
            formal_candidates.append((version, tag, available))
        if available:
            candidates.append((version, tag, available))
    if formal and any(available for _, _, available in formal_candidates):
        _, tag, available = max(formal_candidates)
        if not available:
            raise ValueError(f"earlier formal release {tag} has no archive for {os_name}-{arch}")
        print(f"historical upgrade: formal predecessor {tag} for {os_name}-{arch}", flush=True)
        return tag
    if not candidates:
        raise ValueError(f"earlier releases exist, but no eligible archive is available for {os_name}-{arch}")
    _, tag, _ = max(candidates)
    if formal:
        print(f"historical upgrade: no earlier formal {os_name}-{arch} archive; using {tag}", flush=True)
    else:
        print(f"historical upgrade: latest predecessor {tag} for {os_name}-{arch}", flush=True)
    return tag


class UpgradeState:
    def __init__(self, test, executable, env, home):
        self.test = test
        self.executable = executable
        self.env = dict(env, AMESH_PEER_ID="sender")
        self.home = home
        self.http = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        self.expected = {}

    def preserved(self, old, new, label):
        if isinstance(old, dict):
            self.test.assertIsInstance(new, dict, label)
            for key, value in old.items():
                self.test.assertIn(key, new, f"{label} {key}")
                self.preserved(value, new[key], f"{label} {key}")
        elif isinstance(old, list):
            self.test.assertIsInstance(new, list, label)
            self.test.assertEqual(len(new), len(old), label)
            for index, (left, right) in enumerate(zip(old, new)):
                self.preserved(left, right, f"{label} [{index}]")
        else:
            self.test.assertEqual(new, old, label)

    def cli(self, *args):
        result = subprocess.run([self.executable, *map(str, args)], cwd=self.home, env=self.env,
                                capture_output=True, timeout=STUCK)
        self.test.assertEqual(result.returncode, 0, f"{args}: {result.stderr}")
        return json.loads(result.stdout)

    def request(self, path, body=None):
        headers = {}
        if self.env.get("AMESH_TOKEN"):
            headers["Authorization"] = "Bearer " + self.env["AMESH_TOKEN"]
        if body is not None:
            headers["Content-Type"] = "application/json"
        request = urllib.request.Request("http://" + self.env["AMESH_BIND"] + path,
                                         data=json.dumps(body).encode() if body is not None else None,
                                         headers=headers)
        with self.http.open(request, timeout=STUCK) as result:
            return json.load(result)

    def seed(self):
        t = self.test
        # Terminal rows are inside the default 86400-second retention window; target peers exist.
        for peer in ("sender", "worker", "timer"):
            row = self.cli("peer", "register", "--name", peer, "--backend", "pi", "--peer-id", peer,
                           "--path", self.home)
            t.assertEqual(row["peer_id"], peer)
        delivered = self.cli("peer", "notify", "worker", "already received", "--from-peer", "sender")
        first = self.request("/asks/pending?peer_id=worker")
        t.assertEqual([event["id"] for event in first["inbox"]], [delivered["id"]])
        t.assertTrue(first["lease"])
        self.request("/asks/pending/settle", {"peer_id": "worker", "lease": first["lease"]})
        t.assertEqual(self.request("/asks/pending?peer_id=worker")["inbox"], [], "old settle must remove received notification")
        self.expected["delivered"] = delivered["id"]
        queued = []
        for text in ("first queued", "second queued"):
            result = self.cli("peer", "notify", "worker", text, "--from-peer", "sender")
            queued.append({"id": result["id"], "type": "notify", "from_peer": "sender",
                           "to_peer": "worker", "message": text})
        self.expected["queued"] = queued
        closed = self.cli("peer", "ask", "worker", "closed before upgrade", "--from-peer", "sender", "--watch", "false")
        self.cli("peer", "ack", closed["correlation_id"], "--from-peer", "worker", "--message", "already acked")
        opened = self.cli("peer", "ask", "worker", "open before upgrade \u949d", "--from-peer", "sender", "--watch", "false")
        self.expected["asks"] = [self.cli("peer", "wait", item["correlation_id"], "--timeout-seconds", "0")
                                 for item in (closed, opened)]
        t.assertFalse(self.expected["asks"][0]["open"])
        t.assertTrue(self.expected["asks"][1]["open"])
        done = self.cli("jobs", "create", "historical done", "--from-peer", "sender", "--watch", "false")
        done = self.cli("jobs", "update", done["job_id"], "--state", "done", "--result-summary", "done result")
        queued_job = self.cli("jobs", "create", "historical queued", "--from-peer", "sender", "--watch", "false",
                              "--depends-on", done["job_id"])
        self.expected["jobs"] = [done, queued_job]
        self.expected["history"] = [self.cli("jobs", "history", job["job_id"]) for job in (done, queued_job)]
        self.expected["schedule"] = self.cli("schedule", "create", "timer", "future schedule", "--in-seconds", "3600",
                                             "--from-peer", "sender")
        fired = self.cli("schedule", "create", "timer", "fired schedule", "--in-seconds", "1", "--from-peer", "sender")
        deadline = time.monotonic() + STUCK
        while any(row["schedule_id"] == fired["schedule_id"] for row in self.cli("schedule", "list")):
            t.assertLess(time.monotonic(), deadline, "old schedule did not fire")
            time.sleep(0.1)
        result = self.cli("knowledge", "publish", "--title", "historical upgrade", "--body", "historical body",
                          "--applies-to", "upgrade test", "--evidence", "old release", "--peer-id", "sender")
        self.expected["knowledge"] = result["knowledge"]
        fields = ("peer_id", "name", "backend", "circle", "path", "description", "session_id")
        self.expected["peers"] = [{key: row[key] for key in fields} for row in self.cli("peer", "list")]
        return self.expected

    def capture_timer(self, state):
        with closing(sqlite3.connect(state)) as db:
            rows = db.execute("SELECT payload FROM inbox WHERE peer_id = ? ORDER BY seq", ("timer",)).fetchall()
        self.expected["fired"] = [json.loads(row[0]) for row in rows]
        self.test.assertEqual([row.get("message") for row in self.expected["fired"]], ["fired schedule"])

    def acknowledge_open(self, executable):
        self.executable = executable
        opened = self.expected["asks"][1]
        self.cli("peer", "ack", opened["correlation_id"], "--from-peer", "worker", "--message", "after upgrade")
        closed = self.cli("peer", "wait", opened["correlation_id"], "--timeout-seconds", "0")
        self.test.assertFalse(closed["open"], "upgraded hub must accept the open ask's ack")
        self.test.assertEqual(closed["reply"], "after upgrade")
        self.test.assertEqual(closed["closed_by"], "recipient")
        pending = self.request("/asks/pending?peer_id=worker")
        self.test.assertNotIn(opened["correlation_id"], [row.get("correlation_id") for row in pending["asks"]],
                              "acked ask appeared again")
        self.expected["asks"][1] = closed
        return opened

    def check(self, executable, drain=True):
        self.executable = executable
        t = self.test
        expected = self.expected
        fields = ("peer_id", "name", "backend", "circle", "path", "description", "session_id")
        current_peers = self.cli("peer", "list")
        for peer in current_peers:
            t.assertGreater(peer["last_seen"], 0, f"peer {peer['peer_id']} last_seen")
            t.assertIn(peer["status"], ("online", "offline"), f"peer {peer['peer_id']} status")
        peers = [{key: row[key] for key in fields} for row in current_peers]
        t.assertEqual(sorted(peers, key=lambda p: p["peer_id"]),
                      sorted(expected["peers"], key=lambda p: p["peer_id"]), "registered peers")
        for ask in expected["asks"]:
            actual = self.cli("peer", "wait", ask["correlation_id"], "--timeout-seconds", "0")
            for key in ("correlation_id", "text", "from_peer", "from_peer_id", "to_peer", "to_peer_id", "from_circle",
                        "to_circle", "open", "reply", "failed", "opened_at", "closed_at", "closed_by"):
                t.assertEqual(actual.get(key), ask.get(key), f"ask {ask['correlation_id']} {key}")
        for job, history in zip(expected["jobs"], expected["history"]):
            self.preserved(job, self.cli("jobs", "show", job["job_id"]), f"job {job['job_id']}")
            self.preserved(history, self.cli("jobs", "history", job["job_id"]), f"job history {job['job_id']}")
        schedules = self.cli("schedule", "list")
        t.assertEqual(len(schedules), 1, "future schedule count")
        self.preserved(expected["schedule"], schedules[0], "future schedule")
        knowledge = self.cli("knowledge", "get", expected["knowledge"]["id"], "--peer-id", "sender")
        self.preserved(expected["knowledge"], knowledge["knowledge"], "knowledge")
        if not drain:
            return
        pending = self.request("/asks/pending?peer_id=worker")
        notifications = [row for row in pending["inbox"] if row.get("type") == "notify"]
        ids = [row.get("id") for row in pending["inbox"]]
        t.assertNotIn(expected["delivered"], ids, "already received notification redelivered")
        closed = expected["asks"][0]["correlation_id"]
        t.assertNotIn(closed, [row.get("correlation_id") for row in pending["inbox"]], "closed ask redelivered")
        t.assertNotIn(closed, [row.get("correlation_id") for row in pending["asks"]], "closed ask listed again")
        t.assertEqual(notifications, expected["queued"], "queued notifications in order")
        t.assertTrue(pending["lease"])
        self.request("/asks/pending/settle", {"peer_id": "worker", "lease": pending["lease"]})
        again = self.request("/asks/pending?peer_id=worker")
        t.assertEqual(again["inbox"], [], "queued notifications redelivered after settle")
        timer = self.request("/asks/pending?peer_id=timer")
        t.assertEqual(timer["inbox"], expected["fired"], "schedule fired exactly once")
        t.assertTrue(timer["lease"])
        self.request("/asks/pending/settle", {"peer_id": "timer", "lease": timer["lease"]})
        t.assertEqual(self.request("/asks/pending?peer_id=timer")["inbox"], [], "schedule redelivered")
