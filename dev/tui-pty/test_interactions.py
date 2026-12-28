#!/usr/bin/env python3
# /// script
# dependencies = ["pyte==0.8.2"]
# ///
"""Approval ownership and visible pending-exit decisions on disposable peers."""
import base64
import json
import re
import shutil
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import unicodedata
from wcwidth import wcswidth
from http.server import HTTPServer

sys.dont_write_bytecode = True

from test_lifecycle import APPROVAL_LOG, BINARY, FIXTURE, ROOT, TARGET, PtyProcess, approval_arms, create_agent, stub


def environment(home):
    (home / "bin").mkdir()
    env = {"HOME": str(home), "PATH": str(home / "bin"), "TERM": "xterm-256color",
           "LANG": "C.UTF-8", "RUST_LOG": "warn"}
    if "LD_LIBRARY_PATH" in os.environ:
        env["LD_LIBRARY_PATH"] = os.environ["LD_LIBRARY_PATH"]
    for cli in ["claude", "pi", "codex", "chaz", "gemini"]:
        path = home / "bin" / cli
        path.write_text("#!/bin/sh\necho unexpected-model-CLI >&2\nexit 97\n")
        path.chmod(0o700)
    for name in ["CONFIG", "DATA", "STATE", "CACHE", "RUNTIME"]:
        path = home / name.lower()
        path.mkdir(mode=0o700)
        env[f"XDG_{name}_HOME" if name != "RUNTIME" else "XDG_RUNTIME_DIR"] = str(path)
    return env


def evidence(name):
    return Path(os.environ.get("TUI_EVIDENCE", ROOT / "target/tui-interaction-pty")) / name / str(time.time_ns())


