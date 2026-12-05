# Agent-Owned Schedules

> **Status: Complete** — supersedes the session-scoped heartbeat/routine model for scheduled agent wakes.
>
> Shipped: Agent-DB `Schedule` type + store (Stage 1); engine agent-source
> discovery + `schedule_fires` audit log (Stage 2); standalone fire path
> via `Server::fire_agent_schedule` + `agent_schedule` extension (Stage 3);
> normal terminal `Message` on invoked turns (Stage 4);
> `ScheduleFire.usage` cost-on-agent; schedule tools + `/schedule`
> command repointed to agent-owned schedules, detach-side routine sweep
> retired, `notify_agent_schedules_changed` engine bridge (Stage 5).
> 5 integration tests + 11 tool/command tests covering the full
> plumbing. The live turn in a real session still needs end-to-end
> integration testing on a dev instance (agent responds, cost
> attributed, normal local final is written).

## Summary

A schedule belongs to an Agent, not to a session. Chaz hosts one or more
Agents and loads their schedules at boot. The Agent's home daemon is the only
executor: Fresh schedules use the Agent-level home, while Pinned schedules use
the Agent's home for the target session. Other daemons may hold the synced
schedule row, but they skip its fires.

When a schedule fires, the home daemon loads the owner, resolves its target
(an existing pinned session or a new session for this fire), builds context as
that Agent, passes the wake prompt as private invocation input, and runs the
Agent's loop. The Agent may use tools, then completes with a normal local final.

Routing is intrinsic: the schedule names its owner, so there is no
"resolve who responds" step. This replaces the current model where a
scheduler writes a generically-routed `Directive` entry into a session.

## Problem

Today scheduled wakes are **session-owned**: `Routine` rows live in each
session DB's `routines` table; `HeartbeatPayload` merely _names_ a target
agent; `RoutineEngine` discovers work by scanning sessions; the
`HeartbeatRoutineHandler` writes a `Directive` entry that
`process_session` then routes through `resolve_agent_for_entry` (override →
@mention → host → first-authorized → default). Consequences:

- In a multi-agent session a wake "for `@beta`" can be answered by whoever
  the generic resolver picks — the target is advisory, not binding.
- Schedules don't travel with the agent. An agent's schedule is scattered
  across the session DBs it happens to have been used in.
- The wake-prompt is a broadcast `Directive` entry every participant sees,
  even though it's a private nudge to one agent.
- A woken agent writes a local terminal `Message`; tools can run before
  that final without creating an external post.

## Model

A **Schedule** is owned by an agent and stored in that agent's Living-Agent
DB (the same signed eidetica DB that already holds the agent's
`config`/`meta`/history). Schedules therefore sync and travel with the agent
across peers, exactly like its config.

```text
Schedule {
    id:       String,
    schedule: Cron(expr) | Interval(period) | OneShot(fire_at),
    prompt:   String,                 // the wake-prompt
    target:   Pinned(session_db_id)   // fire into this existing session
            | Fresh,                  // create a new session per fire
    enabled:  bool,
    expires_at: Option<DateTime>,     // lifecycle bound (Gap 4)
    max_fires:  Option<u32>,          // lifecycle bound (Gap 4)
    fire_count: u32,                  // authoritative; survives restart
}
```

- **Pinned** — "resume _this_ session at 9pm and check in." The agent's
  home/default session is **not a separate concept** — it is just a Pinned
  schedule whose `session_db_id` is that session.
- **Fresh** — "every 9pm, go do X" — an autonomous recurring task. Each
  fire creates a new session owned by the agent; no other participants, so
  the multi-agent wake-chain (see [Autonomous Agents in Shared
  Sessions](./autonomous_agents.md)) cannot start there.

The `target` choice is made at create time and recorded in the schedule.

### Lifecycle bounds (Gap 4)

