#!/usr/bin/env python3
# /// script
# dependencies = ["cbor2"]
# ///
"""Correlate provider IDs with durable turns and actual disposable room events."""

import argparse
import json
import re
import sqlite3
from contextlib import closing
from pathlib import Path

import cbor2


def bound_session(root, room_id):
    # The bridge logs the binding after commit. Wait for this exact room,
    # not the first session in the log.
    log = re.sub(r"\x1b\[[0-9;]*m", "", (root / "bridge.log").read_text())
    sessions = set(
        re.findall(
            r'Channel bound to session transport="matrix" login_id="@agent:e2e\.test" '
            rf'channel="{re.escape(room_id)}" session_db_id=([a-z0-9]+)(?=\s|$)',
            log,
        )
    )
    if len(sessions) != 1:
        raise ValueError(f"expected one Matrix session for {room_id}, got {sessions}")
    return sessions.pop()


def readonly(path):
    return closing(sqlite3.connect(path.resolve().as_uri() + "?mode=ro", uri=True))


def require(condition, message):
    if not condition:
        raise ValueError(message)


def matching_calls(provider, response):
    response_id = (response.get("metadata") or {}).get("response_id")
    result = provider.pop(response_id, None)
    require(result is not None, f"provider/durable IDs differ: {response_id}")
    require(
        response.get("content") == result.get("content"),
        f"provider/durable content differs: {response_id}",
    )
    provider_calls = [
        (c["id"], c["function"]["name"], json.loads(c["function"]["arguments"]))
        for c in result["tool_calls"]
    ]
    durable_calls = [
        (c["id"], c["name"], json.loads(c["arguments"]))
        for c in response.get("tool_calls", [])
    ]
    require(
        durable_calls == provider_calls,
        f"provider/durable tool calls differ: {response_id}",
    )
    return durable_calls


def correlate_turns(rows, records, results, expected_pairs):
    attempts = {}
    for (raw,) in rows:
        row = json.loads(raw)
        attempt_id, request_id, status = (
            row["attempt_id"],
            row["request_id"],
            row["status"],
        )
        request, statuses = attempts.setdefault(attempt_id, (request_id, {}))
        require(
            attempt_id and request_id and request == request_id,
            f"inconsistent request for attempt {attempt_id}",
        )
        require(
            status in {"Started", "Completed"},
            f"invalid status for attempt {attempt_id}: {status}",
        )
        # Several cache revisions may contain the same attempt status.
        require(
            statuses.setdefault(status, row) == row,
            f"conflicting {status} observations for attempt {attempt_id}",
        )
    expected = len(expected_pairs)
    require(len(attempts) == expected, f"expected {expected} durable attempt(s)")
    require(
        all("Completed" in statuses for _, statuses in attempts.values()),
        "expected all durable attempts to complete",
    )
    require(
        len({request for request, _ in attempts.values()}) == expected,
        "expected a distinct request for each allowed turn",
    )

    by_attempt = {attempt_id: {} for attempt_id in attempts}
    for key, record in records:
        message = record["message"]
        if (
            not isinstance(message, dict)
            or not {"ModelResponse", "ToolResult"} & message.keys()
        ):
            continue
        attempt_id = record["attempt_id"]
        require(
            len(message) == 1, f"attempt {attempt_id}: ambiguous transcript message"
        )
        require(
            attempt_id in attempts and record["request_id"] == attempts[attempt_id][0],
            f"no matching completed attempt for transcript: {attempt_id}",
        )
        # A terminal can be published before settlement and repeated at commit.
        # Collapse only identical observations of the same persisted row key.
        old = by_attempt[attempt_id].setdefault(key, record)
        require(old == record, f"conflicting transcript observations for row {key}")

    provider = {result["response_id"]: result for result in results}
    require(
        len(provider) == len(results) and all(provider),
        "missing or duplicate provider response ID",
    )
    unmatched_finals = expected_pairs.copy()
    for attempt_id, observed in by_attempt.items():
        turn = sorted(observed.values(), key=lambda record: record["sequence"])
        require(
            len(turn) == 3
            and turn[0]["sequence"] < turn[1]["sequence"] < turn[2]["sequence"],
            f"attempt {attempt_id}: expected one send, result and terminal in order",
        )
        send = turn[0]["message"].get("ModelResponse")
        tool = turn[1]["message"].get("ToolResult")
        terminal = turn[2]["message"].get("ModelResponse")
        require(
            send
            and tool
            and terminal
            and send["terminal"] is False
            and terminal["terminal"] is True
            and send["model_sequence"] < terminal["model_sequence"],
            f"attempt {attempt_id}: expected a send response, result and terminal response",
        )

        calls = matching_calls(provider, send)
        require(len(calls) == 1, f"attempt {attempt_id}: expected one send call")
        call_id, name, arguments = calls[0]
        require(
            not matching_calls(provider, terminal),
            f"attempt {attempt_id}: terminal has tool calls",
        )
        require(
            call_id
            and name == "matrix__send"
            and tool["name"] == name
            and tool["call_id"] == call_id
            and tool["outcome"] == "Success"
            and tool["model_sequence"] == send["model_sequence"]
            and tool["call_index"] == 0,
            f"attempt {attempt_id}: no matching successful matrix__send result",
        )
        content = terminal.get("content")
        body = (
            unmatched_finals.pop(content.strip(), None)
            if isinstance(content, str)
            else None
        )
        require(
            body is not None,
            f"attempt {attempt_id}: unexpected or duplicate terminal marker",
        )
        require(
            isinstance(arguments, dict) and arguments.get("body") == body,
            f"attempt {attempt_id}: send body does not match terminal {content!r}",
        )
    require(not provider, "unmatched provider responses")


