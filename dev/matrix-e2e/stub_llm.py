#!/usr/bin/env python3
"""A minimal OpenAI-compatible endpoint that explicitly requests Matrix sends.

The Matrix end-to-end test exercises transport: a message enters over Matrix,
crosses into a session database, syncs to the agent peer, and a model-called Matrix send travels back the same way. A real model would add an API key, a network dependency, a
per-run cost, and non-determinism to a test that asserts on none of that.

Tool calls are canned. Finals after an explicit send remain local;
ordinary Matrix-origin finals without an explicit send are room replies.

To cover the ReAct loop, the stub branches on the request body:

- The current user asks for twelve native tool rounds → validates matched
  calculate call/result pairs and native definitions, then returns a distinct
  final only after twelve real results.
- The request carries a ``role: tool`` result → returns the fixed reply text.
- A user message asks for a tool call → calls ``compact``, then explicitly
  sends a distinct Matrix reply before returning a local-only final.
- Most initial turns → call ``matrix__send`` with the fixed marker.
- The ordinary-final test → return text only, for automatic Matrix delivery.

Every request logs the user messages it was given, and the tool-result branch
logs "detected tool result". Between them the harness can assert that the ReAct
cycle completed, and that a message it expected to be dropped never became a
turn.

Usage: stub_llm.py <port> <reply-text>
"""

import json
import re
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

# The phrase that asks for a tool call. Branching on the request content rather
# than on a request counter keeps the tool call attached to the turn that asked
# for it: a counter hands it to whichever turn arrives first, which is the
# cold-boot turn, and leaves the ReAct case asserting on a log line written
# minutes earlier.
#
# Only the latest actual user message triggers a tool call; otherwise an
# earlier ReAct prompt in the same room's context would trigger every turn.
TOOL_CALL_TRIGGER = "react test"
MULTI_ROUND_TRIGGER = "native tools twelve rounds"
MULTI_ROUND_SUFFIX = " twelve-round-complete"


def calculate_call(round_number):
    return {
        "id": f"call_stub_calculate_{round_number}",
        "type": "function",
        "function": {
            "name": "calculate",
            "arguments": json.dumps({"expression": f"{round_number} + 100"}),
        },
    }


def multi_round_response(request, reply):
    """Validate this turn's call/result prefix before advancing one round."""
    # Memory recall adds a synthetic user message after the actual prompt,
    # just as in the compact/send scenario's _react_requested check.
    messages = [
        msg
        for msg in request.get("messages", [])
        if not (
            msg.get("role") == "user"
            and isinstance(msg.get("content"), str)
            and msg["content"].startswith("## Relevant Memories")
        )
    ]
    user_index = next(
        (
            i
            for i in range(len(messages) - 1, -1, -1)
            if messages[i].get("role") == "user"
        ),
        None,
    )
    if user_index is None or MULTI_ROUND_TRIGGER not in Handler._user_text(
        [messages[user_index]]
    ):
        return None

    # Historical results cannot advance this scenario. Each round uses distinct
    # arguments so the runtime's repeated-call detector remains meaningful.
    turn = messages[user_index + 1 :]
    completed = 0
    while turn:
        round_number = completed + 1
        call_id = f"call_stub_calculate_{round_number}"
        call = calculate_call(round_number)
        if len(turn) < 2 or turn[0].get("tool_calls") != [call]:
            raise ValueError(f"round {round_number}: missing or mismatched call")
        result = turn[1]
        if (
            result.get("role") != "tool"
            or result.get("tool_call_id") != call_id
            or result.get("content")
            != (f'<tool_output tool="calculate">\n{round_number + 100}\n</tool_output>')
        ):
            raise ValueError(
                f"round {round_number}: missing or incorrect calculate result"
            )
        completed += 1
        turn = turn[2:]

    if completed > 12:
        raise ValueError("more than twelve tool rounds")
    if not any(
        tool.get("function", {}).get("name") == "calculate"
        for tool in request.get("tools", [])
    ):
        raise ValueError(
            f"after round {completed}: native calculate definition withdrawn"
        )
    sys.stderr.write(
        f"stub_llm: twelve-round: validated {completed} results; calculate offered\n"
    )
    if completed == 12:
        return {"role": "assistant", "content": reply + MULTI_ROUND_SUFFIX}
    round_number = completed + 1
    return {
        "role": "assistant",
        "content": None,
        "tool_calls": [calculate_call(round_number)],
    }