A `Cron` or fixed-delay `Interval` schedule is infinite by default; `OneShot` retires itself. An interval first fires one period after creation and then one period after each successful handler dispatch; its persisted dispatch anchor preserves that timing across restarts. Agent turns run asynchronously, so intervals do not imply non-overlap. Two
optional bounds make _finite recurring_ work expressible without a third
trigger type:

- `expires_at` — an absolute instant after which the schedule stops.
  Robust across restarts for free (absolute time).
- `max_fires` — retire after N fires. Needs a persisted counter, so
  `fire_count` lives in the **agent DB** (authoritative), not just the
  engine's in-memory routine.

Enforcement is at the **fire path** (`Server::fire_agent_schedule`),
which is the single chokepoint that holds the agent DB. Before running
the turn it checks `Schedule::retirement_reason(now)`; if bound, it
persists `enabled = false` and skips. After a successful fire it
increments and persists `fire_count`, retiring in the same write if the
increment crossed `max_fires`. `register_agent` also skips an
already-retired schedule at load, so a restart never resurrects one.

Load is a read-only classification (`routine::schedule_load`), not
"enabled means due". A one-shot already due at load is held unless this
process has the same slot armed (a late live slot is ordinary lateness, not
downtime): its best-effort delete-after-fire means an enabled overdue row
cannot show whether it ran. An Agent with a version-1 scheduling Executor
selection (`scheduling_executor` store) uses the handoff format below: only
its Pinned one-shots that carry a `lifetime` are armed, a slot that passed
before this load is not armed (catch-up is off; the fire history says
whether it was handed off earlier), and its other schedules are held. A
selection this version cannot read holds every schedule of that Agent.
So does a definition lifetime without its Executor selection: the daemon
cannot safely reconstruct ownership from the old counters.
Classification writes nothing:
counts, disabled and expired rows are never reset, and the list view shows
the same classification without initializing anything.

The owned-Executor handoff that will replace reserve/refund/delete-by-ID
(`schedule_state`, `Server::prepare_pinned_schedule`/`publish_pinned_schedule`)
is what the registered `agent_schedule` handler runs for an Agent in the
handoff format. Nothing outside tests selects an Executor yet, so no
installation writes that format. For one Pinned one-shot slot,
preparation validates the hosted Agent, current definition (which must carry
a `lifetime`; legacy rows are held), enablement/expiry/budget, the target
Session's home, membership and keys, then reserves
`(Agent, lifetime, revision, slot)` under one stable delivery ID in the
selected Executor and commits an inert Ack plus private reference in the
Session (not a turn request, so ordinary selection and `/retry` ignore it).
Publication reopens current authority, rechecks the clock generation,
slot and definition revision, and
commits the Session link, publication order, fire history and slot
consumption in one Executor transaction. A lost reply reads back the same
identity, even after a later edit. Local definition edits and handoff writes
serialize by Agent DB identity; if an edit commits first, the publication
checks the new definition rather than a cached one. This is not a
cross-process fence. Editing and restoring the old payload does not make
the old revision current again. A new occurrence needs
`fire_count + unreleased occurrences < max_fires`; its own reservation is
already counted. Pinned work stays on
the Session's home: if that peer does not own the selected Executor, or the
selection is missing, conflicting or unreadable, the verbs hold rather than
repin, copy keys, reattach or pick another Executor.

An idle-delivery adapter exercises a fixture publication on the ordinary
turn runner. It returns without starting if the target is busy or no
execution permit is available. With processing and capacity reserved, it
rechecks the exact publication and writes a Started attempt on that Ack's
request ID. The same Ack cannot start another attempt, even if the Started
reply was lost or recording later failed. Before dispatch the runner checks
current authority again and adds the private wake only to the model request,
not the context projection, compaction input or a resumable snapshot. The
same recorder commits call evidence and the local outcome. It does not post
automatically to an attached room or make expired, edited or interrupted
wakes runnable again.