def inspect(root, marker, room_id, final=False):
    trace = [
        json.loads(line) for line in (root / "model.jsonl").read_text().splitlines()
    ]
    require(not any(e["type"] == "halt" for e in trace), "relay halted")
    results = [e for e in trace if e["type"] == "result"]
    expected_pairs = {marker + "-LOCAL": marker + "-SEND"}
    if final:
        expected_pairs[marker + "-DONE"] = marker + "-BARRIER"
    require(
        len(results) == len(expected_pairs) * 2,
        "expected send and terminal provider response per turn",
    )
    reservations = [e for e in trace if e["type"] == "reserve"]
    require(
        len(reservations) == len(results), "provider reservations and results differ"
    )
    room = json.loads((root / "room.json").read_text())["chunk"]
    sent = [
        e["content"]["body"]
        for e in room
        if e.get("type") == "m.room.message" and e["sender"] == "@agent:e2e.test"
    ]
    require(
        sorted(sent) == sorted(expected_pairs.values()),
        f"unexpected room messages: {sent}",
    )
    session = bound_session(root, room_id)
    state = root / "state-daemon"
    # Published shared Table snapshots can lag, and multiple source revisions
    # can coexist. Re-sample both files on each poll, not as one transaction.
    with readonly(state / "eidetica.db.cache") as db:
        rows = db.execute(
            "select r.record_value from store_state_namespaces n "
            "join store_state_records r on n.namespace_id=r.namespace_id "
            "where n.database_id=? and n.store_name='turn_attempts' "
            "and n.lifecycle=0 and n.status=1 and n.scope_user_uuid='' "
            "and n.projection_name='eidetica/table/rows' and n.projection_version=0",
            (session,),
        ).fetchall()
    with readonly(state / "eidetica.db") as db:
        # SQLite state projections may lag a completed turn. Its signed append-only
        # entries still contain the actual transcript transaction; inspect those.
        records = []
        for (blob,) in db.execute(
            "select entry_cbor from entries where tree_id=?", (session,)
        ):
            if b"ModelResponse" not in blob and b"ToolResult" not in blob:
                continue
            for subtree in cbor2.loads(blob).get("subtrees", []):
                if subtree.get("name") != "turn_transcript":
                    continue
                data = subtree.get("data")
                if not isinstance(data, bytes):
                    continue
                for key, child in json.loads(data).get("children", {}).items():
                    if "Text" in child:
                        record = json.loads(child["Text"])
                        if (
                            isinstance(record, dict)
                            and "message" in record
                            and "attempt_id" in record
                        ):
                            records.append((key, record))
    correlate_turns(rows, records, results, expected_pairs)
    return {
        "completed_turns": len(expected_pairs),
        "matrix_messages": sent,
        "response_ids": sorted(r["response_id"] for r in results),
        "local_finals": list(expected_pairs),
        "actual_usd": sum(r["usage"]["cost"] for r in results),
        "reserved_usd": sum(r["worst_usd"] for r in reservations),
        "calls": len(results),
        "results": results,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("workspace", type=Path)
    parser.add_argument("marker")
    parser.add_argument("room_id")
    parser.add_argument("--final", action="store_true")
    args = parser.parse_args()
    evidence = inspect(args.workspace, args.marker, args.room_id, args.final)
    print(json.dumps(evidence, indent=2))


if __name__ == "__main__":
    main()
