#!/usr/bin/env python3
"""Loopback-only Synapse proxy for duplicate sync or a held history fetch."""

import json
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import Request, urlopen

PORT, UPSTREAM_PORT = map(int, sys.argv[1:3])
HOLD_HISTORY = Path(sys.argv[3]) if len(sys.argv) == 4 else None


def history_hold():
    if HOLD_HISTORY is not None:
        try:
            return HOLD_HISTORY.read_text().strip() or None
        except FileNotFoundError:
            pass
    return None


class Handler(BaseHTTPRequestHandler):
    def forward(self):
        hold = history_hold()
        if (hold and self.command == "GET"
                and self.path.split("?", 1)[0].endswith("/messages")):
            print("history request held: " + hold, flush=True)
            deadline = time.monotonic() + 40
            while history_hold() == hold and time.monotonic() < deadline:
                time.sleep(0.05)
            if history_hold() == hold:
                self.send_error(503)
                return
            print("history request released: " + hold, flush=True)
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        headers = {
            key: value
            for key, value in self.headers.items()
            if key.lower() not in ("host", "content-length", "accept-encoding")
        }
        request = Request(
            f"http://127.0.0.1:{UPSTREAM_PORT}{self.path}",
            data=body if body else None,
            headers=headers,
            method=self.command,
        )
        try:
            response = urlopen(request, timeout=40)
        except HTTPError as error:
            response = error
        with response:
            payload = response.read()
            if HOLD_HISTORY is None and response.status == 200 and self.path.startswith("/_matrix/client/v3/sync?"):
                data = json.loads(payload)
                for room in data.get("rooms", {}).get("join", {}).values():
                    events = room.get("timeline", {}).get("events", [])
                    duplicates = [e for e in events if e.get("type") == "m.room.message"]
                    events.extend(duplicates)
                    for event in duplicates:
                        print("redelivered: " + event["event_id"], flush=True)
                payload = json.dumps(data).encode()
            self.send_response(response.status)
            self.send_header("Content-Type", response.headers.get("Content-Type", "application/json"))
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    do_GET = do_POST = do_PUT = forward

    def log_message(self, *_):
        pass


ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