A busy Chat can bind a committed wake to its current attempt, but only
when that attempt is running the owning Agent. Binding and input close
serialize locally. A different Agent or a closed input boundary leaves the
wake unbound; an already bound wake cannot start an idle turn. The ordinary
runner incorporates the reference at the next model boundary, after the
whole tool batch. A durable dispatch reference records intent; only the
paired model response records inclusion. Inclusion settles the Pinned
occurrence even if the containing turn subsequently fails. A completed turn
that never dispatched the input can release its reservation; a dispatch with
no observed response stays reserved. None of these outcomes re-arms the slot.

For an exact `job_wait` continuation, the runner checks the same attempt's
transcript and inclusion receipts and re-resolves the references for that
Agent before observing the child. If the definition or authority cannot be
resolved, that attempt stays held; the runner does not omit the wake or
replay the earlier tool calls. Fixed resource waits cannot restore private
wakes. Later independent turns, context projections, compaction and
Session display do not receive the wake text. This does not prevent a model
from echoing it into its output.

The registered handler awaits preparation and publication of the slot it
was handed, under that dispatch's clock generation and a bounded storage
budget; it never waits for idleness, a permit or a model. Only a committed
publication is acknowledged, and the clock then retires the one-shot. A
hold or failure drops the slot without retry. The engine dispatches the
exact incarnation it popped: a reload, replacement or removal between the
heap pop and the dispatch makes the popped slot stale. A payload without a
generation, or with one that is no longer live, holds. New definitions of
a handoff-format Agent get a fresh `lifetime`; edits keep it, and removing
and re-adding an id starts a new one.

Delivery is separate from the clock. The handler names the target Session
to the server's processing loop, which on each pass rereads that Agent's
ledger and the Session and, in publication order per target, binds an
unclaimed wake to the exact active Agent or starts it as an idle turn. A
target busy with another Agent, a missing permit or startup defers that
target without blocking others; a finished turn wakes the loop again.
After a restart the executor rediscovers unsettled publications. A committed
Pinned wake waits if the Session is not registered yet; it does not open an
idle Session or change its route. Ordinary registration wakes the delivery
loop. An unclaimed wake proven revoked is released without running it; a held
wake cannot block other valid publications. The in-memory list is a hint, not
state: the Executor and Session records decide what runs.

This deliberately leaves the engine's in-memory cron slot ticking until
the next reload/restart — each post-bound tick simply early-returns at
the fire path. Correctness lives at the DB-backed chokepoint, not in the
heap; this avoids threading three more fields through
`Routine`/`schedule_to_routine` and the dual-write fragility that the
existing in-memory-only `max_failures` disable already exhibits. The
cost is a cheap periodic no-op until reload — acceptable and bounded.

### chaz as runtime

```mermaid
sequenceDiagram
    participant B as chaz boot
    participant AX as Hosted agents
    participant E as RoutineEngine
    participant T as Schedule fires
    participant AG as Agent (e.g. chaz)
    participant S as Target session

    B->>AX: enumerate hosted agents
    AX->>E: register each agent's Schedules (from Agent DB)
    Note over E: schedule by Cron / Interval / OneShot
    T->>E: due
    E->>AG: load owning agent
    AG->>S: resolve target — open Pinned(id) OR create Fresh
    AG->>AG: build context as this agent + wake-prompt (private)
    AG->>S: run loop → tool calls / Message / nothing
```

The engine's discovery inverts: it enumerates **hosted agents** and reads
their schedule registries, rather than scanning session DBs for routine rows.
The dispatch path checks both hosting and home ownership. A daemon that does
not host the Agent skips immediately. A co-owner also skips unless its local
key matches the Agent-level home for Fresh work or the session-level home for
Pinned work. These gates assume one configured home daemon; there is no
distributed lock or automatic failover.

### Intrinsic routing & private wake-prompt

Because the schedule belongs to the agent, the fire path invokes that agent
directly and never consults `resolve_agent_for_entry`. The wake-prompt is
_invocation-scoped context_ for that turn — not a broadcast `Directive`
entry. The agent's resulting tool calls and any `Message` are written to
the target session as normal entries (audit + visibility land where they
belong); the prompt itself is not a shared entry.

