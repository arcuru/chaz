#!/usr/bin/env python3
"""Offline budget and evidence checks: no model endpoint is ever contacted."""

import json
import sqlite3
import subprocess
import tempfile
import unittest
from pathlib import Path

import cbor2
from real_evidence import inspect, readonly
from real_model import MAX_BYTES, MAX_CALLS, MAX_OUTPUT, Budget


class RelayTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.trace = Path(self.temp.name) / "trace.jsonl"
        self.budget = Budget(self.trace, "test", 0.15, 0.60)
        self.addCleanup(self.budget.file.close)
        self.raw = json.dumps(
            {"model": "test", "messages": [], "max_tokens": 10000}
        ).encode()

    def test_cap_and_seventh_request(self):
        for _ in range(MAX_CALLS):
            payload = json.loads(self.budget.prepare(self.raw))
            self.assertEqual(payload["max_tokens"], MAX_OUTPUT)
        with self.assertRaises(ValueError):
            self.budget.prepare(self.raw)
        self.assertEqual(len(self.trace.read_text().splitlines()), MAX_CALLS)

    def test_wrong_model_streaming_and_size(self):
        for raw in (
            b'{"model":"wrong"}',
            b'{"model":"test","stream":true}',
            b"x" * (MAX_BYTES + 1),
        ):
            with self.assertRaises(ValueError):
                self.budget.prepare(raw)
        self.assertEqual(self.budget.count, 0)

    def test_bad_rates_and_spend(self):
        for rate in (0, -1, float("nan"), float("inf"), 100):
            with self.assertRaises(ValueError):
                Budget(Path(self.temp.name) / "unused", "test", rate, 0.60)

    def test_existing_ledger_refused(self):
        with self.assertRaises(FileExistsError):
            Budget(self.trace, "test", 0.15, 0.60)

    def test_result_requires_content_usage_cost_and_cap(self):
        valid = {
            "id": "response",
            "usage": {"prompt_tokens": 10, "completion_tokens": 10, "cost": 0.00001},
            "choices": [{"finish_reason": "stop", "message": {"content": "yes"}}],
        }
        self.budget.result(valid)
        for usage in (
            {},
            {"prompt_tokens": 1, "completion_tokens": 513, "cost": 0},
            {"prompt_tokens": 1, "completion_tokens": 1},
            {"prompt_tokens": 1, "completion_tokens": 1, "cost": 1},
        ):
            with self.assertRaises(ValueError):
                self.budget.result(dict(valid, usage=usage))
        with self.assertRaises(ValueError):
            self.budget.result(dict(valid, choices=[{"message": {"content": None}}]))

    def test_halt_refuses_requests(self):
        self.budget.halted = True
        with self.assertRaises(ValueError):
            self.budget.prepare(self.raw)


class EvidenceTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / "state-daemon").mkdir()
        self.primary = self.root / "state-daemon/eidetica.db"
        self.cache = self.primary.with_suffix(".db.cache")
        self.db = sqlite3.connect(self.primary)
        self.addCleanup(self.db.close)
        self.db.execute("attach database ? as cache", (str(self.cache),))
        self.db.executescript(
            "create table entries(tree_id,entry_cbor);"
            "create table cache.store_state_namespaces(namespace_id,database_id,"
            "store_name,lifecycle,status,scope_user_uuid,projection_name,projection_version);"
            "create table cache.store_state_records(namespace_id,record_value);"
            "insert into cache.store_state_namespaces values"
            "(1,'target','turn_attempts',0,1,'','eidetica/table/rows',0),"
            "(2,'other','turn_attempts',0,1,'','eidetica/table/rows',0),"
            "(3,'target','turn_attempts',0,1,'','eidetica/table/rows',0);"
        )
        self.log = self.root / "bridge.log"
        self.binding = (
            'Channel bound to session transport="matrix" login_id="@agent:e2e.test" '
            'channel="!room:e2e.test" \x1b[3msession_db_id\x1b[0m=target\n'
        )
        self.log.write_text(
            self.binding.replace("room:", "room2:").replace("target", "other")
            + self.binding
        )
        self.trace = []
        self.room = []
        self.records = []
        self.add_turn("SEND", "LOCAL")

    def add_turn(self, send, final, call_id="call"):
        attempt = {"attempt_id": f"attempt-{send}", "request_id": f"request-{send}"}
        self.attempt(1, "Completed", send)
        body = f"marker-{send}"
        final_text = f"marker-{final}"
        function = {"name": "matrix__send", "arguments": json.dumps({"body": body})}
        for response_id, model_sequence, sequence, terminal, content in (
            (f"send-{send}", 0, 0, False, None),
            (f"final-{send}", 1, 2, True, final_text),
        ):
            self.trace.extend(
                [
                    {"type": "reserve", "worst_usd": 0.01},
                    {
                        "type": "result",
                        "response_id": response_id,
                        "content": content,
                        "usage": {"cost": 0.001},
                        "tool_calls": []
                        if terminal
                        else [{"id": call_id, "function": function.copy()}],
                    },
                ]
            )
            self.records.append(
                dict(
                    attempt,
                    sequence=sequence,
                    message={
                        "ModelResponse": {
                            "metadata": {"response_id": response_id},
                            "model_sequence": model_sequence,
                            "terminal": terminal,
                            "content": content,
                            "tool_calls": []
                            if terminal
                            else [{"id": call_id, **function}],
                        },
                    },
                )
            )
        self.records.append(
            dict(
                attempt,
                sequence=1,
                message={
                    "ToolResult": {
                        "call_id": call_id,
                        "call_index": 0,
                        "model_sequence": 0,
                        "name": "matrix__send",
                        "outcome": "Success",
                    },
                },
            )
        )
        self.room.append(
            {
                "type": "m.room.message",
                "sender": "@agent:e2e.test",
                "content": {"body": body},
            }
        )

    def attempt(self, namespace, status, send="SEND"):
        obj = {
            "attempt_id": f"attempt-{send}",
            "request_id": f"request-{send}",
            "status": status,
        }
        self.db.execute(
            "insert into cache.store_state_records values(?,?)",
            (namespace, json.dumps(obj).encode()),
        )
        self.db.commit()

    def transcript(self, obj, store="turn_transcript", tree="target", key=None):
        if key is None:
            key = f"{obj['sequence']:020}:{obj['attempt_id']}:"
        data = json.dumps({"children": {key: {"Text": json.dumps(obj)}}}).encode()
        entry = {"subtrees": [{"name": store, "data": data}]}
        self.db.execute("insert into entries values(?,?)", (tree, cbor2.dumps(entry)))
        self.db.commit()

    def save(self):
        for obj in self.records:
            self.transcript(obj)
        (self.root / "model.jsonl").write_text(
            "\n".join(json.dumps(x) for x in self.trace) + "\n"
        )
        (self.root / "room.json").write_text(json.dumps({"chunk": self.room}))

    def check(self, final=False):
        self.save()
        return self.inspect(final)

    def inspect(self, final=False):
        return inspect(self.root, "marker", "!room:e2e.test", final)

    def test_positive_correlation(self):
        self.assertEqual(self.check()["completed_turns"], 1)

    def test_missing_or_ambiguous_binding(self):
        self.save()
        for log in ("", self.binding + self.binding.replace("target", "other")):
            self.log.write_text(log)
            with self.assertRaises(ValueError):
                self.inspect()

    def test_readonly_connections(self):
        for path in (self.cache, self.primary):
            with readonly(path) as db, self.assertRaisesRegex(
                sqlite3.OperationalError, "readonly"
            ):
                db.execute("create table probe(x)")

    def test_missing_files_are_not_created(self):
        self.save()
        self.db.close()
        for path in (self.cache, self.primary):
            saved = path.rename(path.with_suffix(".saved"))
            with self.assertRaises(sqlite3.OperationalError):
                self.inspect()
            self.assertFalse(path.exists())
            saved.rename(path)
        self.assertEqual(self.inspect()["completed_turns"], 1)

    def test_cache_lag_and_other_session_completion(self):
        self.db.execute("delete from cache.store_state_records")
        self.attempt(2, "Completed")
        self.attempt(3, "Started")
        self.save()
        with self.assertRaisesRegex(ValueError, "attempts to complete"):
            self.inspect()
        self.attempt(1, "Completed")
        self.assertEqual(self.inspect()["completed_turns"], 1)

    def test_unrelated_rows_do_not_change_result(self):
        self.attempt(2, "Started", "other")
        decoy = dict(self.records[1], attempt_id="other")
        self.transcript(decoy, tree="other")
        self.transcript(decoy, store="entries")
        self.assertEqual(self.check()["completed_turns"], 1)

    def test_missing_primary_record_not_supplied_by_other_tree(self):
        self.save()
        self.db.execute("update entries set tree_id='other' where rowid=1")
        self.db.commit()
        with self.assertRaisesRegex(ValueError, "expected one send, result and terminal"):
            self.inspect()

    def test_unpublished_or_incompatible_projection(self):
        self.save()
        for projection in (
            (0, 0, "turn_attempts"),
            (1, 1, "turn_attempts"),
            (1, 0, "entries"),
        ):
            with self.subTest(projection=projection):
                self.db.execute(
                    "update cache.store_state_namespaces set status=?, projection_version=?, "
                    "store_name=? where namespace_id=1",
                    projection,
                )
                self.db.commit()
                with self.assertRaisesRegex(ValueError, "expected .* durable attempt"):
                    self.inspect()

    def test_two_turns_can_reuse_call_id_and_repeat_terminal_observation(self):
        self.add_turn("BARRIER", "DONE")
        self.transcript(self.records[1])  # Same keyed terminal observed before settlement.
        self.assertEqual(self.check(final=True)["completed_turns"], 2)

    def test_duplicate_or_missing_outbound_fails(self):
        for room in ([], self.room * 2):
            with self.subTest(room=room):
                self.room = room
                with self.assertRaisesRegex(ValueError, "room messages"):
                    self.check()

    def test_provider_tool_arguments_mismatch_fails(self):
        self.trace[1]["tool_calls"][0]["function"]["arguments"] = '{"body":"wrong"}'
        with self.assertRaisesRegex(ValueError, "provider/durable tool calls differ"):
            self.check()

    def test_old_started_projection_does_not_hide_completion(self):
        self.attempt(3, "Started")
        self.attempt(3, "Completed")  # Later cache snapshot.
        self.assertEqual(self.check()["completed_turns"], 1)

    def test_provider_id_mismatch_fails(self):
        self.trace[-1]["response_id"] = "other"
        with self.assertRaisesRegex(ValueError, "provider/durable IDs differ"):
            self.check()

    def test_incomplete_turn_fails(self):
        self.db.execute("delete from cache.store_state_records where namespace_id=1")
        self.db.commit()
        with self.assertRaisesRegex(ValueError, "expected .* durable attempt"):
            self.check()

    def test_disjoint_completed_attempt_fails(self):
        for record in self.records:
            record["attempt_id"] = "unrelated"
        with self.assertRaisesRegex(ValueError, "no matching completed attempt"):
            self.check()

    def test_terminal_request_mismatch_fails(self):
        self.records[1]["request_id"] = "unrelated"
        with self.assertRaisesRegex(ValueError, "no matching completed attempt"):
            self.check()

    def test_swapped_send_final_pair_fails(self):
        self.add_turn("BARRIER", "DONE", call_id="barrier-call")
        # Both final markers and both provider IDs still exist, but on the wrong turns.
        first, second = self.records[1], self.records[4]
        first["message"], second["message"] = second["message"], first["message"]
        with self.assertRaisesRegex(ValueError, "send body does not match terminal"):
            self.check(final=True)

    def test_swapped_tool_results_fail(self):
        self.add_turn("BARRIER", "DONE", call_id="barrier-call")
        first, second = self.records[2], self.records[5]
        first["message"], second["message"] = second["message"], first["message"]
        with self.assertRaisesRegex(
            ValueError, "no matching successful matrix__send result"
        ):
            self.check(final=True)

    def test_wrong_tool_result_position_fails(self):
        self.records[2]["message"]["ToolResult"]["call_index"] = 1
        with self.assertRaisesRegex(
            ValueError, "no matching successful matrix__send result"
        ):
            self.check()

    def test_duplicate_terminal_row_fails(self):
        self.transcript(self.records[1], key="extra-terminal")
        with self.assertRaisesRegex(
            ValueError, "expected one send, result and terminal"
        ):
            self.check()

    def test_conflicting_tool_result_row_fails(self):
        tool = self.records[2]["message"]["ToolResult"]
        failed = dict(
            self.records[2], message={"ToolResult": dict(tool, outcome="Error")}
        )
        for key, error in (
            ("extra-result", "expected one send, result and terminal"),
            (None, "conflicting transcript observations"),
        ):
            with self.subTest(key=key), self.db:
                self.db.execute("delete from entries")
                self.transcript(failed, key=key)
                with self.assertRaisesRegex(ValueError, error):
                    self.check()

    def test_halted_gate_fails(self):
        self.trace.append({"type": "halt"})
        with self.assertRaisesRegex(ValueError, "relay halted"):
            self.check()


