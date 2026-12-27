"""Counterexamples to the native-host checks, without running hosts."""
import json
import signal
import subprocess
import types
import unittest
from unittest.mock import patch

import native_hosts as hosts


CID = "ask-one"
ASK = {"cid": CID, "nonce": "nonce", "sent": 1, "label": "probe",
       "result": {"open": False, "reply": "got nonce", "closed_by": "recipient", "to_peer_id": "recipient"}}
MESSAGE = f'<peer-message from="@l2-sender" type="ask" correlation-id="{CID}">nonce</peer-message>'
ARGS = {"correlation_id": CID, "message": "got nonce"}


def user(text):
    return {"type": "message", "role": "user", "content": text}


def request(seq, items, tools=(), path="/v1/responses"):
    body = {"input" if path == "/v1/responses" else "messages": items, "tools": list(tools)}
    return {"seq": seq, "time": 2, "path": path, "body": body}


def model(*requests):
    return types.SimpleNamespace(requests=lambda: requests)


def call(cid):
    return {"type": "function_call", "name": "amesh_ack", "namespace": "mcp__amesh",
            "call_id": cid, "arguments": json.dumps(ARGS)}


class ScenarioLaneTests(unittest.TestCase):
    def test_lanes_partition_the_default_list(self):
        default = hosts.select_scenarios([])
        normal = hosts.select_scenarios(["--lane=hosts"])
        lifecycle = hosts.select_scenarios(["--lane=lifecycle"])
        self.assertEqual(hosts.select_scenarios(["--lane=all"]), default)
        self.assertEqual(len(default), len(set(default)))
        self.assertEqual(set(normal) | set(lifecycle), set(default))
        self.assertEqual(set(normal) & set(lifecycle), set())
        self.assertTrue(lifecycle)
        self.assertTrue(all(name.startswith("hub-lifetime") for name in lifecycle))
        self.assertEqual(len(normal) + len(lifecycle), len(default))

    def test_new_scenarios_are_selected_without_workflow_changes(self):
        added = ["future-scenario", "hub-lifetime-future"]
        with patch.object(hosts, "SCENARIOS", [*hosts.SCENARIOS, *added]):
            self.assertIn(added[0], hosts.select_scenarios(["--lane=hosts"]))
            self.assertIn(added[1], hosts.select_scenarios(["--lane=lifecycle"]))
            self.assertEqual(set(hosts.select_scenarios(["--lane=all"])), set(hosts.SCENARIOS))

    def test_explicit_scenario_names_are_unchanged(self):
        self.assertEqual(hosts.select_scenarios(["pi", "claude"]), ["pi", "claude"])
        with self.assertRaises(ValueError):
            hosts.select_scenarios(["--lane=unknown"])


@unittest.skipIf(hosts.windows, "taskkill ends a host there")
class EndTests(unittest.TestCase):
    def test_a_host_is_ended_when_its_group_refuses_the_signal(self):
        with subprocess.Popen(["cat"], stdin=subprocess.PIPE, start_new_session=True) as process:
            with patch.object(hosts.os, "killpg", side_effect=PermissionError):
                hosts.end(process)
            self.assertEqual(process.returncode, -signal.SIGKILL)


class OracleTests(unittest.TestCase):
    def setUp(self):
        self.failed = []
        check = patch.object(hosts, "check", side_effect=lambda name, ok, detail="":
                            self.failed.append(name) if not ok else None)
        check.start()
        self.addCleanup(check.stop)

    def test_first_toolless_turn_does_not_hide_missing_restoration(self):
        restored = {"open": True, "correlation_id": CID, "text": "nonce", "status": "context restored"}
        first = request(1, [user("round 1")])
        second = request(2, [user("you are recipient in circle demo\nPending asks: " + json.dumps([restored]))],
                         [{"type": "function", "name": "other"}])
        history = model(first, second)
        hosts.check_restored("probe", history, types.SimpleNamespace(summaries=1, restored=[CID]),
                             ASK, "recipient", {"to_seq": 0})
        self.assertIn("probe: the first turn request after the compaction hands the open ask back once, whole and marked restored",
                      self.failed)
        self.assertEqual(hosts.first_turn_request(history, 0), first)

    def test_known_side_requests_are_not_turns(self):
        main = request(5, [user("round 1")], [{"type": "function", "name": "other"}])
        title = request(1, [{"role": "system", "content": "You name conversations so the user can find them later in a list of past sessions."},
                            user("round 1")], path="/v1/chat/completions")
        summary = request(2, [{"role": "system", "content": "You are a context summarization assistant. Your task is to read a conversation"},
                              user("round 1")], path="/v1/chat/completions")
        checkpoint = request(3, [user("You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary")])
        automatic = request(4, [user("amesh native automatic context checkpoint")])
        self.assertEqual(hosts.first_turn_request(model(title, summary, checkpoint, automatic, main), 0), main)

    def test_tool_description_is_not_conversation_history(self):
        fake = request(1, [user("round 6")], [{"type": "function", "name": "other",
                     "description": "round 1 round 2 round 3 round 4 round 5 " + MESSAGE}])
        hosts.carries_history("probe", [fake], 6, 1, [ASK], True)
        self.assertEqual(len(self.failed), 1)

    def test_missing_only_round_does_not_pass_an_empty_history_check(self):
        hosts.carries_history("probe", [request(1, [user("different prompt")])], 1, 1, [], True)
        self.assertEqual(len(self.failed), 1)

    def test_real_conversation_history_is_kept(self):
        actual = request(1, [user("round 1 " + MESSAGE), user("round 2")])
        hosts.carries_history("probe", [actual], 2, 1, [ASK], True)
        self.assertEqual(self.failed, [])

    def check_ack(self, calls, records):
        history = model(request(1, [user("round 1 " + MESSAGE), *calls]))
        script = types.SimpleNamespace(handled={CID}, duplicates=[], problems=[])
        with patch.object(hosts, "snapshot", return_value={"peers": [{"peer_id": "recipient", "queued": 0}], "asks": []}), \
                patch.object(hosts, "amesh_json", return_value={"inbox": records}):
            hosts.check_asks("probe", history, script, [ASK], "recipient", {}, 1)

    def test_distinct_ack_calls_are_counted(self):
        self.check_ack([call("call1"), call("call2")], [dict(ARGS, type="ack", failed=False)])
        self.assertEqual(self.failed, ["probe: ask probe has exactly one model ack call"])

    def test_duplicate_sender_acks_are_counted(self):
        record = dict(ARGS, type="ack", failed=False)
        self.check_ack([call("call1")], [record, record])
        self.assertEqual(self.failed, ["probe: ask probe has exactly one sender ack"])

    def test_repeated_history_of_one_call_is_not_a_second_ack(self):
        self.check_ack([call("call1"), call("call1")], [dict(ARGS, type="ack", failed=False)])
        self.assertEqual(self.failed, [])


if __name__ == "__main__":
    unittest.main()