class Interactions(unittest.TestCase):
    def test_copy_command_results_preserves_full_ids_and_source_lines(self):
        out = evidence("command-copy")
        with tempfile.TemporaryDirectory(prefix="chaz-command-copy-pty-") as directory:
            home = Path(directory)
            env = environment(home)
            config = home / "config.yaml"
            config.write_text(f'''execution: executor
state_dir: "{home}/state"
unlock_password: fixture-only
eidetica:
  connection: "sqlite://{home}/fixture.db"
  login:
    username: pty-test
    password: test-password
backends: []
default_agents: [chaz]
''')

            def run(*args):
                return subprocess.run(args, env=env, cwd=home, timeout=30,
                                      check=True, capture_output=True, text=True).stdout

            run(FIXTURE, home / "fixture.db")
            create_agent(config, env, home, "tools= system_prompt=fixture")
            command = [BINARY, "--config", config, "--session", "copy-fixture"]
            process = PtyProcess(command, env, home)
            clipboard = re.compile(rb"\x1b]52;c;([A-Za-z0-9+/=]*)\x07")
            copies = {}
            try:
                process.resize(120, 25)
                process.expect_screen("Ctrl+S settings")
                process.expect_screen("ctx ")
                offset = len(process.raw)
                for verb, last_field in [("/agents", "(bafy"), ("/info", "Errors: 0")]:
                    process.send(verb + "\r")
                    process.expect_screen(last_field)
                    transcript = process.screen.display[1:21]
                    self.assertIn("system:", "\n".join(transcript))
                    self.assertIsNone(clipboard.search(process.raw[offset:]))

                    process.send("/copy\r")
                    deadline = time.monotonic() + 5
                    while not (match := clipboard.search(process.raw[offset:])):
                        self.assertLess(time.monotonic(), deadline, f"no clipboard request for {verb}")
                        process.drain(.05)
                    copies[verb] = base64.b64decode(match[1]).decode()
                    offset = len(process.raw)
                    # OSC 52 can arrive before the completion popup is redrawn away.
                    process.send("draft-check")
                    process.expect_screen("draft-check")
                    self.assertEqual(process.screen.display[1:21], transcript)
                    process.send("\x7f" * len("draft-check"))

                process.send("/clear\r/copy\r")
                process.expect_screen("No command result to copy in this tab")
                self.assertIsNone(clipboard.search(process.raw[offset:]))
                process.send("\x03")
                self.assertEqual(process.child.wait(timeout=5), 0)

                # The non-TUI command gives the unprojected text for the same DBs.
                for verb, copied in copies.items():
                    expected = run(BINARY, "--config", config, "cmd", "--session", "copy-fixture", verb)
                    self.assertEqual(copied, expected.removesuffix("\n"))
            finally:
                process.capture(out)
                (out / "clipboard.json").write_text(json.dumps(copies, indent=2))
                process.close()

    def test_inspect_highlighted_session_without_opening_it(self):
        out = evidence("hub-inspect")
        with tempfile.TemporaryDirectory(prefix="chaz-inspect-pty-") as directory:
            home = Path(directory)
            env = environment(home)
            config = home / "config.yaml"
            config.write_text(f'''execution: executor
state_dir: "{home}/state"
unlock_password: fixture-only
eidetica:
  connection: "sqlite://{home}/fixture.db"
  login:
    username: pty-test
    password: test-password
backends: []
''')
            command = [BINARY, "--config", config]

            def run(*args):
                return subprocess.run(args, env=env, cwd=home, timeout=30,
                                      check=True, capture_output=True, text=True).stdout

            run(FIXTURE, home / "fixture.db")
            run(*command, "cmd", "--session", "planning", "/description Planning context")
            purpose = ("Check the signed manifest before the release window. Compare the checksums "
                       "with the archive, then record any differences before handing off.")
            run(*command, "cmd", "--session", "release", f"/description {purpose}")
            process = PtyProcess([*command, "--session", "planning", "Ship Friday"], env, home)
            out.mkdir(parents=True, exist_ok=True)

            def capture(name):
                (out / f"{name}.txt").write_text("\n".join(line.rstrip() for line in process.screen.display) + "\n")

            try:
                process.resize(80, 24)
                process.expect_screen("ctx ", timeout=10)  # the loading composer also shows the draft
                process.expect_screen("Ship Friday", timeout=5)
                process.send("\x1b[D" * 6)  # cursor before Friday
                process.open_session_hub()
                process.expect_screen("Newest created [o]", timeout=5)
                process.expect_screen('"planning"', timeout=5)
                process.expect_screen('"release"', timeout=5)
                # The launch/creation order should not be part of this check.
                session_rows = [line for line in process.screen.display
                                if '"planning"' in line or '"release"' in line]
                steps = next(i for i, line in enumerate(session_rows, 1) if '"release"' in line)
                process.send("\x1b[B" * steps)
                process.expect_screen('> "release"', timeout=5)
                process.send("o")
                process.expect_screen("Recently updated [o]", timeout=5)
                process.expect_screen('> "release"', timeout=5)
                process.send("o")
                process.expect_screen("Newest created [o]", timeout=5)
                process.expect_screen('> "release"', timeout=5)
                capture("highlighted-80x24")
                process.send("i")
                process.expect_screen("Inspect session: release", timeout=5)
                process.expect_screen("Check the signed manifest", timeout=5)
                process.expect_screen("Model pin", timeout=5)
                capture("inspection-80x24")

                process.send("n\r")  # Neither New nor Open reaches the hub.
                process.resize(40, 8)
                process.expect_screen("Esc back to sessions · ↑↓ read", timeout=5)
                process.expect_screen("Inspect session: release", timeout=5)
                process.send("\x1b[6~")  # Page Down brings the end of the metadata into view.
                process.expect_screen("Model pin", timeout=5)
                process.expect_screen("before handing off.", timeout=5)
                capture("inspection-40x8")
                process.send("\x1b")
                process.expect_screen('> "release"', timeout=5)
                capture("selection-restored-40x8")
                process.send("\x1b")
                process.expect_screen("Ship Friday", timeout=5)
                process.send("X")
                process.expect_screen("Ship XFriday", timeout=5)
                capture("draft-restored-40x8")
                process.open_session_hub("\x0b")  # Ctrl+K in the narrow pane
                process.expect_screen("> + New session", timeout=5)
                process.send("i")
                process.expect_screen("Select a saved session to inspect", timeout=5)
                process.send("\x03")
                self.assertEqual(process.child.wait(timeout=5), 0)
            finally:
                process.capture(out)
                process.close()

    def test_context_help_round_trip_keeps_draft_cursor_and_model_scope(self):
        calls = []

        class Handler(stub.Handler):
            def do_POST(self):
                request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                calls.append([m.get("content") for m in request["messages"] if m["role"] == "user"])
                self._fixture_reply(content="TRANSPORT-PROBE-OK")

        http = HTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=http.serve_forever, daemon=True)
        thread.start()
        process = None
        out = evidence("context-help")
        try:
            with tempfile.TemporaryDirectory(prefix="chaz-help-pty-") as directory:
                home = Path(directory)
                env = environment(home)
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
      - name: base
      - name: fast