class SmokeShellTests(unittest.TestCase):
    def test_barrier_requires_two_turn_evidence(self):
        with tempfile.TemporaryDirectory() as temp:
            script = Path(__file__).with_name("real-smoke.sh")
            shell = r"""set -euo pipefail
WORKSPACE="$1"; MATRIX_E2E_EVIDENCE="$1"; HERE=fixture
PUPPET_TOKEN=puppet; STRANGER_PASSWORD=password; STRANGER_MXID=@stranger:e2e.test
AGENT_MXID=@agent:e2e.test; ROOM_ID=room; MARKER=marker; REPLY_TIMEOUT=10
mx() { printf '%s\n' '{"access_token":"token","event_id":"event","chunk":[]}'; }
uv() { printf '%s\n' "$*" >>"$WORKSPACE/checks"; printf '{}\n'; }
wait_for() { shift 2; "$@"; }
fail() { exit 1; }
source "$2"
"""
            result = subprocess.run(
                ["bash", "-c", shell, "smoke-test", temp, str(script)],
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            checks = (Path(temp) / "checks").read_text().splitlines()
            for check in checks:
                self.assertIn("marker room", check)
            self.assertEqual(
                ["--final" in check for check in checks], [False, True, True]
            )


if __name__ == "__main__":
    unittest.main()
