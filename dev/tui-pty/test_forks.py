#!/usr/bin/env python3
# /// script
# dependencies = ["pyte==0.8.2"]
# ///
"""Completed-turn fork through the real terminal and a loopback-only model."""
import json
import os
from http.server import HTTPServer
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import unittest

sys.dont_write_bytecode = True

from test_interactions import environment, evidence
from test_lifecycle import APPROVAL_LOG, BINARY, FIXTURE, PtyProcess, approval_arms, create_agent, stub


class Forks(unittest.TestCase):
    def test_earlier_reply_survives_reopen_and_does_not_replay(self):
        calls = []
        park = "Suggest two ways to get to the park."
        bus = "When does the bus leave?"
        walk = "Which walking route has shade?"
        private = "PRIVATE-PROVIDER-FORK-SENTINEL"
        result = "PRIVATE-TOOL-OUTPUT-SENTINEL"

        class Handler(stub.Handler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                calls.append(request)
                prompt = [m["content"] for m in request["messages"] if m["role"] == "user" and not m["content"].startswith("## Relevant Memories")][-1]
                if prompt == park and not self._has_tool_result(request["messages"]):
                    self._send({"id": "fork-tool-cm", "object": "chat.completion", "model": "stub",
                                "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
                                    "role": "assistant", "content": None, "reasoning_details": [{"opaque": private}],
                                    "tool_calls": [{"id": "park-count", "type": "function", "function": {
                                        "name": "shell", "arguments": json.dumps({"command": count_command})}}]}}]})
                    return
                self._fixture_reply(content={park: "Take the bus or walk.", bus: "At ten.",
                                             walk: "The path under the oaks.",
                                             "Which stop?": "The north stop."}.get(prompt, "UNEXPECTED MODEL REQUEST"))

        http = HTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=http.serve_forever, daemon=True)
        thread.start()
        out = evidence("completed-turn-fork")
        try:
            with tempfile.TemporaryDirectory(prefix="chaz-fork-pty-") as directory:
                home = Path(directory)
                env = environment(home)
                env["RUST_LOG"] += APPROVAL_LOG
                (home / "bin" / "sh").symlink_to(shutil.which("sh"))
                counter = home / "tool-count"
                count_command = f"printf 'executed\\n' >> {shlex.quote(str(counter))}; printf '%s\\n' {result}"

                def one_execution():
                    self.assertEqual(counter.read_text().splitlines(), ["executed"])

                config = home / "config.yaml"
                config.write_text(f'''execution: executor
state_dir: "{home}/state"
unlock_password: fixture-only
eidetica:
  connection: "sqlite://{home}/fixture.db"
  login:
    username: pty-test
    password: test-password
backends:
  - name: stub
    type: openaicompatible
    api_base: "http://127.0.0.1:{http.server_port}/v1"
    api_key: not-a-real-key
    models:
      - name: stub
        context_window: 16000
default_agents: [chaz]
''')
                subprocess.run([FIXTURE, home / "fixture.db"], env=env, cwd=home,
                               check=True, timeout=20, capture_output=True)
                create_agent(config, env, home, "model=stub tools=shell system_prompt=fixture")
                command = [BINARY, "--config", config]
                process = None

                def open_chat(name, binary=BINARY):
                    p = PtyProcess([binary, *command[1:], "--session", name], env, home)
                    p.resize(120, 36)
                    return p

                try:
                    process = open_chat("outing")
                    process.expect_screen("Ctrl+S settings")
                    previous_arms = approval_arms(home / "state")
                    process.send(park + "\r")
                    process.expect_approval_armed(home / "state", previous_arms)
                    self.assertFalse(counter.exists())
                    process.confirm_approval(home / "state", key="a")
                    process.expect_screen("Take the bus or walk.")
                    # Positive controls: one actual executed tool and preserved
                    # private provider data in the original provider exchange.
                    self.assertEqual(len(calls), 2)
                    tool_results = [m["content"] for m in calls[-1]["messages"] if m["role"] == "tool"]
                    self.assertEqual(len(tool_results), 1)
                    self.assertIn(result, tool_results[0])
                    one_execution()
                    self.assertIn(private, json.dumps(calls[-1]))
                    process.send(bus + "\r")
                    process.expect_screen("At ten.")
                    self.assertEqual(len(calls), 3)
                    one_execution()
                    process.send("/fork\r")
                    process.expect_screen("New chat from quoted dialogue through a reply")
                    process.expect_screen("> Reply 1 of 2")
                    process.send("\r")
                    process.expect_screen("Enter: Fork into new session")
                    process.expect_screen(park)
                    process.expect_screen("Take the bus or walk.")
                    process.send("\x1b")  # Cancel, then repeat with confirmation.
                    process.expect_screen("At ten.")
                    self.assertEqual(len(calls), 3)
                    one_execution()
                    process.send("/fork\r")
                    process.expect_screen("> Reply 1 of 2")
                    process.send("\r")
                    process.expect_screen("Enter: Fork into new session")
                    process.send("\r")
                    process.expect_screen("inherited dialogue (quoted)")
                    self.assertNotIn("At ten.", "\n".join(process.screen.display))
                    process.send("/name walk\r")
                    process.expect_screen("walk")
                    process.send("/parent\r")
                    process.expect_screen("At ten.")
                    self.assertEqual(len(calls), 3)
                    one_execution()
                    process.capture(out / "parent")
                    process.send("\x03")
                    self.assertEqual(process.child.wait(timeout=10), 0)
                    process.close()

                    # Supplement the maintained test with an exact supported
                    # rollback reader when supplied by the caller's gate.
                    if rollback := os.environ.get("CHAZ_FORK_ROLLBACK"):
                        process = open_chat("walk", rollback)
                        process.expect_screen("context summary")
                        process.expect_screen("Take the bus or walk.")
                        process.send("\x03")
                        self.assertEqual(process.child.wait(timeout=10), 0)
                        self.assertEqual(len(calls), 3)
                        one_execution()
                        process.capture(out / "rollback")
                        process.close()
                        print("ROLLBACK READER: opened ordinary inert Summary with no model request")

                    process = open_chat("walk")
                    process.expect_screen("inherited dialogue (quoted)")
                    process.expect_screen("Open parent (Alt+P)")
                    self.assertEqual(len(calls), 3)
                    one_execution()
                    process.send(walk + "\r")
                    process.expect_screen("The path under the oaks.")
                    self.assertEqual(len(calls), 4)
                    child_request = calls[-1]["messages"]
                    text = json.dumps(child_request)
                    self.assertEqual(text.count(park), 1)
                    self.assertEqual(text.count("Take the bus or walk."), 1)
                    for excluded in (private, result, "park-count", bus, "At ten."):
                        self.assertNotIn(excluded, text)
                    self.assertFalse(any(m["role"] == "tool" or m.get("tool_calls") for m in child_request))
                    process.send("/parent\r")
                    process.expect_screen("At ten.")
                    process.send("Which stop?\r")
                    process.expect_screen("The north stop.")
                    self.assertEqual(len(calls), 5)
                    one_execution()
                    self.assertNotIn(walk, json.dumps(calls[-1]))
                    process.send("/join walk\r")
                    process.expect_screen("The path under the oaks.")
                    self.assertNotIn("The north stop.", "\n".join(process.screen.display))
                    process.send("\x03")
                    self.assertEqual(process.child.wait(timeout=10), 0)
                    print("FORK KEYBOARD CONTRACT: 2 initial model calls / 1 executed tool; 0 on fork, reopen or navigation; independent continuations")
                finally:
                    if process is not None:
                        process.capture(out / "final")
                        process.close()
                        (out / "requests.json").write_text(json.dumps(calls, indent=2))
        finally:
            http.shutdown()
            http.server_close()
            thread.join(timeout=5)


if __name__ == "__main__":
    unittest.main()