default_agents: [writer, reviewer]
''')
                def run(*args):
                    result = subprocess.run(args, env=env, cwd=home, timeout=30,
                                            capture_output=True, text=True)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    return result.stdout

                run(FIXTURE, home / "fixture.db")
                command = [BINARY, "--config", config]
                for agent in ["writer", "reviewer"]:
                    run(*command, "cmd", f"/agent new {agent} model=stub/base tools= system_prompt=fixture")
                session_cmd = [*command, "cmd", "--session", "planning"]
                run(*session_cmd, "/model stub/base")
                self.assertNotIn("not currently attached", run(*session_cmd, "/model reviewer stub/fast"))

                process = PtyProcess([*command, "--session", "planning"], env, home)
                process.resize(80, 24)
                process.expect_screen("F1 Help", timeout=10)
                process.send("Ship Friday" + "\x1b[D" * 6)
                process.expect_screen("Ship Friday", timeout=8)
                process.send("\x1bOP")  # F1 (xterm)
                process.expect_screen("[Keys here]", timeout=5)
                process.send("\t\x07\x1b[B")  # Ctrl+G cannot open Jobs behind Help
                process.expect_screen("> Open Session Settings", timeout=5)
                def capture(name):
                    out.mkdir(parents=True, exist_ok=True)
                    (out / f"{name}.txt").write_text("\n".join(line.rstrip() for line in process.screen.display) + "\n")

                capture("chat-actions-80x24")
                process.send("\r")
                process.expect_screen("Session Settings", timeout=5)
                process.send("3\x1b[C\x1b[B")  # Models, focus List, select writer
                process.expect_screen("> writer", timeout=5)
                rows = process.screen.display
                pin = next(line for line in rows if "Session pin" in line and "stub/base" in line)
                inherited = next(line for line in rows if "> writer" in line)
                override = next(line for line in rows if "reviewer" in line)
                self.assertEqual(pin.index("stub/base"), inherited.index("Uses session pin"))
                self.assertEqual(pin.index("stub/base"), override.index("stub/fast"))
                capture("models-80x24")

                process.resize(40, 8)
                process.expect_screen("LIST", timeout=5)
                process.send("\x1bOP")
                process.expect_screen("Models / List · Keys here", timeout=5)
                capture("settings-help-40x8")
                process.send("\x1b")
                process.expect_screen("> writer", timeout=5)
                process.expect_screen("LIST", timeout=5)
                capture("models-restored-40x8")
                process.send("\x1b")
                process.expect_screen("Ship Friday", timeout=5)
                process.send("X")
                process.expect_screen("Ship XFriday", timeout=5)
                self.assertEqual(calls, [])
                capture("draft-restored-40x8")

                # Positive control: replace the draft without submitting it,
                # then send only a separate probe to prove the stub observes turns.
                process.resize(80, 24)
                process.send("\x1b[F" + "\x7f" * len("Ship XFriday") + "transport probe\r")
                process.expect_screen("TRANSPORT-PROBE-OK", timeout=10)
                self.assertEqual(len(calls), 1)
                self.assertIn("transport probe", calls[0])
                self.assertFalse(any(text and "Ship" in text for text in calls[0]))
                process.send("\x03")
                self.assertEqual(process.child.wait(timeout=5), 0)
        finally:
            if process:
                process.capture(out)
                process.close()
            http.shutdown()
            http.server_close()
            thread.join(timeout=5)

    def test_conversation_selection_copies_source_text(self):
        self.selection_case(False)

    @unittest.skipUnless(shutil.which("tmux"), "tmux is not installed")
    def test_conversation_selection_reaches_tmux_clipboard(self):
        self.selection_case(True)

    def selection_case(self, multiplexed):
        ordinary = "Selection ordinary café 界 e\u0301."
        screen_ordinary = unicodedata.normalize("NFC", ordinary)
        code = 'fn main() {\n    println!("hello");\n}'
        table_text = "table café 界 e\u0301 END"
        reply = (ordinary + "\n\n```rust\n" + code + "\n```\n\n"
                 + "| Name |\n| --- |\n| **" + table_text + "** |\n\n"
                 + "  \n".join(f"history filler {i:02}" for i in range(35)))

        class Handler(stub.Handler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                self.rfile.read(int(self.headers["Content-Length"]))
                self._fixture_reply(content=reply)

        http = HTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=http.serve_forever, daemon=True)
        thread.start()
        process = None
        socket = None
        out = evidence("selection-tmux" if multiplexed else "selection-direct")
        try:
            with tempfile.TemporaryDirectory(prefix="chaz-selection-pty-") as directory:
                home = Path(directory)
                env = environment(home)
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
default_agents: [chaz]
''')
                subprocess.run([FIXTURE, home / "fixture.db"], env=env, cwd=home,
                               check=True, timeout=20, capture_output=True)
                create_agent(config, env, home, "model=stub tools= system_prompt=fixture")
                command = [BINARY, "--config", config, "--session", "selection"]
                if multiplexed:
                    socket_dir = Path(os.environ.get("TUI_TMUX_SOCKET_DIR", "/tmp/chaz-tmux-sockets"))
                    socket_dir.mkdir(parents=True, exist_ok=True)
                    socket = socket_dir / ("chaz-copy-" + str(time.time_ns()) + ".sock")
                    tmux = shutil.which("tmux")
                    command = [tmux, "-S", socket, "-f", "/dev/null", "new-session",
                               "-s", "selection", *command]
                    # Set clipboard/mouse before the app starts; no shared server
                    # or user configuration is changed by this disposable check.
                    tmux_config = home / "tmux.conf"
                    tmux_config.write_text("set -s set-clipboard on\nset -g mouse on\n"
                                           "set -as terminal-features ',xterm-256color:clipboard'\n")
                    command[command.index("/dev/null")] = tmux_config
                    print(f"Monitor: tmux -S {socket} attach -t selection", file=sys.stderr)
                process = PtyProcess(command, env, home)
                if multiplexed:
                    # pyte 0.8.2 rejects DEC's private status-query keyword;
                    # tmux sends it during attach, before Chaz renders anything.
                    process.screen.report_device_status = lambda *_args, **_kwargs: None
                    process.stream.attach(process.screen)
                process.resize(80, 24)
                process.expect_screen("Ctrl+S settings")
                process.send("show fixture\r")
                process.expect_screen("history filler 34")
                # The reply's beginning and code really are off-screen first.
                self.assertNotIn(screen_ordinary, "\n".join(process.screen.display))
                for _ in range(20):
                    process.send("\x1b[<64;40;10M")
                    process.drain(0.05)
                    if screen_ordinary in "\n".join(process.screen.display):
                        break
                process.expect_screen(screen_ordinary)

                def position(fragment):
                    for row, line in enumerate(process.screen.display):
                        column = line.find(fragment)
                        if column >= 0:
                            return wcswidth(line[:column]) + 1, row + 1
                    self.fail(f"missing selectable fragment {fragment!r}")

                results = []
                def drag(start, end, expected):
                    offset = len(process.raw)
                    def background():
                        return process.screen.buffer[start[1] - 1][start[0] - 1].bg

                    unselected = background()
                    process.send(f"\x1b[<0;{start[0]};{start[1]}M")
                    process.send(f"\x1b[<32;{end[0]};{end[1]}M")
                    # The configured palette determines the highlight. Observe
                    # it during the drag, before release clears the selection.
                    deadline = time.monotonic() + 5
                    while background() == unselected and time.monotonic() < deadline:
                        process.drain(0.05)
                    self.assertNotEqual(background(), unselected)
                    process.send(f"\x1b[<0;{end[0]};{end[1]}m")
                    deadline = time.monotonic() + 5
                    clipboard = None
                    while time.monotonic() < deadline:
                        process.drain(0.05)
                        if multiplexed:
                            result = subprocess.run([tmux, "-S", socket, "save-buffer", "-"],
                                                    capture_output=True, timeout=2)
                            if result.returncode == 0:
                                clipboard = result.stdout.decode()
                        else:
                            matches = re.findall(rb"\x1b]52;c;([A-Za-z0-9+/=]*)\x07",
                                                 process.raw[offset:])
                            if matches:
                                clipboard = base64.b64decode(matches[-1]).decode()
                        if clipboard == expected:
                            break
                    self.assertEqual(clipboard, expected)
                    results.append({"expected": expected, "clipboard": clipboard,
                                    "clipboard_kind": "tmux paste buffer" if multiplexed else "OSC 52 decoded request"})

                start = position("Selection ordinary")
                end = (79, start[1])  # padding reaches the source line end
                drag(start, end, ordinary)
                # Code is earlier history too, and its source indentation must
                # survive without Chaz's margin, label, fences or borders.
                start = position("fn main() {")
                end = position("}")
                drag(start, end, code)
                start = position("table café")
                end = position("END")
                drag(start, (end[0] + 2, end[1]), table_text)
                out.mkdir(parents=True, exist_ok=True)
                (out / "clipboard.json").write_text(json.dumps(results, ensure_ascii=False, indent=2))
                process.capture(out)
                process.send("\x03")
                deadline = time.monotonic() + 5
                while process.child.poll() is None and time.monotonic() < deadline:
                    process.drain(0.05)
                self.assertEqual(process.child.poll(), 0)
        except BaseException:
            if process:
                process.capture(out)
            raise
        finally:
            if process:
                process.close()
            if socket:
                subprocess.run([shutil.which("tmux"), "-S", socket, "kill-server"],
                               capture_output=True, timeout=5)
            http.shutdown()
            http.server_close()
            thread.join(timeout=5)

    def test_join_keeps_real_approval_prompts_and_explicit_decisions(self):
        self.approval_reopen_case(False)

    def test_discarded_join_keeps_real_approval_prompts_and_explicit_decisions(self):
        self.approval_reopen_case(True)

    def approval_reopen_case(self, stale):
        calls = []

        class Handler(stub.Handler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                calls.append(body)
                if self._has_tool_result(body["messages"]):
                    self._fixture_reply(content="APPROVAL-FINAL-" + str(len(calls)))
                else:
                    self.assert_shell(body)
                    self._fixture_reply(name="shell", arguments={"command": "echo MUST-NOT-EXECUTE"},
                                        call_id="approval-" + str(len(calls)))

            @staticmethod
            def assert_shell(body):
                assert any(t["function"]["name"] == "shell" for t in body["tools"])

        http = HTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=http.serve_forever, daemon=True)
        thread.start()
        process = None
        out = evidence("stale-join-approval" if stale else "join-approval")
        try:
            with tempfile.TemporaryDirectory(prefix="chaz-approval-pty-") as directory:
                home = Path(directory)
                env = environment(home)
                env["RUST_LOG"] += APPROVAL_LOG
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
default_agents: [chaz]
security:
  tool_policies:
    shell:
      approval: always