### Execution path (decided: standalone; never touches the target's runtime)

A fired schedule's turn runs through a **standalone execution path**, not
the interactive `process_session` → `SessionRuntime` → `spawn_agent_task`
machinery. This is a hard requirement: a `Pinned` target **may be a live
session** a user is actively conversing in, and the schedule turn must not
mutate or hijack that session's `SessionRuntime` (its `agent_override`,
backend, completion channel, watcher wiring). Reusing
`register_child_session` (which pins the agent by _overwriting_
`SessionRuntime.agent_override`, `server.rs:369`) is therefore only valid
for `Fresh`; it is **forbidden for `Pinned`**.

The standalone path:

1. **Host check** — `agent_index.find_by_id(owner)`; not hosted ⇒ skip
   (the owning peer fires it). This is the dispatch gate.
2. **Resolve session** — `Fresh`: create a new session
   (`source = schedule:<owner_db_id>:<schedule_id>`) and attach the owner.
   `Pinned`: open the existing session; idempotently (re)attach the
   owner so it's authorized; if the session is gone or the owner can't
   be a member, **self-skip + log** (membership-at-fire).
3. **Serialize, don't hijack** — acquire the session's existing
   per-session `processing` lock so the schedule turn cannot interleave
   entries with a concurrent interactive turn. If the session is busy,
   skip this fire (cron will come around again; a missed one-shot is
   logged) rather than block or run concurrently. The lock is the
   _only_ shared state touched — no `SessionRuntime` entry is created
   or modified, so the live session's own routing is unaffected.
4. **Run the owner's turn directly** — load + hydrate the owner agent,
   build context _as that agent_ from the session's current entries
   with the wake-prompt as private invocation input, run the ReAct
   loop, emit `ToolCall`/`ToolResult` and a terminal local `Message`.
   The path **returns the turn
   outcome** to its caller — it is not fire-and-forget — so cost is
   recoverable.
5. **Attribute cost to the agent** — write `ScheduleFire { …, usage =
outcome.metadata }` to the owner's `schedule_fires` store. Autonomous
   wake cost lands on the agent's ledger; session usage stays
   Message-only (its tested invariant is untouched).
6. **One-shot cleanup** — on a successful one-shot fire, delete the
   `Schedule` row from the owner's `schedules` store (the engine drops the
   in-memory entry via its existing OneShot path).

Implementation note: the standalone runner is a focused, separate method
— it deliberately does **not** modify `spawn_agent_task`, to keep the
interactive hot path untouched. Some assemble/execute sequence is
duplicated; that cost is accepted to isolate risk from every
interactive turn.

### Local final

An invoked schedule turn writes a normal local final. Empty model output is
reported as an error, not a valid completion. Tool results remain audit
entries; neither they nor the local final automatically post to Matrix.

### Membership at fire time (Pinned only)

A Pinned schedule targeting a session the agent is no longer a member of must
**self-skip** (logged, not errored) when it fires. This replaces today's
detach-side cleanup (`detach_agent_from_session` sweeping session routine
rows, `sweep_for_agent`): the check moves from "clean up on detach" to
"verify membership on fire," which is correct for an agent-owned object.

## Failure Modes & Mitigations

| Failure                                                      | Mitigation                                                                                                                                                          |
| ------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Schedule fires for an agent this peer doesn't host           | Host check is the dispatch gate — silently skip (owning peer fires it)                                                                                              |
| Pinned target session deleted / agent detached               | Membership/existence checked at fire → self-skip + log                                                                                                              |
| Fresh fires accumulate sessions unbounded                    | Fresh sessions are normal sessions subject to existing lifecycle/retention; cron cadence is author-chosen                                                           |
| Self-scheduled tight cron or interval self-sustains activity | Controlled by chosen cadence; **not** the chat-room burst budget or `max_spawn_depth` (which only limits nested delegation). Revisit a min-interval guard if abused |
| Empty model final                                            | Runtime reports an error instead of silently dropping the turn                                                                                                      |