RELEASE_DELAYED = threading.Event()


class Handler(BaseHTTPRequestHandler):
    def _send(self, payload, status=200):
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    @staticmethod
    def _has_tool_result(messages):
        """Only a tool result after the latest real user input belongs to this turn."""
        latest = max((index for index, msg in enumerate(messages)
                      if isinstance(msg, dict) and msg.get("role") == "user"
                      and isinstance(msg.get("content"), str)
                      and not msg["content"].startswith("## Relevant Memories")), default=-1)
        return any(isinstance(msg, dict) and msg.get("role") == "tool"
                   for msg in messages[latest + 1:])

    @staticmethod
    def _user_text(messages):
        """Return every ``role: user`` entry's text, joined on one line."""
        parts = []
        for msg in messages:
            if not isinstance(msg, dict) or msg.get("role") != "user":
                continue
            content = msg.get("content")
            if isinstance(content, str):
                parts.append(content)
            elif isinstance(content, list):
                parts.extend(
                    part.get("text", "") for part in content if isinstance(part, dict)
                )
        return " | ".join(parts).replace("\n", " ")

    @staticmethod
    def _react_requested(messages):
        for msg in reversed(messages):
            if not isinstance(msg, dict) or msg.get("role") != "user":
                continue
            content = msg.get("content")
            if not isinstance(content, str) or content.startswith("## Relevant Memories"):
                continue
            return TOOL_CALL_TRIGGER in content
        return False

    def _fixture_reply(self, *, content=None, name=None, arguments=None, call_id=None):
        message = {"role": "assistant", "content": content}
        if name:
            message["tool_calls"] = [{
                "id": call_id, "type": "function", "function": {
                    "name": name, "arguments": json.dumps(arguments),
                },
            }]
        self._send({
            "id": "chatcmpl-e2e", "object": "chat.completion", "created": 0,
            "model": "stub", "choices": [{"index": 0, "message": message,
                "finish_reason": "tool_calls" if name else "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
        })

    def _history_fixture(self, messages, tools, mode):
        if "matrix__history" not in tools:
            raise ValueError("exact direct history tool not advertised")
        results = {msg.get("tool_call_id"): msg["content"] for msg in messages
                   if msg.get("role") == "tool"}
        prefix = '<tool_output tool="matrix__history">\n'

        def page(call_id):
            content = results[call_id]
            if not content.startswith(prefix) or not content.endswith("\n</tool_output>"):
                raise ValueError("history result lost its native wrapping")
            return json.loads(content[len(prefix):-len("\n</tool_output>")])

        if mode == "cancel":
            if results:
                raise ValueError("cancelled history reached the model")
            self._fixture_reply(name="matrix__history", call_id="matrix-cancel", arguments={})
        elif mode == "timeout":
            if "matrix-timeout" not in results:
                self._fixture_reply(name="matrix__history", call_id="matrix-timeout", arguments={})
            else:
                timed_out = page("matrix-timeout")
                if (timed_out["status"] != "unavailable" or "messages" in timed_out
                        or "deadline expired" not in timed_out["reason"]):
                    raise ValueError(f"daemon did not report original deadline: {timed_out}")
                self._fixture_reply(content="matrix history fixture timeout ok")
        elif mode == "boundary":
            if "matrix-unknown-cursor" in results:
                unavailable = page("matrix-unknown-cursor")
                if unavailable["status"] != "unavailable" or "messages" in unavailable:
                    raise ValueError("unknown cursor was reported as an empty page")
                self._fixture_reply(content="matrix history fixture controls ok")
            elif "matrix-clear" in results:
                closed = page("matrix-clear")
                if closed != {"status": "complete", "messages": []}:
                    raise ValueError(f"search crossed a clear marker: {closed}")
                self._fixture_reply(name="matrix__history", call_id="matrix-unknown-cursor",
                                    arguments={"cursor": "not-issued"})
            else:
                self._fixture_reply(name="matrix__history", call_id="matrix-clear",
                                    arguments={"limit": 12, "query": "fixture-history-needle"})
        elif "matrix-read" in results:
            bodies = {row["body"] for row in page("matrix-read")["messages"]}
            if bodies != {"fixture-history-newer-neighbor", "fixture-history-needle"}:
                raise ValueError("not the surroundings of the later-page match")
            self._fixture_reply(content="matrix history fixture ok")
        elif "matrix-search-2" in results:
            found = page("matrix-search-2")
            if not any(row["matched"] and row["body"] == "fixture-history-needle"
                       for row in found["messages"]):
                raise ValueError("later-page match was not returned")
            self._fixture_reply(name="matrix__history", call_id="matrix-read",
                                arguments={"limit": 2, "cursor": page("matrix-search-1")["cursor"]})
        elif "matrix-search-1" in results:
            first = page("matrix-search-1")
            if first["status"] != "truncated" or first["messages"]:
                raise ValueError(f"first page must truncate without the later match: {first}")
            self._fixture_reply(name="matrix__history", call_id="matrix-search-2",
                                arguments={"limit": 2, "query": "fixture-history-needle",
                                           "cursor": first["cursor"]})
        else:
            self._fixture_reply(name="matrix__history", call_id="matrix-search-1",
                                arguments={"limit": 2, "query": "fixture-history-needle"})

    def _schedule_fixture(self, messages, tools):
        # The scheduler prepends private System input. Historical user prompts
        # and tool results are not a new schedule invocation or ReAct result.
        task = messages[0].get("content") if messages and isinstance(messages[0], dict) \
            and messages[0].get("role") == "system" else None
        for mode in ("send", "silent"):
            if task != f"{self.server.reply}-scheduled-{mode}":
                continue
            call_id = f"scheduled-{mode}-send"
            current_result = messages[-1].get("role") == "tool" \
                and messages[-1].get("tool_call_id") == call_id
            if mode == "send" and not current_result:
                if "matrix__send" not in tools:
                    self._send({"error": "scheduled matrix__send unavailable"}, status=400)
                    return True
                sys.stderr.write("stub_llm: scheduled explicit matrix__send\n")
                self._fixture_reply(name="matrix__send", call_id=call_id,
                                    arguments={"body": f"{self.server.reply}-scheduled-post"})
            else:
                sys.stderr.write(f"stub_llm: scheduled {mode} local final\n")
                self._fixture_reply(content=f"{self.server.reply}-scheduled-{mode}-final")
            return True

        latest_user = next((msg.get("content", "") for msg in reversed(messages)
                            if isinstance(msg, dict) and msg.get("role") == "user"
                            and isinstance(msg.get("content"), str)
                            and not msg["content"].startswith("## Relevant Memories")), "")
        for mode in ("send", "silent"):
            if f"create pinned schedule {mode}" not in latest_user:
                continue
            call_id = f"create-schedule-{mode}"
            if messages[-1].get("role") == "tool" \
                    and messages[-1].get("tool_call_id") == call_id:
                if "Added schedule" not in str(messages[-1].get("content")):
                    self._send({"error": "schedule fixture creation failed"}, status=400)
                    return True
                self._fixture_reply(content=f"{self.server.reply}-schedule-{mode}-created")
            else:
                if "schedule_add" not in tools:
                    self._send({"error": "schedule_add unavailable"}, status=400)
                    return True
                self._fixture_reply(name="schedule_add", call_id=call_id, arguments={
                    "id": f"e2ee-{mode}", "interval_seconds": 5, "target": "pinned",
                    "max_fires": 1, "task": f"{self.server.reply}-scheduled-{mode}",
                })
            return True
        return False

    def do_GET(self):
        if self.path == "/release-delayed":
            RELEASE_DELAYED.set()
            self._send({"released": True})
            return
        # Some clients probe the model list before their first completion.
        if self.path.rstrip("/").endswith("/models"):
            self._send(
                {
                    "object": "list",
                    "data": [{"id": "stub", "object": "model", "owned_by": "e2e"}],
                }
            )
        else:
            self._send({"error": "not found"}, status=404)

    def do_POST(self):
        length = int(self.headers.get("Content-Length", 0))
        body = self.rfile.read(length)

        # Only chat completions are served. Answering every path would make any
        # other POST the daemon learns to send — an embedding request, say —
        # arrive as a chat completion and land in the request log, where the
        # harness counts model turns.
        if not self.path.rstrip("/").endswith("/chat/completions"):
            self._send({"error": "not found"}, status=404)
            return

        request = {}
        try:
            request = json.loads(body)
            messages = request.get("messages", [])
        except (json.JSONDecodeError, TypeError, AttributeError):
            request = {}
            messages = []

        # Match strict OpenAI-compatible providers, including DeepSeek: dotted
        # internal tool names must not appear as wire function names.
        tools = [tool.get("function", {}).get("name") for tool in request.get("tools", [])]
        if any(not isinstance(name, str) or not re.fullmatch(r"[a-zA-Z0-9_-]+", name)
               for name in tools):
            self._send({"error": "invalid wire tool name"}, status=400)
            return

        has_tool_result = self._has_tool_result(messages)
        user_text = self._user_text(messages)

        # One line per request, carrying what the turn was given. Every reply
        # this stub sends is the same string, so the room cannot show which
        # turn produced which reply — a case that needs to know asserts here.
        sys.stderr.write("stub_llm: request: " + user_text + "\n")
        if not has_tool_result:
            sys.stderr.write("stub_llm: turn: " + user_text + "\n")

        for kind in ("ordinary", "managed"):
            if f"post-clear-{kind}-probe" in user_text:
                if f"pre-clear-{kind}-sentinel" in json.dumps(messages):
                    self._send({"error": "pre-clear context reached the fresh session"}, status=400)
                else:
                    self._fixture_reply(content=f"{self.server.reply} clear-{kind}")
                return

        latest_user_index = max((i for i, msg in enumerate(messages) if msg.get("role") == "user"
                                 and isinstance(msg.get("content"), str)
                                 and not msg["content"].startswith("## Relevant Memories")), default=-1)
        latest_history = messages[latest_user_index].get("content", "") if latest_user_index >= 0 else ""
        if "matrix history fixture " in latest_history:
            try:
                if "fixture rotated" in latest_history:
                    if "matrix__history" in tools or "matrix history fixture search" in user_text:
                        raise ValueError("fresh session inherited the old fixed root")
                    self._fixture_reply(content="matrix history fixture rotation ok")
                else:
                    mode = next((m for m in ("boundary", "cancel", "timeout") if f"fixture {m}" in latest_history), "search")
                    self._history_fixture(messages[latest_user_index + 1:], tools, mode)
            except (KeyError, TypeError, ValueError) as error:
                sys.stderr.write(f"stub_llm: matrix history fixture rejected: {error}\n")
                self._send({"error": str(error)}, status=400)
            return

        if "delayed thread response" in user_text and not RELEASE_DELAYED.is_set():
            sys.stderr.write("stub_llm: delaying thread response\n")
            if not RELEASE_DELAYED.wait(60):
                self._send({"error": "delay fixture not released"}, status=500)
                return
            sys.stderr.write("stub_llm: released thread response\n")
        approval = "approval thread" in user_text

        # Date markers belong to the conversation, never the mutable system
        # prefix. They are derived by the host from stored entry timestamps.
        dates = [match.group(1) for msg in messages
                 if isinstance(msg, dict) and msg.get("role") == "user"
                 and isinstance(msg.get("content"), str)
                 and (match := re.fullmatch(r"current_date: (\d{4}-\d{2}-\d{2})\ntimezone: UTC", msg["content"]))]
        incoming = False
        for msg in messages:
            if isinstance(msg, dict) and msg.get("role") == "user":
                try:
                    envelope = json.loads(msg.get("content", ""))
                except (ValueError, TypeError):
                    continue
                if isinstance(envelope, dict) and envelope.get("kind") in ("transport_message", "matrix_message"):
                    incoming = True
        if incoming:
            if not dates or any("current_date:" in msg.get("content", "")
                                for msg in messages if isinstance(msg, dict) and msg.get("role") == "system"):
                self._send({"error": "missing timeline date or mutable system date"}, status=400)
                return
            sys.stderr.write(f"stub_llm: timeline current_date verified: {dates[-1]} timezone: UTC\n")

        # Snapshot probes return ordinary finals so the harness can compare
        # the exact user-visible report with one subsequent model request.
        probe = next((msg.get("content", "") for msg in reversed(messages)
                      if isinstance(msg, dict) and msg.get("role") == "user"
                      and any(marker in str(msg.get("content", ""))
                              for marker in ("context-probe-once", "context-probe-after"))), "")
        if probe:
            marker = "context-probe-after" if "context-probe-after" in probe else "context-probe-once"
            tails = [msg["content"] for msg in messages if isinstance(msg, dict)
                     and isinstance(msg.get("content"), str)
                     and msg["content"].startswith("[/context diagnostic snapshot")]
            sys.stderr.write("stub_llm: context probe: " + json.dumps({"marker": marker, "tails": tails}) + "\n")
            self._fixture_reply(content=self.server.reply + " " + marker)
            return

        latest_user = next((msg.get("content") for msg in reversed(messages)
                            if isinstance(msg, dict) and msg.get("role") == "user"
                            and isinstance(msg.get("content"), str)
                            and not msg["content"].startswith("## Relevant Memories")), "")
        feedback_probe = re.search(r"\bfeedback-probe-([a-z]+)\b", latest_user)
        if feedback_probe:
            marker = feedback_probe[0]
            sys.stderr.write("stub_llm: feedback request: " + json.dumps({
                "marker": marker, "messages": messages,
            }) + "\n")
            self._fixture_reply(content=self.server.reply + " " + marker)
            return
        image_barrier = re.search(r"image barrier (missing|mismatch|stale)", latest_user)
        if image_barrier:
            self._fixture_reply(content=f"{self.server.reply}-image-barrier-{image_barrier.group(1)}")
            return
        image = re.search(r"matrix png fixture (good|missing|mismatch|stale)", latest_user)
        if image:
            mode = image.group(1)
            call_id = f"png-{mode}"
            if messages[-1].get("role") == "tool" and messages[-1].get("tool_call_id") == call_id:
                if "Matrix image queued" not in str(messages[-1].get("content")):
                    self._send({"error": "fixture image tool did not queue"}, status=400)
                    return
                sys.stderr.write(f"stub_llm: queued image {mode}\n")
                self._fixture_reply(content=f"{self.server.reply}-image-{mode}-local-final")
            elif "matrix__generate_image" in tools:
                self._fixture_reply(name="matrix__generate_image", call_id=call_id, arguments={"prompt": mode})
            else:
                self._send({"error": "fixture image tool unavailable"}, status=400)
            return
        if "beta after daemon restart" in latest_user:
            if "thread beta opener" not in user_text or "thread alpha opener" in user_text:
                self._send({"error": "wrong thread history after daemon restart"}, status=400)
                return
            self._fixture_reply(content=self.server.reply + " beta-restart-ok")
            return
        if "workspace chat ping" in latest_user:
            if not has_tool_result and "matrix__room_info" in tools:
                self._fixture_reply(name="matrix__room_info", arguments={}, call_id="workspace-room-info")
                return
            result = messages[-1]
            prefix = '<tool_output tool="matrix__room_info">\n'
            content = result.get("content", "")
            if (result.get("role") == "tool" and result.get("tool_call_id") == "workspace-room-info"
                    and content.startswith(prefix) and content.endswith("\n</tool_output>")):
                info = json.loads(content.removeprefix(prefix).removesuffix("\n</tool_output>"))
                room = info.get("observed_room") or {}
                if (room.get("name") == "Bike repair"
                        and room.get("workspace_mode") == "workspace_chat"
                        and room.get("join_rule") == "invite"
                        and room.get("history_visibility") == "joined"
                        and room.get("encrypted") is True
                        and info["thread_mode"] is None and info["actual_audience"] is None
                        and info["actions"]["default_final_queues_room_reply"] is True
                        and info["actions"]["matrix__send_can_queue_room_post"] is True
                        and info["actions"]["no_reply"] is True):
                    self._fixture_reply(content=self.server.reply + " room-info-verified")
                    return
            self._send({"error": "workspace room-info result missing or incorrect"}, status=400)
            return
        if "Rename this chat to Storm commute" in latest_user:
            if not has_tool_result and "matrix__rename" in tools:
                self._fixture_reply(name="matrix__rename", call_id="workspace-rename",
                                    arguments={"title": "Storm commute"})
                return
            result = messages[-1]
            content = result.get("content", "")
            prefix = '<tool_output tool="matrix__rename">\n'
            if (result.get("role") == "tool" and result.get("tool_call_id") == "workspace-rename"
                    and content.startswith(prefix) and content.endswith("\n</tool_output>")):
                lines = content.removeprefix(prefix).removesuffix("\n</tool_output>").splitlines()
                if (len(lines) == 2 and lines[0].startswith("No title has changed.")
                        and re.fullmatch(r"!chaz chat confirm-rename [\w-]+ Storm commute", lines[1])):
                    sys.stderr.write("stub_llm: workspace rename confirmation: " + lines[1] + "\n")
                    self._fixture_reply(content=lines[1])
                    return
            self._send({"error": "workspace rename proposal result missing or incorrect"}, status=400)
            return
        if "workspace rename continuity ping" in latest_user:
            if "Rename this chat to Storm commute" not in user_text:
                self._send({"error": "rename lost the conversation history"}, status=400)
                return
            self._fixture_reply(content=self.server.reply + " rename-continuity")
            return
        if "workspace approval probe" in latest_user:
            if has_tool_result:
                result = messages[-1]
                if (result.get("role") != "tool"
                        or result.get("tool_call_id") != "workspace-approval"
                        or "Tool execution denied by user" not in str(result.get("content", ""))):
                    self._send({"error": "workspace approval not denied by its own chat"}, status=400)
                    return
                sys.stderr.write("stub_llm: workspace approval denied\n")
                self._fixture_reply(content=self.server.reply + " workspace-approval-denied")
            elif "shell" not in tools:
                self._send({"error": "workspace approval shell tool unavailable"}, status=400)
            else:
                self._fixture_reply(name="shell", call_id="workspace-approval",
                                    arguments={"command": "printf workspace-approval-must-be-denied"})
            return
        try:
            multi_round = multi_round_response(request, self.server.reply)
        except ValueError as error:
            sys.stderr.write(f"stub_llm: twelve-round: FAIL: {error}\n")
            # Only disposable fixture traffic reaches this stub. Preserve the
            # rejected request, not merely the symptom, before harness cleanup.
            sys.stderr.write("stub_llm: twelve-round: rejected request: " + json.dumps(request) + "\n")
            self._send({"error": str(error)}, status=400)
            return
        if multi_round is not None:
            self._fixture_reply(
                content=multi_round.get("content"),
                name="calculate" if "tool_calls" in multi_round else None,
                arguments=json.loads(multi_round["tool_calls"][0]["function"]["arguments"])
                    if "tool_calls" in multi_round else None,
                call_id=multi_round["tool_calls"][0]["id"] if "tool_calls" in multi_round else None,
            )
            return
        if self._schedule_fixture(messages, tools):
            return
        if "participation after restart" in latest_user:
            if not any('"kind":"matrix_reply"' in str(msg.get("content", ""))
                       for msg in messages if isinstance(msg, dict)):
                self._send({"error": "auto-posted final was not framed as a Matrix reply"}, status=400)
                return
        if "participation local-only test" in latest_user:
            system_text = " ".join(msg.get("content", "") for msg in messages
                                   if isinstance(msg, dict) and msg.get("role") == "system")
            if ("call no_reply({}) as the sole terminal action" not in system_text
                    or "a normal final is posted to that room" not in system_text):
                self._send({"error": "Matrix reply/silence guidance missing"}, status=400)
                return
            if "no_reply" not in tools or "matrix__send" not in tools:
                self._send({"error": "Matrix send or silence action unavailable"}, status=400)
                return
            sys.stderr.write("stub_llm: participation terminal no_reply\n")
            self._send({
                "id": "chatcmpl-e2e", "object": "chat.completion", "created": 0,
                "model": "stub", "choices": [{"index": 0, "message": {
                    "role": "assistant", "content": None, "tool_calls": [{
                        "id": "no-reply-e2e", "type": "function", "function": {
                            "name": "no_reply", "arguments": "{}",
                        },
                    }]}, "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
            })
        elif "participation auto-final test" in latest_user:
            if "no_reply" not in tools:
                self._send({"error": "no_reply unavailable on Matrix-origin turn"}, status=400)
                return
            sys.stderr.write("stub_llm: participation ordinary final reply\n")
            self._send({
                "id": "chatcmpl-e2e", "object": "chat.completion", "created": 0,
                "model": "stub", "choices": [{"index": 0, "message": {
                    "role": "assistant", "content": self.server.reply}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
            })
        elif has_tool_result:
            if self._react_requested(messages):
                result = messages[-1]
                if (result.get("role") == "tool"
                        and result.get("tool_call_id") == "call_stub_compact_1"
                        and str(result.get("content", "")).startswith(
                            '<tool_output tool="compact">\nContext compacted. Summary written')):
                    sys.stderr.write("stub_llm: compact: matched current result\n")
                    if "matrix__send" not in tools:
                        self._send({"error": "matrix__send unavailable after compact"}, status=400)
                        return
                    self._fixture_reply(name="matrix__send", call_id="call_stub_react_send",
                                        arguments={"body": self.server.reply + " react-send"})
                elif (result.get("role") == "tool"
                        and result.get("tool_call_id") == "call_stub_react_send"
                        and str(result.get("content", "")).startswith(
                            '<tool_output tool="matrix__send">\nMatrix send queued (')):
                    sys.stderr.write("stub_llm: ReAct: explicit send completed, returning local final\n")
                    self._fixture_reply(content=self.server.reply + " react-local-final")
                else:
                    self._send({"error": "current ReAct tool result missing or unsuccessful"}, status=400)
                return
            sys.stderr.write(
                "stub_llm: detected tool result in request, returning local final\n"
            )
            self._send(
                {
                    "id": "chatcmpl-e2e",
                    "object": "chat.completion",
                    "created": 0,
                    "model": "stub",
                    "choices": [
                        {
                            "index": 0,
                            "message": {"role": "assistant", "content": self.server.reply},
                            "finish_reason": "stop",
                        }
                    ],
                    "usage": {
                        "prompt_tokens": 1,
                        "completion_tokens": 1,
                        "total_tokens": 2,
                    },
                }
            )
        elif self._react_requested(messages) or approval:
            sys.stderr.write("stub_llm: returning a tool call\n")
            self._send(
                {
                    "id": "chatcmpl-e2e",
                    "object": "chat.completion",
                    "created": 0,
                    "model": "stub",
                    "choices": [
                        {
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": None,
                                "tool_calls": [
                                    {
                                        "id": "call_stub_compact_1",
                                        "type": "function",
                                        "function": {
                                            "name": "calculate" if approval else "compact",
                                            "arguments": '{"expression":"6 * 7"}' if approval else '{"summary":"stub tool call"}',
                                        },
                                    }
                                ],
                            },
                            "finish_reason": "tool_calls",
                        }
                    ],
                    "usage": {
                        "prompt_tokens": 1,
                        "completion_tokens": 1,
                        "total_tokens": 2,
                    },
                }
            )
        elif "local final test" in latest_user:
            self._send({
                "id": "chatcmpl-e2e", "object": "chat.completion", "created": 0,
                "model": "stub", "choices": [{"index": 0, "message": {
                    "role": "assistant", "content": self.server.reply}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
            })
        else:
            if not self.server.matrix_sends:
                self._fixture_reply(content=self.server.reply)
                return
            if "matrix__send" not in tools:
                self._send({"error": "matrix__send unavailable"}, status=400)
                return
            sys.stderr.write("stub_llm: explicit matrix__send call\n")
            self._send({
                "id": "chatcmpl-e2e", "object": "chat.completion", "created": 0,
                "model": "stub", "choices": [{"index": 0, "message": {
                    "role": "assistant", "content": None, "tool_calls": [{
                        "id": "matrix-e2e", "type": "function", "function": {
                            "name": "matrix__send", "arguments": json.dumps({"body": self.server.reply}),
                        },
                    }]}, "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
            })

    def log_message(self, fmt, *args):
        # Server logs go to the harness's log file, not the test's stderr.
        sys.stderr.write("stub_llm: " + (fmt % args) + "\n")


if __name__ == "__main__":
    server = ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), Handler)
    server.reply = sys.argv[2]
    server.matrix_sends = True
    server.serve_forever()