''')
                subprocess.run([FIXTURE, home / "fixture.db"], env=env, cwd=home, check=True,
                               timeout=20, capture_output=True)
                create_agent(config, env, home, "model=stub tools=shell system_prompt=fixture")
                process = PtyProcess([BINARY, "--config", config, "--session", "approval"], env, home)
                try:
                    process.resize(120, 40)
                    process.expect_screen("Ctrl+S settings")
                    for turn in range(2):
                        if turn:
                            if stale:
                                os.kill(process.child.pid, signal.SIGSTOP)
                                process.send("/join approval\r\x13")
                                os.kill(process.child.pid, signal.SIGCONT)
                                process.expect_screen("Session Settings")
                            else:
                                process.send("/join approval\r")
                            deadline = time.monotonic() + 1
                            while time.monotonic() < deadline:
                                process.drain(0.05)
                            if stale:
                                process.send("\x1b")
                                process.expect_screen("Ctrl+S settings")
                        previous_arms = approval_arms(home / "state")
                        process.send(f"approval-turn-{turn}\r")
                        process.expect_approval_armed(home / "state", previous_arms, timeout=15)
                        self.assertEqual(len(calls), 2 * turn + 1,
                                         "tool was decided without a user decision")
                        if turn == 0 and not stale:
                            process.send("\x07")  # Hide the live approval in Jobs.
                            process.expect_screen("Tasks")
                            # Return to Chat, then deliver more stale denials than
                            # one frame can dispatch (64 actions). A draw-only
                            # fence would arm while some of these n's remain queued.
                            # The hub is a FIFO witness after the whole burst,
                            # not a sleep or a screen already in view.
                            process.send_while_stopped("\x07" + "n" * 256 + "/sessions\r")
                            process.expect_screen("+ New session")
                            self.assertEqual(len(calls), 1, "buffered n denied the tool")
                            previous_arms = approval_arms(home / "state")
                            process.send("\x1b")  # Fresh return to Chat.
                            process.expect_approval_armed(home / "state", previous_arms)
                            self.assertEqual(len(calls), 1, "buffered n decided the tool")
                        process.capture(out / f"prompt-{turn}")
                        process.send("n")  # Every real gated request has an explicit denial.
                        process.expect_screen(f"APPROVAL-FINAL-{2 * turn + 2}")
                        result = next(m for m in reversed(calls[-1]["messages"]) if m.get("role") == "tool")
                        self.assertIn("denied", str(result).lower())
                        self.assertNotIn("MUST-NOT-EXECUTE\n", str(result))
                    self.assertEqual(len(calls), 4)
                    process.send("\x03")
                    self.assertEqual(process.child.wait(timeout=15), 0)
                    print(f"JOIN APPROVAL CONTRACT: PASS; stale={stale}, both real prompts precede explicit denials")
                finally:
                    process.drain(0.1)
                    process.capture(out / "final")
                    (out / "requests.json").write_text(json.dumps(calls, indent=2))
                    process.close()
        finally:
            http.shutdown()
            http.server_close()
            thread.join(timeout=5)

    def test_pending_exit_visible_over_settings_and_model_edits(self):
        for mode in ["inline", "picker", "model"]:
            with self.subTest(mode=mode), tempfile.TemporaryDirectory(prefix="chaz-quit-pty-") as directory:
                home = Path(directory)
                env = environment(home)
                config = home / "config.yaml"
                config.write_text(f'''execution: client