## Migration

No migration shim was built. The DB starts from scratch (pre-release
`vibe` branch), so the legacy session-routine path was **deleted
outright** rather than migrated:

1. YAML `schedules:` now imports as agent-owned `Schedule`s (Pinned to
   the resolved session), owned by an explicit `agent:` or the peer's
   default agent.
2. `HeartbeatPayload`, `HeartbeatRoutineHandler`, the `scheduler`
   extension + `SchedulePayload`, and `crates/lib/src/heartbeat.rs`
   (`sweep_for_agent`) were removed.
3. Detach/delete cleanup is replaced by the fire-time membership check
   in `fire_agent_schedule`.

## Naming (post-merge reconciliation)

The user-facing vocabulary is unified on one word: **`schedule`**. The
`Schedule` type, the `schedule_add|modify|remove|list|once` tools, the
`/schedule` command, the `schedule` extension, and the YAML `schedules:`
key are all the same word. "Timer"/"heartbeat" are retired (a timer
connotes a countdown alarm; this is a recurring or future invocation of
an agent — a schedule). For current commands, see
[Schedules](../user_guide/agents.md#schedules).

## Open Questions

1. Schedule **id** scope — unique per agent, or globally? Per-agent is
   sufficient and matches ownership.
2. Should `Fresh` sessions be tagged (source = `schedule:<agent>:<id>`) so
   they're discoverable/groupable? Proposed: yes, mirrors `spawn:` tagging.
3. **Partially resolved (Gap 4).** Per-schedule lifecycle bounds
   (`expires_at`, `max_fires`) landed, so finite recurring work is
   expressible and a self-scheduled schedule can no longer be
   _unbounded by construction_. A peer-wide **operator ceiling**
   (min-interval / max-schedules-per-agent enforced against the
   operator's will) is still deferred: it's a real policy decision
   (which knob, enforced where, interaction with synced schedules) and
   is intentionally not guessed. Tracked in the post-merge gap tracker.
4. Editing a schedule — `schedule_modify` analogue on the agent DB; does a
   schedule edit need a dedicated audit entry? Likely no.

## Implementation Touch Points

- ✅ Agent DB: `schedules` store + `Schedule` type; `schedule_fires` audit store + `ScheduleFire` (incl. `usage`).
- ✅ `routine` engine: `RoutineScope::Agent`, `AgentSchedulePayload`, `Schedule→Routine` conversion, `register_agent`/`reload_agent`/`deregister_agent`, boot wiring.
- ✅ `server.rs`: conditional terminal `Message` (skip when body empty).
- ✅ **Standalone fire path** (Stage 3): `Server::fire_agent_schedule` + `agent_schedule` extension. Host check → resolve target → acquire processing lock → run turn → record ScheduleFire → one-shot cleanup.
- ✅ **Tools/commands repoint** (Stage 5): All schedule tools (`schedule_add`, `schedule_modify`, `schedule_remove`, `schedule_list`, `schedule_once`) and the `/schedule` command now write agent-owned `Schedule`s with `target: Pinned(current session)` by default; `target: fresh` option added. `notify_agent_schedules_changed` bridge syncs the engine after mutations. All tools carry `Arc<SessionRegistry>` to open agent DBs.
- ✅ **Detach cleanup retired** — fire-time membership check in `fire_agent_schedule` replaces the sweep in `detach_agent_from_session`.
- ✅ **Legacy path deleted** (no migration — greenfield): `scheduler` extension, `HeartbeatPayload`/`HeartbeatRoutineHandler`, `crates/lib/src/heartbeat.rs`. YAML `schedules:` imports as agent-owned `Schedule`s.
- ✅ **Naming reconciled**: one word `schedule` end-to-end (type, tools, command, extension, YAML key); `/schedule list` is session-wide across attached agents.
