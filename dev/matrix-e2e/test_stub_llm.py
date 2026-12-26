"""Contract checks for the deterministic Matrix stub (no model calls)."""

import copy
import io
import json
import sys
import unittest
from contextlib import redirect_stderr
from types import SimpleNamespace
from unittest.mock import patch

sys.dont_write_bytecode = True
with patch.object(sys, "argv", ["stub_llm.py", "0", "reply"]):
    import stub_llm


def handle(messages, tools=None):
    if tools is None:
        tools = [{"type": "function", "function": {"name": "matrix__send"}}]
    handler = object.__new__(stub_llm.Handler)
    body = json.dumps({"messages": messages, "tools": tools}).encode()
    handler.headers = {"Content-Length": str(len(body))}
    handler.rfile = io.BytesIO(body)
    handler.path = "/v1/chat/completions"
    handler.server = SimpleNamespace(reply="reply", matrix_sends=True)
    responses = []
    handler._send = lambda payload, status=200: responses.append((payload, status))
    log = io.StringIO()
    with redirect_stderr(log):
        handler.do_POST()
    return responses[0], log.getvalue()


class DmReplyTests(unittest.TestCase):
    def test_recovery_and_restart_sends_use_only_the_current_matrix_input(self):
        prompts = [
            ("existing session after copied state", "reply dm-copied-state"),
            ("second turn", "reply dm-before-bridge-restart"),
            ("third turn after bridge restart", "reply dm-after-bridge-restart"),
            ("fourth turn after daemon restart", "reply dm-after-daemon-restart"),
            ("unrelated turn quoting fourth turn after daemon restart", "reply"),
        ]
        messages = [{"role": "user", "content": "current_date: 2026-01-01\ntimezone: UTC"}]
        for prompt, expected in prompts:
            with self.subTest(prompt=prompt):
                messages.append({"role": "user", "content": json.dumps({
                    "kind": "transport_message", "transport": "matrix", "body": prompt,
                })})
                request = messages + [{"role": "user", "content": "## Relevant Memories\nNone."}]
                (response, status), _ = handle(request)
                self.assertEqual(status, 200)
                choice = response["choices"][0]
                self.assertEqual(choice["finish_reason"], "tool_calls")
                send = choice["message"]
                self.assertIsNone(send["content"])
                call, = send["tool_calls"]
                self.assertEqual(call["function"]["name"], "matrix__send")
                self.assertEqual(json.loads(call["function"]["arguments"]), {"body": expected})

                (response, status), _ = handle(request + [send, {
                    "role": "tool", "tool_call_id": call["id"],
                    "content": '<tool_output tool="matrix__send">\nMatrix send queued (fixture-id)\n</tool_output>',
                }])
                self.assertEqual(status, 200)
                choice = response["choices"][0]
                self.assertEqual(choice["finish_reason"], "stop")
                self.assertEqual(choice["message"]["content"], "reply")


class MultiRoundTests(unittest.TestCase):
    def request(self):
        return {
            "messages": [
                {"role": "user", "content": "old turn"},
                {"role": "tool", "tool_call_id": "old", "content": "old result"},
                {"role": "user", "content": stub_llm.MULTI_ROUND_TRIGGER},
                {"role": "user", "content": "## Relevant Memories\nNo memories found."},
            ],
            "tools": [{"type": "function", "function": {"name": "calculate"}}],
        }

    def advance(self, request, round_number):
        call = stub_llm.multi_round_response(request, "reply")
        self.assertEqual(
            call["tool_calls"][0]["id"], f"call_stub_calculate_{round_number}"
        )
        request["messages"].extend(
            [
                call,
                {
                    "role": "tool",
                    "tool_call_id": f"call_stub_calculate_{round_number}",
                    "content": f'<tool_output tool="calculate">\n{round_number + 100}\n</tool_output>',
                },
            ]
        )

    def test_twelve_rounds_ignore_history_and_finish_only_after_real_results(self):
        request = self.request()
        for round_number in range(1, 13):
            self.advance(request, round_number)
        self.assertEqual(
            stub_llm.multi_round_response(request, "reply"),
            {
                "role": "assistant",
                "content": "reply" + stub_llm.MULTI_ROUND_SUFFIX,
            },
        )
        request["messages"].append({"role": "user", "content": "next unrelated turn"})
        self.assertIsNone(stub_llm.multi_round_response(request, "reply"))

    def test_missing_wrong_or_denied_results_do_not_advance(self):
        request = self.request()
        self.advance(request, 1)
        for field, value in [
            ("tool_call_id", "old"),
            ("content", "denied"),
            ("role", "assistant"),
        ]:
            with self.subTest(field=field):
                broken = copy.deepcopy(request)
                broken["messages"][-1][field] = value
                with self.assertRaises(ValueError):
                    stub_llm.multi_round_response(broken, "reply")
        request["messages"].pop()
        with self.assertRaises(ValueError):
            stub_llm.multi_round_response(request, "reply")

    def test_mismatched_call_does_not_advance(self):
        request = self.request()
        self.advance(request, 1)
        request["messages"][-2]["tool_calls"][0]["function"]["arguments"] = "{}"
        with self.assertRaises(ValueError):
            stub_llm.multi_round_response(request, "reply")

    def test_compact_barrier_rejects_history_and_denied_current_result(self):
        result = {"role": "tool", "tool_call_id": "call_stub_compact_1",
                  "content": '<tool_output tool="compact">\nContext compacted. Summary written'}
        messages = [result, {"role": "user", "content": "react test"}]
        (response, status), log = handle(messages)
        self.assertEqual(status, 200)
        self.assertEqual(response["choices"][0]["message"]["tool_calls"][0]["id"],
                         "call_stub_compact_1")
        self.assertNotIn("compact: matched current result", log)
        (response, status), log = handle(messages + [dict(result, content="denied")])
        self.assertEqual(status, 400)
        self.assertNotIn("compact: matched current result", log)
        (response, status), log = handle(messages + [result])
        self.assertEqual(status, 200)
        send = response["choices"][0]["message"]
        self.assertIsNone(send["content"])
        self.assertEqual(send["tool_calls"][0], {
            "id": "call_stub_react_send", "type": "function", "function": {
                "name": "matrix__send", "arguments": json.dumps({"body": "reply react-send"}),
            },
        })
        self.assertIn("compact: matched current result", log)
        (_, status), _ = handle(messages + [result], tools=[])
        self.assertEqual(status, 400)

        sent = {"role": "tool", "tool_call_id": "call_stub_react_send",
                "content": '<tool_output tool="matrix__send">\nMatrix send queued (fixture-id); a separate bridge confirms delivery.\n</tool_output>'}
        for rejected in [dict(sent, content="denied"), dict(sent, tool_call_id="old")]:
            with self.subTest(result=rejected):
                (_, status), log = handle(messages + [result, send, rejected])
                self.assertEqual(status, 400)
                self.assertNotIn("explicit send completed", log)
        (response, status), log = handle(messages + [result, send, sent])
        self.assertEqual(status, 200)
        self.assertEqual(response["choices"][0]["message"]["content"], "reply react-local-final")
        self.assertIn("explicit send completed, returning local final", log)

    def test_tools_withdrawn_after_ten_results_is_not_success(self):
        request = self.request()
        for round_number in range(1, 11):
            self.advance(request, round_number)
        request["tools"] = []
        with self.assertRaisesRegex(ValueError, "definition withdrawn"):
            stub_llm.multi_round_response(request, "reply")


if __name__ == "__main__":
    unittest.main()