state_dir: {home}/state
eidetica:
  connection: unix://{home}/service.sock
  login:
    username: pty-service
    password: test-password
''')
                owner = subprocess.Popen([TARGET / "debug/examples/tui_service_fixture", home / "service.sock"],
                                         env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                         stderr=subprocess.PIPE, text=True)
                process = None
                out = evidence("pending-exit-" + mode)
                try:
                    self.assertTrue(select.select([owner.stdout], [], [], 15)[0])
                    self.assertTrue(owner.stdout.readline().startswith("READY"))
                    process = PtyProcess([BINARY, "--config", config, "--session", "service-fixture"], env, home)
                    process.resize(120, 40)
                    process.expect_screen("SERVICE-CACHED-STATUS")
                    owner.send_signal(signal.SIGSTOP)
                    process.send("accepted-held-write\r")
                    process.expect_screen("action(s) pending")
                    if mode == "inline":
                        process.open_session_hub()
                        process.expect_screen("Sessions")
                        process.send("s")
                        process.expect_screen("Peer Settings")
                        process.send("\x1b[B\x1b[Ba")
                        process.expect_screen("add default agent")
                    elif mode == "picker":
                        process.send("\x13")
                        process.expect_screen("Session Settings")
                        process.send("\x1b[Ba")
                        process.expect_screen("add agent")
                    else:
                        process.send("/models\r")
                        process.expect_screen("Session Settings")
                        process.send("\r")
                        process.expect_screen("filter")
                    process.send("retained-edit-draft")
                    process.expect_screen("retained-edit-draft")
                    process.send("\x03")
                    process.expect_screen("Quit again", timeout=1)
                    self.assertIsNone(process.child.poll(), "first quit abandoned accepted work")
                    self.assertIn("retained-edit-draft", "\n".join(process.screen.display))
                    self.assertNotIn(b"\x1b[?1049l", process.raw)
                    process.capture(out / "first-quit")
                    process.send("\x03")
                    process.expect("Exited with unfinished/unconfirmed actions", timeout=3)
                    process.drain(0.1)
                    self.assertIn(b"accepted-held-write", process.raw)
                    self.assertEqual(bytes(process.raw).count(b"\x1b[?1049l"), 1)
                    owner.send_signal(signal.SIGCONT)
                    self.assertEqual(process.child.wait(timeout=15), 0)
                    print(f"PENDING EDIT EXIT CONTRACT: PASS; {mode} warning/draft/explicit second quit")
                finally:
                    if process:
                        process.drain(0.1)
                        process.capture(out / "final")
                        process.close()
                    if owner.poll() is None:
                        owner.send_signal(signal.SIGCONT)
                        owner.stdin.write("quit\n")
                        owner.stdin.flush()
                        try:
                            owner.wait(timeout=10)
                        except subprocess.TimeoutExpired:
                            owner.kill()
                            owner.wait(timeout=5)
                    owner.stdin.close()
                    owner.stdout.close()
                    owner.stderr.close()


if __name__ == "__main__":
    unittest.main(verbosity=2)
