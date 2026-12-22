#!/usr/bin/env python3
# /// script
# dependencies = ["pyte==0.8.2"]
# ///
"""Linux PTY regression of the built TUI; disposable owners and stub models."""

import codecs
import pyte
from wcwidth import wcwidth
import errno
import fcntl
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import pty
import queue
import re
import select
import signal
import shutil
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import unittest
from http.server import HTTPServer

ROOT = Path(__file__).resolve().parents[2]
TARGET = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")).resolve()
BINARY = Path(os.environ.get("TUI_BINARY", TARGET / "debug/chaz"))
FIXTURE = TARGET / "debug/examples/tui_fixture"
spec = importlib.util.spec_from_file_location(
    "stub_llm", ROOT / "dev/matrix-e2e/stub_llm.py"
)
stub = importlib.util.module_from_spec(spec)
sys.dont_write_bytecode = True
spec.loader.exec_module(stub)
CSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
APPROVAL_LOG = ",chaz::bridge::tui::bridge_impl=debug"


def approval_arms(state):
    return sum(path.read_bytes().count(b"TUI approval input armed")
               for path in state.glob("chaz-tui*.log"))


def create_agent(config, env, home, overrides):
    """Create the fixture agent through administration, never a model turn.

    Agents live in Agent DBs; root config only names them in default_agents.
    """
    subprocess.run([BINARY, "--config", config, "cmd", "/agent new chaz " + overrides],
                   env=env, cwd=home, check=True, timeout=30, capture_output=True)


class PtyScreen(pyte.Screen):
    @property
    def display(self):
        # A terminal clears a wide glyph's continuation when its lead is
        # overwritten. pyte 0.8.2 leaves an empty orphan, then indexes data[0]
        # in display. Repair only those orphans; valid wide-cell stubs stay.
        for row in self.buffer.values():
            for x, cell in list(row.items()):
                if cell.data == "" and (x == 0 or not row[x - 1].data
                                        or wcwidth(row[x - 1].data[0]) != 2):
                    row[x] = cell._replace(data=" ")
        return super().display


class PtyProcess:
    def __init__(self, command, env, cwd):
        self.raw = bytearray()
        self.checkpoints = []
        self.command = [str(arg) for arg in command]
        self.master, self.slave = pty.openpty()
        self.screen = PtyScreen(40, 16)
        self.stream = pyte.Stream(self.screen)
        self.decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self.resize(40, 16)
        # A fresh session must acquire the slave as its controlling terminal:
        # crossterm reads /dev/tty, not merely the redirected stdin.
        wrapper = (
            "import fcntl,termios,os,sys; "
            "fcntl.ioctl(0,termios.TIOCSCTTY,0); "
            "os.execv(sys.argv[1],sys.argv[1:])"
        )
        try:
            self.child = subprocess.Popen(
                [sys.executable, "-c", wrapper, *self.command],
                stdin=self.slave, stdout=self.slave, stderr=self.slave,
                env=env, cwd=cwd, start_new_session=True,
            )
        except BaseException:
            os.close(self.master)
            os.close(self.slave)
            raise

    def resize(self, columns, rows):
        # The kernel delivers SIGWINCH to the foreground process group; a
        # second, explicit signal could arrive after the redraw being awaited.
        self.screen.resize(lines=rows, columns=columns)
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, columns, 0, 0))
        self.checkpoints.append({"resize": [columns, rows], "time": time.monotonic()})

    def send(self, text):
        os.write(self.master, text.encode("utf-8"))

    def open_session_hub(self, chord="\x10"):
        self.send(chord)
        self.expect_screen("Command palette")
        self.send("\r")  # Default action outside the hub: Switch session.

    def send_while_stopped(self, text):
        pid = self.child.pid
        os.kill(pid, signal.SIGSTOP)
        try:
            deadline = time.monotonic() + 3
            while os.waitid(os.P_PID, pid, os.WSTOPPED | os.WNOHANG) is None:
                if self.child.poll() is not None or time.monotonic() >= deadline:
                    raise AssertionError("child did not stop before queuing PTY input")
                time.sleep(0.01)
            data = text.encode("utf-8")
            if os.write(self.master, data) != len(data):
                raise AssertionError("short write while queuing PTY input")
        finally:
            if self.child.poll() is None:
                os.kill(pid, signal.SIGCONT)

    def drain(self, timeout):
        if self.master is None:
            return
        if select.select([self.master], [], [], timeout)[0]:
            try:
                chunk = os.read(self.master, 65536)
                self.raw.extend(chunk)
                self.stream.feed(self.decoder.decode(chunk))
            except OSError as error:
                if error.errno != errno.EIO:
                    raise

    def expect(self, text, timeout=20, offset=0):
        deadline = time.monotonic() + timeout
        while True:
            self.drain(min(0.05, max(0, deadline - time.monotonic())))
            if text.encode() in CSI.sub(b"", bytes(self.raw[offset:])):
                self.checkpoints.append({"seen": text, "time": time.monotonic()})
                return
            if self.child.poll() is not None:
                raise AssertionError(f"child exited {self.child.returncode} before {text!r}")
            if time.monotonic() >= deadline:
                raise AssertionError(f"deadline waiting for {text!r}")

    def expect_screen(self, text, timeout=20):
        self.expect_screen_match(re.compile(re.escape(text)), timeout)

    def expect_screen_match(self, pattern, timeout=20):
        deadline = time.monotonic() + timeout
        while True:
            self.drain(min(0.05, max(0, deadline - time.monotonic())))
            screen = "\n".join(self.screen.display)
            if match := pattern.search(screen):
                self.checkpoints.append({"screen_seen": match[0], "time": time.monotonic()})
                return match
            if self.child.poll() is not None:
                raise AssertionError(f"child exited {self.child.returncode} before screen matched {pattern.pattern!r}")
            if time.monotonic() >= deadline:
                raise AssertionError(f"deadline waiting for screen to match {pattern.pattern!r}:\n{screen}")

    def request(self, received, timeout=20):
        # Keep reading the PTY so failure artifacts show what the TUI drew.
        deadline = time.monotonic() + timeout
        while True:
            try:
                return received.get_nowait()
            except queue.Empty:
                pass
            if time.monotonic() >= deadline:
                raise AssertionError("deadline waiting for a stub request")
            self.drain(min(0.05, max(0, deadline - time.monotonic())))

    def expect_approval_armed(self, state, previous, timeout=10):
        # A visible frame is not the reader's acknowledgement that the terminal
        # input queue drained. Wait for both before exercising a fresh decision.
        self.expect_screen("[y]", timeout=timeout)
        self.wait_for_approval_arm(state, previous, timeout)

    def wait_for_approval_arm(self, state, previous, timeout):
        deadline = time.monotonic() + timeout
        while approval_arms(state) <= previous:
            if self.child.poll() is not None or time.monotonic() >= deadline:
                raise AssertionError("visible approval did not arm input")
            self.drain(0.05)

    def confirm_approval(self, state, key="y"):
        label = {"y": "Approve", "a": "Approve all"}[key]
        previous = approval_arms(state)
        self.send(key)
        challenge = self.expect_screen_match(re.compile(rf"{label}: type ([0-9]{{4}})\b"), timeout=10)
        self.wait_for_approval_arm(state, previous, timeout=10)
        # A marked paste must not act as a denial or contaminate the code.
        self.send("\x1b[200~n\x1b[201~" + challenge[1])

    def close(self):
        if self.master is None:
            return  # Already closed and reaped.
        try:
            if self.child.poll() is None:
                try:
                    os.killpg(self.child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass  # It exited between poll() and killpg(); still reap below.
            self.child.wait(timeout=5)
        finally:
            os.close(self.master)
            os.close(self.slave)
            self.master = self.slave = None
        # wait() must have reaped, not just sent a signal.
        try:
            os.waitpid(self.child.pid, os.WNOHANG)
        except ChildProcessError:
            return
        raise AssertionError("child was not reaped")

    def capture(self, directory):
        # Evidence failure must not replace the original assertion/traceback.
        try:
            directory.mkdir(parents=True, exist_ok=True)
            (directory / "pty.raw").write_bytes(self.raw)
            (directory / "screen.txt").write_text("\n".join(self.screen.display))
            (directory / "checkpoints.json").write_text(json.dumps({
                "command": self.command,
                "binary_sha256": hashlib.sha256(Path(self.command[0]).read_bytes()).hexdigest(),
                "pid": self.child.pid,
                "returncode": self.child.poll(),
                "checkpoints": self.checkpoints,
            }, indent=2))
            print(f"PTY artifacts: {directory}", file=sys.stderr)
        except Exception as error:
            print(f"artifact capture failed: {error}", file=sys.stderr)


class Lifecycle(unittest.TestCase):
    def test_negative_controls(self):
        screen = PtyScreen(8, 2)
        stream = pyte.Stream(screen)
        stream.feed("界")
        self.assertEqual(screen.display[0], "界      ")
        stream.feed("\x1b[1Gx")
        self.assertEqual(screen.display[0], "x       ")
        for code, reason in [("pass", "child exited"), ("import time; time.sleep(60)", "deadline")]:
            with self.subTest(reason=reason), tempfile.TemporaryDirectory() as directory:
                process = PtyProcess([sys.executable, "-c", code], {}, directory)
                try:
                    with self.assertRaisesRegex(AssertionError, reason):
                        try:
                            process.expect("absent-marker", timeout=0.3)
                        except AssertionError:
                            evidence = Path(directory) / "evidence"
                            process.capture(evidence)
                            self.assertTrue((evidence / "pty.raw").exists())
                            # A file cannot be an artifact directory. Even this
                            # write failure must preserve the missing-text error.
                            process.capture(evidence / "pty.raw")
                            raise
                finally:
                    process.close()
                self.assertIsNotNone(process.child.returncode)

    def test_tui_lifecycle(self):
        received = queue.Queue()
        requests = []
        gates = {name: threading.Event() for name in [
            "pty-stop-escape", "pty-stop-command", "pty-quit-busy",
        ]}

        class Handler(stub.Handler):
            def setup(self):
                super().setup()
                self.connection.settimeout(5)

            @staticmethod
            def _user_text(messages):
                text = stub.Handler._user_text(messages)
                requests.append(messages)
                received.put(messages)
                return text

            def _schedule_fixture(self, messages, tools):
                latest = next((m.get("content") for m in reversed(messages)
                               if m.get("role") == "user"
                               and isinstance(m.get("content"), str)
                               and not m["content"].startswith("## Relevant Memories")), "")
                if latest in gates:
                    # Keep the request blocked until the TUI has settled stop.
                    # The bounded wait also makes failed tests clean up safely.
                    gates[latest].wait(timeout=20)
                    try:
                        self._fixture_reply(content="forbidden-late-reply")
                    except (BrokenPipeError, ConnectionResetError):
                        pass  # The stopped model request has been dropped.
                    return True
                if latest in ("pty-stop-approval", "pty-stop-shell"):
                    if self._has_tool_result(messages):
                        self._fixture_reply(content="forbidden-shell-reply")
                    else:
                        self._fixture_reply(name="shell", call_id=latest,
                                            arguments={"command": self.server.shell_command})
                    return True
                return super()._schedule_fixture(messages, tools)

            def log_message(self, *_args):
                pass

        server = HTTPServer(("127.0.0.1", 0), Handler)
        server.timeout = 2
        server.reply = "pty-first-ok"
        server.matrix_sends = False  # Local TUI turns have no Matrix attachment.
        port = server.server_port
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        process = None
        with tempfile.TemporaryDirectory(prefix="chaz-pty-") as directory:
            home = Path(directory)
            # Deliberately do not inherit provider keys, proxy variables or user paths.
            env = {"PATH": str(home / "bin"), "HOME": directory, "TERM": "xterm-256color",
                   "LANG": "C.UTF-8", "RUST_LOG": "info" + APPROVAL_LOG}
            for name in ["CONFIG", "DATA", "STATE", "CACHE", "RUNTIME"]:
                path = home / name.lower()
                path.mkdir(mode=0o700)
                env[f"XDG_{name}_HOME" if name != "RUNTIME" else "XDG_RUNTIME_DIR"] = str(path)
            (home / "bin").mkdir()
            # Only these native programs can run the canned shell fixture.
            for cli in ["sh", "sleep"]:
                (home / "bin" / cli).symlink_to(shutil.which(cli))
            ready, leaked = home / "shell-ready", home / "shell-leaked"
            server.shell_command = f"echo ready > '{ready}'; (sleep 2; echo leaked > '{leaked}') & wait"
            for cli in ["claude", "pi", "codex", "chaz", "gemini"]:
                path = home / "bin" / cli
                path.write_text("#!/bin/sh\necho 'unexpected model CLI' >&2\nexit 97\n")
                path.chmod(0o700)
            # Preserve only the build shell's loader search path on NixOS.
            if "LD_LIBRARY_PATH" in os.environ:
                env["LD_LIBRARY_PATH"] = os.environ["LD_LIBRARY_PATH"]
            config = home / "config.yaml"
            config.write_text(f'''execution: executor
state_dir: "{home}/state"
unlock_password: pty-fixture-only
eidetica:
  connection: "sqlite://{home}/fixture.db"
  login:
    username: pty-test
    password: test-password
backends:
  - name: stub
    type: openaicompatible
    api_base: "http://127.0.0.1:{port}/v1"
    api_key: not-a-real-key
    models:
      - name: stub
default_agents: [chaz]
''')
            def sessions():
                # One-shot catalog read between TUI runs; never a model turn.
                out = subprocess.run([BINARY, "--config", config, "cmd", "/sessions"], env=env,
                                     cwd=home, check=True, timeout=30, capture_output=True,
                                     text=True).stdout
                return [] if out.strip() == "No sessions found." else out.splitlines()

            def launch(*args):
                nonlocal process
                process = PtyProcess([BINARY, "--config", config, *args], env, home)
                return process

            def quit_cleanly(partial_paste=False):
                if partial_paste:
                    self.assertIn(b"\x1b[?2004h", process.raw, "bracketed paste was not enabled")
                    # The quit key and the start of an unfinished paste reach
                    # the production reader together. Never send the terminator:
                    # restoration cannot depend on the parser completing it.
                    process.send_while_stopped("\x03\x1b[200~unfinished")
                    deadline = time.monotonic() + 3
                    while True:
                        flags = termios.tcgetattr(process.slave)[3]
                        if (b"\x1b[?1049l" in process.raw and b"\x1b[?2004l" in process.raw
                                and flags & termios.ICANON and flags & termios.ECHO):
                            break
                        self.assertLess(time.monotonic(), deadline,
                                        "incomplete paste blocked terminal restoration")
                        process.drain(0.05)
                else:
                    process.send("\x03")
                self.assertEqual(process.child.wait(timeout=10), 0)
                process.drain(0.1)
                self.assertIn(b"\x1b[?1049l", process.raw, "alternate screen was not restored")
                self.assertEqual(termios.tcgetattr(process.slave)[3] & (termios.ICANON | termios.ECHO),
                                 termios.ICANON | termios.ECHO, "raw mode was not restored")
                if partial_paste:
                    self.assertEqual(process.raw.count(b"\x1b[?1049l"), 1)
                process.close()

            def drain_requests():
                while not received.empty():
                    received.get_nowait()

            def assert_no_request(seconds=1.5):
                # A prefilled prompt is never sent on its own.
                time.sleep(seconds)
                self.assertTrue(received.empty(), "a prefilled prompt reached the model")

            try:
                subprocess.run([FIXTURE, home / "fixture.db"], env=env, cwd=home,
                               check=True, timeout=20, capture_output=True)
                create_agent(config, env, home, "model=stub system_prompt=fixture")
                thread.start()
                # An ordinary launch on an empty install shows a usable hub and
                # creates nothing.
                launch()
                process.expect("New session")
                # Only changed cells redraw, so match the tail that replaces "Loading".
                process.expect("yet — select")
                offset = len(process.raw)
                process.send("\x13")  # Ctrl+S: Peer Settings with no conversation.
                process.expect("Peer Settings", offset=offset)
                offset = len(process.raw)
                process.send("\x13\x1b")  # Repeating Ctrl+S must preserve the hub caller.
                process.expect("New session", offset=offset)
                quit_cleanly()
                self.assertEqual(sessions(), [])

                launch()
                process.expect("New session")
                # The first hub frame now precedes connection/build readiness.
                process.expect("yet — select")
                process.send("n")
                # New opens a conversation immediately: its tab bar and composer.
                process.expect("Ctrl+P palette")
                process.expect(" > ")
                prompt = "pty-café-界-e\u0301"
                process.send("\x1b[200~" + prompt + "\x1b[201~")
                process.expect("pty-café")
                offset = len(process.raw)
                process.send("\x13")  # Ctrl+S: Session Settings, not Peer Settings.
                process.expect("Session Settings", offset=offset)
                offset = len(process.raw)
                process.send("\x13\x1b")
                process.expect("pty-café", offset=offset)

                # Two conversation views: real legacy control bytes must cycle
                # in both directions, wrap, and retain each unsent draft.
                # Queue Ctrl+P and Enter together; Enter must select the
                # default hub action, not be dropped or submit the draft.
                for attempt in range(4):
                    if attempt:
                        process.send("\x1b")
                        process.expect_screen("pty-café")
                    process.send_while_stopped("\x10\r")
                    process.expect_screen("+ New session")
                assert_no_request()
                offset = len(process.raw)
                process.send("n")
                process.expect(" > ", offset=offset)
                other = "ABCDEFGHIJKLMNO"
                process.send(other + "X\x7f")  # DEL still edits; it is not Ctrl+H.
                process.expect(other)
                # The loading composer also accepts typing, but tab navigation
                # starts only after its real destination is ready.
                process.expect_screen("ctx ")
                for shortcut, draft in [("\x08", "pty-café"), ("\x0c", other),
                                        ("\x0c", "pty-café"), ("\x08", other)]:
                    offset = len(process.raw)
                    process.send(shortcut)  # Ctrl+H / Ctrl+L
                    process.expect(draft, offset=offset)

                # Each shortcut is inert outside chat, even with two tabs.
                for shortcut in ["\x08", "\x0c"]:
                    offset = len(process.raw)
                    process.send("\x13")
                    process.expect("Session Settings", offset=offset)
                    offset = len(process.raw)
                    process.send(shortcut + "\x1b")
                    process.expect(other, offset=offset)
                    process.open_session_hub()
                    process.expect_screen("+ New session")
                    offset = len(process.raw)
                    process.send(shortcut + "\x1b")
                    process.expect(other, offset=offset)

                server.reply = "pty-tabs-ok"
                process.send("\r")
                self.assertIn(other, [m.get("content") for m in process.request(received)
                                      if m.get("role") == "user"])
                process.expect(server.reply)
                offset = len(process.raw)
                process.send("\x17")  # Close the second view, retaining its session.
                process.expect("pty-café", offset=offset)
                server.reply = "pty-first-ok"
                process.send("\r")
                self.assertIn(prompt, [m.get("content") for m in process.request(received)
                                       if m.get("role") == "user"])
                process.expect(server.reply)
                offset = len(process.raw)
                process.resize(72, 24)
                # Wait for the wide-layout redraw before typing. crossterm's
                # edge-triggered poll returns Resize and drops tty readiness
                # in the same batch, stranding input until the next byte.
                process.expect("Ctrl+S settings", offset=offset)
                server.reply = "pty-resized-ok"
                offset = len(process.raw)
                process.send("pty-after-resize\r")
                self.assertIn("pty-after-resize", [m.get("content") for m in process.request(received)
                                                   if m.get("role") == "user"])
                process.expect(server.reply, offset=offset)
                for prompt, control in [("pty-stop-escape", "\x1b"),
                                        ("pty-stop-command", "/stop\r"),
                                        ("pty-stop-approval", "\x1b"),
                                        ("pty-stop-shell", "\x1b")]:
                    offset = len(process.raw)
                    previous_arms = approval_arms(home / "state")
                    process.send(prompt + "\r")
                    self.assertIn(prompt, [m.get("content") for m in process.request(received)
                                           if m.get("role") == "user"])
                    process.expect("Esc stop", offset=offset)
                    if prompt == "pty-stop-escape":
                        # Help overlay then slash completion must dismiss first.
                        process.send("\x1bOP")  # F1
                        process.expect("Help", offset=offset)
                        before_dismiss = len(process.raw)
                        process.send("\x1b")
                        process.expect_screen("Esc stop")
                        process.send("/st")
                        process.expect("commands", offset=before_dismiss)
                        before_dismiss = len(process.raw)
                        process.send("\x1b")
                        process.expect_screen("Esc stop")
                        process.send("\x7f" * 3)  # clear the unsubmitted /st draft
                    if prompt in ("pty-stop-approval", "pty-stop-shell"):
                        process.expect("Tool approval", offset=offset)
                    if prompt == "pty-stop-shell":
                        process.expect_approval_armed(home / "state", previous_arms)
                        process.confirm_approval(home / "state")
                        deadline = time.monotonic() + 5
                        while not ready.exists():
                            self.assertLess(time.monotonic(), deadline, "shell never started")
                            process.drain(0.05)
                    stopped_at = time.monotonic()
                    stop_offset = len(process.raw)
                    process.send(control)
                    process.expect("Stopped:", timeout=3, offset=stop_offset)
                    self.assertLess(time.monotonic() - stopped_at, 3)
                    if prompt in gates:
                        gates[prompt].set()
                    if prompt == "pty-stop-shell":
                        deadline = time.monotonic() + 2.2
                        while time.monotonic() < deadline:
                            process.drain(0.05)
                        self.assertFalse(leaked.exists(), "stopped shell descendant survived")
                    self.assertNotIn(b"forbidden-", CSI.sub(b"", bytes(process.raw)))
                    # This exercises the next turn and catches stale approval UI.
                    server.reply = prompt + "-recovered"
                    next_offset = len(process.raw)
                    process.send("after-" + prompt + "\r")
                    followup = process.request(received)
                    self.assertIn("after-" + prompt, [m.get("content") for m in followup
                                                     if m.get("role") == "user"])
                    self.assertFalse(any('"attempt_id"' in str(m.get("content"))
                                         for m in followup), "stop event entered model context")
                    native_calls = [call["id"] for m in followup for call in m.get("tool_calls", [])]
                    native_results = [m["tool_call_id"] for m in followup if m.get("role") == "tool"]
                    self.assertCountEqual(native_calls, native_results, "unpaired native tool exchange")
                    if prompt in ("pty-stop-approval", "pty-stop-shell"):
                        self.assertIn(prompt, native_results, "cancelled exchange was not replayed")
                    process.expect(server.reply, offset=next_offset)
                    if prompt == "pty-stop-escape":
                        # An idle stop is a no-op, not a queued future stop.
                        idle_offset = len(process.raw)
                        process.send("/stop\r")
                        process.expect("No running turn to stop.", offset=idle_offset)
                        self.assertTrue(received.empty(), "idle stop invoked the model")
                # Closing the last view returns to the hub, keeping the session.
                offset = len(process.raw)
                process.send("\x17")
                process.expect("New session", offset=offset)
                process.expect("[tui]", offset=offset)
                quit_cleanly()
                created = sessions()
                self.assertEqual(len(created), 2, created)
                # These are distinct readiness boundaries, not one startup-to-
                # create duration that also includes time spent by the user.
                logs = "\n".join(log.read_text() for log in sorted((home / "state").glob("chaz-tui*.log*")))
                launch_events = ["TUI first frame drawn", "Session registry callback installed",
                                 "TUI launch ready", "TUI ready frame drawn"]
                requested, composer_ready = "TUI new session requested", "TUI session composer ready"
                # The displayed empty and populated catalog frames above
                # witness observation; there is no one-shot catalog load log.
                for event in (*launch_events, requested, composer_ready):
                    self.assertIn(event, logs)
                # Each launch paints before registry work, then hands off to
                # the ready loop. Neither frame implies executor readiness.
                positions = [[i for i, line in enumerate(logs.splitlines()) if event in line]
                             for event in launch_events]
                for events in positions:
                    self.assertEqual(len(events), 2, positions)
                for first, registry, launch_ready, ready_frame in zip(*positions):
                    self.assertLess(first, registry)
                    self.assertLess(registry, launch_ready)
                    self.assertLess(launch_ready, ready_frame)
                self.assertLess(logs.index(requested), logs.index(composer_ready))
                requests_logged = [line for line in logs.splitlines() if requested in line]
                composers_logged = [line for line in logs.splitlines() if composer_ready in line]
                self.assertEqual(len(requests_logged), 2)
                self.assertEqual(len(composers_logged), 2)
                for request, composer in zip(requests_logged, composers_logged):
                    self.assertEqual(re.search(r"ticket=(\d+)", request)[1],
                                     re.search(r"ticket=(\d+)", composer)[1])
                    self.assertIn("agent=chaz", composer)
                out = Path(os.environ.get("TUI_EVIDENCE", ROOT / "target/tui-pty-readiness")) / str(time.time_ns())
                out.mkdir(parents=True, exist_ok=True)
                (out / "readiness.log").write_text(logs)
                print(f"READINESS MILESTONES: PASS; distinct events and paired create/composer tickets; {out}")

                # Relaunching with an existing session still opens the hub and
                # creates nothing.
                launch()
                process.expect("[tui]")
                quit_cleanly()
                self.assertEqual(sessions(), created)

                # A bare prompt creates exactly one session and prefills it.
                drain_requests()
                launch("pty-prefill-only")
                process.expect("pty-prefill-only")
                process.expect("Ctrl+P palette")
                assert_no_request()
                quit_cleanly()
                self.assertEqual(len(sessions()), 3)

                # --session NAME creates once (prefilled, unsent), then reopens.
                launch("--session", "pty-work", "pty-named-prefill")
                process.expect("pty-named-prefill")
                process.expect("pty-work")
                process.expect("Ctrl+P palette")
                assert_no_request()
                quit_cleanly()
                named = sessions()
                self.assertEqual(len(named), 4, named)
                self.assertEqual(sum("\tpty-work\t" in row for row in named), 1, named)
                launch("--session", "pty-work")
                process.expect("pty-work")
                process.expect("Ctrl+P palette")
                process.send("pty-quit-busy\r")
                process.request(received)
                quit_cleanly(partial_paste=True)
                self.assertEqual(sessions(), named)

                # --print is unchanged: it runs in the named session and exits.
                server.reply = "pty-print-ok"
                drain_requests()
                out = subprocess.run([BINARY, "--config", config, "-p", "--session", "pty-work",
                                      "pty-print"], env=env, cwd=home, check=True, timeout=60,
                                     capture_output=True, text=True).stdout
                self.assertIn(server.reply, out)
                self.assertIn("pty-print", [m.get("content") for m in received.get(timeout=5)
                                            if m.get("role") == "user"])
                self.assertEqual(sessions(), named)
            except BaseException:
                if process:
                    artifact = ROOT / "target/tui-pty-failures" / str(time.time_ns())
                    try:
                        process.drain(0.2)
                    except Exception as error:
                        print(f"final PTY drain failed: {error}", file=sys.stderr)
                    process.capture(artifact)
                    try:
                        (artifact / "requests.json").write_text(json.dumps(requests, indent=2))
                        for log in (home / "state").glob("chaz-tui*.log*"):
                            (artifact / log.name).write_bytes(log.read_bytes())
                    except Exception as error:
                        print(f"request/log artifact failed: {error}", file=sys.stderr)
                raise
            finally:
                try:
                    if process:
                        process.close()
                finally:
                    for gate in gates.values():
                        gate.set()
                    if thread.ident is not None:
                        server.shutdown()
                        thread.join(timeout=5)
                        self.assertFalse(thread.is_alive(), "stub thread survived shutdown")
                    server.server_close()
            with self.assertRaises(OSError):
                # The listener itself is closed, not just an idle serve loop.
                server.socket.getsockname()

    def test_last_tab_close_batch(self):
        with tempfile.TemporaryDirectory(prefix="chaz-close-batch-") as directory:
            home = Path(directory)
            env = {"HOME": directory, "PATH": str(home / "bin"), "TERM": "xterm-256color", "LANG": "C.UTF-8", "RUST_LOG": "warn"}
            (home / "bin").mkdir()
            for cli in ["claude", "pi", "codex", "gemini"]:
                path = home / "bin" / cli
                path.write_text("#!/bin/sh\necho unexpected-model-CLI >&2\nexit 97\n")
                path.chmod(0o700)
            for name in ["CONFIG", "DATA", "STATE", "CACHE", "RUNTIME"]:
                path = home / name.lower(); path.mkdir(mode=0o700)
                env[f"XDG_{name}_HOME" if name != "RUNTIME" else "XDG_RUNTIME_DIR"] = str(path)
            if "LD_LIBRARY_PATH" in os.environ:
                env["LD_LIBRARY_PATH"] = os.environ["LD_LIBRARY_PATH"]
            config = home / "config.yaml"
            config.write_text(f"execution: client\nstate_dir: {home}/state\neidetica:\n  connection: sqlite://{home}/fixture.db\n  login:\n    username: pty-test\n    password: test-password\n")
            subprocess.run([FIXTURE, home / "fixture.db"], env=env, cwd=home, check=True, timeout=20, capture_output=True)
            # One terminal write queues all input before the loop can redraw.
            # The mouse case forces the intermediate pre-click draw too.
            for index, (tail, expected) in enumerate( [("\x1b[5~", "Sessions"), ("\x13", "Peer Settings"), ("\x1b[<0;119;38M", "Sessions")]):
                process = PtyProcess([BINARY, "--config", config, "--session", "batch"], env, home)
                try:
                    process.resize(120, 40)
                    process.expect_screen("Ctrl+S settings")
                    process.send("draft-to-close")
                    process.expect_screen("draft-to-close")
                    os.kill(process.child.pid, signal.SIGSTOP)
                    process.send("\x17" + tail)
                    os.kill(process.child.pid, signal.SIGCONT)
                    process.expect_screen(expected, timeout=5)
                    self.assertIsNone(process.child.poll(), "next batched event crashed empty-tab view")
                    if evidence := os.environ.get("TUI_EVIDENCE"):
                        process.capture(Path(evidence) / f"last-tab-{index}")
                    process.send("\x03")
                    self.assertEqual(process.child.wait(timeout=10), 0)
                    process.drain(0.1)
                    self.assertEqual(bytes(process.raw).count(b"\x1b[?1049l"), 1)
                    attrs = termios.tcgetattr(process.slave)
                    self.assertTrue(attrs[3] & termios.ICANON and attrs[3] & termios.ECHO)
                except BaseException:
                    process.capture(ROOT / "target/tui-pty-failures" / str(time.time_ns()))
                    raise
                finally:
                    process.close()
            print("LAST-TAB BATCH CONTRACT: PASS; PageUp, Settings and pre-click draw remain valid")

    def test_background_panic_and_read_timeout_keep_terminal_owned(self):
        build = subprocess.run(["cargo", "test", "-p", "chaz", "--bin", "chaz", "--no-run", "--message-format", "json"], capture_output=True, text=True, check=True, timeout=180)
        artifacts = [json.loads(line) for line in build.stdout.splitlines() if line.startswith("{")]
        binary = next(item["executable"] for item in artifacts if item.get("reason") == "compiler-artifact" and item.get("profile", {}).get("test") and item.get("executable"))
        with tempfile.TemporaryDirectory(prefix="chaz-panic-pty-") as directory:
            process = PtyProcess([binary, "background_panic_keeps_the_live_terminal_owned", "--ignored", "--nocapture", "--test-threads=1"], {"TERM": "xterm-256color", "PATH": directory, "LD_LIBRARY_PATH": os.environ.get("LD_LIBRARY_PATH", "")}, directory)
            try:
                process.resize(80, 24)
                process.expect("LIVE-AFTER-WORKER-PANIC-AND-TIMEOUT", timeout=20)
                self.assertEqual(process.child.wait(timeout=10), 0)
                process.drain(0.2)
                raw = bytes(process.raw)
                self.assertEqual(raw.count(b"\x1b[?1049l"), 1, "worker panic restored the live terminal")
                self.assertIn(b"1 passed; 0 failed", raw)
                attrs = termios.tcgetattr(process.slave)
                self.assertTrue(attrs[3] & termios.ICANON)
                self.assertTrue(attrs[3] & termios.ECHO)
                print("TERMINAL WORKER CONTRACT: PASS; panic/timeout caught, live frame drawn, restored exactly once")
            except BaseException:
                process.capture(ROOT / "target/tui-pty-failures" / str(time.time_ns()))
                raise
            finally:
                process.close()

    def test_existing_and_fresh_clients_observe_agent_edits_while_idle(self):
        from test_interactions import environment, evidence
        out = evidence("agent-observation")
        processes = []
        with tempfile.TemporaryDirectory(prefix="chaz-agent-observation-pty-") as directory:
            home = Path(directory)
            env = environment(home)
            config = home / "config.yaml"
            config.write_text(f'''execution: client
state_dir: "{home}/state"
eidetica:
  connection: "unix://{home}/service.sock"
  login:
    username: pty-service
    password: test-password
backends:
  - name: stub
    type: openaicompatible
    api_base: "http://127.0.0.1:1/v1"
    api_key: fixture-only
    models:
      - name: catalog-model
      - name: agent-alt
        context_window: 96000
''')
            owner = subprocess.Popen(
                [TARGET / "debug/examples/tui_service_fixture", home / "service.sock", "outage"],
                env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                stderr=subprocess.PIPE, text=True,
            )
            def reply(expected):
                self.assertTrue(select.select([owner.stdout], [], [], 15)[0], "fixture deadline")
                self.assertTrue(owner.stdout.readline().startswith(expected))
            def launch():
                process = PtyProcess([BINARY, "--config", config, "--session", "service-fixture"], env, home)
                processes.append(process)
                process.resize(140, 35)
                return process
            try:
                reply("READY")
                existing = launch()
                existing.expect_screen("ctx unknown/128k tok")
                # No session write or input wakes the existing view.
                owner.stdin.write("agent-cap\n"); owner.stdin.flush()
                reply("AGENT agent-cap")
                existing.expect_screen("model: agent-alt", timeout=12)
                existing.expect_screen("ctx unknown/16k tok", timeout=12)
                # Opening another tab must use the Agent DB view this client
                # has already accepted, even if neither database writes again.
                existing.send("/join secondary\r")
                existing.expect_screen("SECONDARY-CACHED")
                existing.expect_screen("model: agent-alt")
                existing.send("\x17")  # Ctrl+W: return to the original tab.
                existing.expect_screen("SERVICE-CACHED-TRANSCRIPT")
                fresh = launch()
                fresh.expect_screen("ctx unknown/16k tok", timeout=12)
                fresh.expect_screen("model: agent-alt", timeout=12)
                fresh.capture(out / "fresh-agent-cap")
                fresh.close()
                owner.stdin.write("agent-corrupt\n"); owner.stdin.flush()
                reply("AGENT agent-corrupt")
                existing.expect_screen("agent config stale", timeout=12)
                existing.expect_screen("ctx unknown/16k tok", timeout=12)
                existing.capture(out / "existing-agent-stale")
                owner.stdin.write("agent-repair\n"); owner.stdin.flush()
                reply("AGENT agent-repair")
                existing.expect_screen("ctx unknown/128k tok", timeout=12)
                existing.capture(out / "existing-agent-repaired")
                # The existing session also observes the next write while idle.
                owner.stdin.write("append\n"); owner.stdin.flush()
                reply("APPENDED")
                existing.expect_screen("RECOVERY-VISIBLE", timeout=12)
                existing.expect_screen("RECOVERY-STATUS", timeout=12)
                print("AGENT OBSERVATION: both clients see the stored default and cap; malformed config keeps last good until repair")
            finally:
                for process in processes:
                    process.close()
                if owner.poll() is None:
                    owner.stdin.write("quit\n"); owner.stdin.flush()
                    owner.wait(timeout=10)
                owner.stdin.close(); owner.stdout.close(); owner.stderr.close()

    def test_stalled_ipc_actions_and_service_loss_recovery(self):
        fixture = TARGET / "debug/examples/tui_service_fixture"
        process = owner = None
        with tempfile.TemporaryDirectory(prefix="chaz-ipc-pty-") as directory:
            home = Path(directory)
            (home / "bin").mkdir()
            for cli in ["claude", "pi", "codex", "gemini"]:
                path = home / "bin" / cli
                path.write_text("#!/bin/sh\necho unexpected-model-CLI >&2\nexit 97\n")
                path.chmod(0o700)
            env = {
                "HOME": directory, "PATH": str(home / "bin"), "TERM": "xterm-256color",
                "LANG": "C.UTF-8", "RUST_LOG": "warn,chaz::bridge::tui::reconnect=debug",
            }
            for name in ["CONFIG", "DATA", "STATE", "CACHE", "RUNTIME"]:
                path = home / name.lower(); path.mkdir(mode=0o700)
                env[f"XDG_{name}_HOME" if name != "RUNTIME" else "XDG_RUNTIME_DIR"] = str(path)
            if "LD_LIBRARY_PATH" in os.environ:
                env["LD_LIBRARY_PATH"] = os.environ["LD_LIBRARY_PATH"]
            config = home / "config.yaml"
            config.write_text(f'''execution: client
state_dir: "{home}/state"
eidetica:
  connection: "unix://{home}/service.sock"
  login:
    username: pty-service
    password: test-password
''')
            owner = subprocess.Popen([fixture, home / "service.sock"], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            def owner_reply(expected):
                self.assertTrue(select.select([owner.stdout], [], [], 15)[0], "fixture control deadline")
                line = owner.stdout.readline().strip()
                self.assertTrue(line.startswith(expected), (expected, line))
                return line
            def control(command, expected):
                owner.stdin.write(command + "\n"); owner.stdin.flush(); owner_reply(expected)
            def tui_logs():
                return "".join(path.read_text() for path in (home / "state").glob("chaz-tui*.log*"))
            def visible_input(text, limit=1.0):
                offset = len(process.raw); started = time.monotonic()
                process.send(text); process.expect_screen(text, timeout=limit)
                latency = (time.monotonic() - started) * 1000
                print(f"STALLED IPC visible input {text!r}: {latency:.3f}ms")
            try:
                session_id = owner_reply("READY ").split()[1]
                process = PtyProcess([BINARY, "--config", config, "--session", "service-fixture"], env, home)
                process.resize(120, 40)
                process.expect("SERVICE-CACHED-TRANSCRIPT")
                process.expect("SERVICE-CACHED-STATUS")
                # A stopped owner cannot answer *any* read or write. The UI
                # must remain alive during Enter, Settings and hub actions.
                os.kill(owner.pid, signal.SIGSTOP)
                process.send("accepted-before-stall\r")
                visible_input("ЖLOCAL-LIVE")
                process.send("\x1b")
                process.expect_screen("Quit again to exit", timeout=1)
                self.assertIsNone(process.child.poll(), "Esc discarded accepted work")
                self.assertNotIn(b"\x1b[?1049l", process.raw)
                print("PENDING ESC CONTRACT: PASS; accepted work retained, explicit confirmation visible")
                # The armed banner owns the mode header. Assert decoded
                # destination content, not the deliberately covered title.
                process.send("\x7f" * 30)
                offset = len(process.raw); process.send("\x13")
                process.expect_screen("> Overview", timeout=1)
                offset = len(process.raw); process.send("\x1b")
                process.expect_screen("SERVICE-CACHED-TRANSCRIPT", timeout=1)
                # An armed quit deliberately blocks the palette. The explicit
                # local slash navigation still cannot abandon accepted writes.
                process.send("/sessions\r")
                process.expect_screen("+ New session", timeout=1)
                process.send("n")  # queues create/open behind the accepted write
                process.expect_screen("Draft not submitted", timeout=1)
                process.send("\x10")  # loading composer → hub, without cancelling creation
                process.expect_screen("+ New session", timeout=1)
                offset = len(process.raw); process.send("s")
                process.expect_screen("Backends", timeout=1)
                offset = len(process.raw); process.send("\x1b")
                process.expect_screen("New session", timeout=1)
                offset = len(process.raw); process.send("\x1b")
                process.expect_screen("SERVICE-CACHED-TRANSCRIPT", timeout=1)
                visible_input("界NAV-LIVE")
                # Leave the real service paused long enough that even a
                # replacement connection's handshake times out.
                process.expect_screen("Backend unresponsive", timeout=32)
                deadline = time.monotonic() + 15
                while True:
                    process.drain(0.05)
                    if "Service reconnect timed out" in tui_logs():
                        break
                    self.assertLess(time.monotonic(), deadline, "wedged reconnect did not time out")
                self.assertNotIn(b"\x1b[?1049l", process.raw)
                visible_input("éAFTER-TIMEOUT")
                os.kill(owner.pid, signal.SIGCONT)
                # Global recovery precedes this tab's rebind. The warning
                # can be clipped behind the previous write's uncertainty.
                rebound = f"TUI session tab rebound session={session_id}\n"
                deadline = time.monotonic() + 20
                while rebound not in tui_logs():
                    process.drain(0.05)
                    self.assertLess(time.monotonic(), deadline, "original session tab did not rebind")
                process.expect_screen("éAFTER-TIMEOUT", timeout=2)
                print("PAUSED SERVICE: reconnect handshake timed out, then the same TUI recovered with its draft")
                process.send("\x7f" * 100)
                os.kill(owner.pid, signal.SIGSTOP)
                process.send("/name ordered-one\r/name ordered-two\r")
                visible_input("ЖORDERED-DRAFT")
                os.kill(owner.pid, signal.SIGCONT)
                deadline = time.monotonic() + 15
                while True:
                    process.drain(0.05)
                    owner.stdin.write("name\n"); owner.stdin.flush()
                    self.assertTrue(select.select([owner.stdout], [], [], 5)[0])
                    if owner.stdout.readline().strip() == "NAME ordered-two": break
                    self.assertLess(time.monotonic(), deadline, "ordered commands did not persist the final name")
                print("ORDERED COMMAND CONTRACT: PASS; final persisted name ordered-two")
                process.send("\x7f" * 100)
                visible_input("draft-during-loss")
                offset = len(process.raw)
                control("stop", "STOPPED")
                deadline = time.monotonic() + 15
                while True:
                    process.drain(0.05)
                    if "TUI service disconnected" in tui_logs(): break
                    self.assertLess(time.monotonic(), deadline, "health supervision did not observe actual service loss")
                # Force a complete local redraw while service is absent:
                # cached transcript/status remain present, not empty defaults.
                offset = len(process.raw); process.resize(121, 41)
                process.expect("SERVICE-CACHED-TRANSCRIPT", offset=offset, timeout=2)
                process.expect("SERVICE-CACHED-STATUS", offset=offset, timeout=2)
                process.expect_screen("ordered-two", timeout=2)
                visible_input("-界OFFLINE")
                process.send("\r")
                process.expect_screen("draft-during-loss-界OFFLINE", timeout=1)
                control("append", "APPENDED")
                control("corrupt-meta", "META corrupt-meta")
                offset = len(process.raw); control("start", "STARTED")
                # The global runtime recovered but this tab's hydration fails.
                # A fresh handle must still refresh status independently, while
                # the failed snapshot retains the last-good transcript/name.
                process.expect_screen("RECOVERY-STATUS", timeout=25)
                process.expect_screen("SERVICE-CACHED-TRANSCRIPT", timeout=2)
                process.expect_screen("ordered-two", timeout=2)
                process.expect_screen("refresh failed", timeout=2)
                control("repair-meta", "META repair-meta")
                process.expect("RECOVERY-VISIBLE", offset=offset, timeout=15)
                process.expect_screen("RECOVERY-STATUS", timeout=5)
                process.expect_screen("draft-during-loss-界OFFLINE", timeout=5)
                self.assertNotIn(b"\x1b[?1049l", process.raw)
                self.assertNotIn("Backend unavailable", "\n".join(process.screen.display), "transient rejection survived recovery")
                if evidence := os.environ.get("TUI_EVIDENCE"):
                    process.capture(Path(evidence) / "ipc-partial-recovery")
                process.send("\x03")
                self.assertEqual(process.child.wait(timeout=20), 0)
                process.drain(0.2)
                attrs = termios.tcgetattr(process.slave)
                self.assertTrue(attrs[3] & termios.ICANON)
                self.assertTrue(attrs[3] & termios.ECHO)
                self.assertIn(b"\x1b[?1049l", process.raw)
                print("IPC ACTION/RECOVERY CONTRACT: PASS; Enter/Settings/hub navigation live, cached transcript/meta/status retained, draft preserved after recovery, clean exit")
            except BaseException:
                if process:
                    process.capture(ROOT / "target/tui-pty-failures" / str(time.time_ns()))
                raise
            finally:
                if process: process.close()
                if owner:
                    if owner.poll() is None:
                        os.kill(owner.pid, signal.SIGCONT)
                        owner.stdin.write("quit\n"); owner.stdin.flush()
                        try: owner.wait(timeout=10)
                        except subprocess.TimeoutExpired: owner.kill(); owner.wait(timeout=5)
                    owner.stdin.close(); owner.stdout.close(); owner.stderr.close()


if __name__ == "__main__":
    unittest.main(verbosity=2)
