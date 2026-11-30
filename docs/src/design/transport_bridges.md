# Dumb Transport Bridges

> **Status: Implemented** (2026-06-17)
>
> This is the internal/architecture companion to the operator-facing
> [Transport Bridges](../user_guide/bridges.md) page. It explains _how_ a bridge
> and the daemon cooperate over eidetica sync — the data that flows, where it
> lives, and why the bridge runs no agent. If you are wiring up a bridge, read
> the user guide; if you are changing bridge or session-sync code, read this.

## Summary

With `execution: client`, the bridge carries session traffic but does not run the
agent loop. Each configured login connects one transport account to one owning
agent's sessions:

1. **proxy inbound** — give core the authenticated source and platform facts;
   it writes either a waking `Message` or a context-only `BridgeEvent`;
2. **deliver outbound** — reconcile addressed `BridgeEvent` requests to the
   attached transport; existing Discord `Message` fanout remains legacy;
3. **relay approvals** — render a tool-approval prompt the daemon raised, and
   write the human's decision back.

In the direct-owner layout below, the **daemon** is a separate Eidetica peer that
runs the agents. It watches the
sessions a bridge exposes, runs the ReAct loop on them, and writes replies (and
approval requests) back into the session DB. The two processes share nothing but
synced eidetica databases — there is no RPC, no shared memory, no in-process
callback between them. In the service layout both processes instead open the same
databases through the Eidetica daemon.

```mermaid
graph LR
    subgraph bridge["bridge process (own peer)"]
        TX[transport client]
    end
    subgraph daemon["chaz daemon (own peer)"]
        RT[ReAct runtime]
    end
    SDB[(session DB)]
    ADB[(agent DB)]
    TX -- "write Message / ApprovalDecision" --> SDB
    RT -- "write Message / Ack / ApprovalRequest" --> SDB
    SDB <-- "eidetica sync" --> SDB
    TX -- "expose_session_on" --> ADB
    RT -- "watch registry" --> ADB
    ADB <-- "eidetica sync" --> ADB
```

> The two `(session DB)` / `(agent DB)` nodes are the _same_ logical database
> replicated on both peers; the double arrow is eidetica sync. Drawn split to
> show that each side reads/writes its own replica and convergence happens
> underneath.

## Why dumb

The earlier split made each bridge its own peer (see
[Transport Bridges → Why bridges are separate processes](../user_guide/bridges.md#why-bridges-are-separate-processes))
but the bridge still called `Server::new` with the agent-running loop enabled —
so a bridge _answered its own messages_. That defeated the point: two peers could
both run the same agent against the same session and fork it.

The bridge binaries build a server with `BuildOptions::local`. The configured
execution role, not the executable name, determines whether the agent loop runs. Use
`execution: client` for a transport-only bridge and run the session's executor
separately. This distinction concerns the agent loop: the legacy Matrix commands
`!chaz send` and `!chaz rename` can call a backend on the bridge itself.

## Where state lives

Two synced databases carry all cross-peer state. Nothing else is shared.

### The session DB — the conversation _and_ the channel

Each conversation is one session DB. Beyond its entry log it holds the
**transport bindings**: which single external `(transport, login_id, channel)` attachment this
session publishes through, in a per-session `transport_bindings` `DocStore`
(`session::transport`). Putting the binding _in the session DB_ (rather than a
central peer-local index) means it syncs with the session — a bridge and the
daemon agree on where a session is reachable without a side channel.

The session DB is also the **only** channel between a bridge and the runtime.
Every inbound message, observed event, addressed reply, receipt, approval
request, and approval decision is a `SessionEntry`.
For reply-capable adapters, the binding value declares `conversational_replies`;
pre-upgrade Matrix bindings retain that capability on read, while Discord keeps
its legacy path until migrated.

One versioned `BridgeEvent` entry kind carries observation, outbound request,
and receipt roles in `entries`.
Its JSON content envelope has `version`, `role`, `body`, and optional namespaced
`adapter` data; source and destination authority lives only in typed routing.
Waking messages stay `Message` entries with source provenance.
Unsupported roles, versions, or future entry kinds remain stored, warn with
their row ID, and cannot wake an agent, enter context, or cause external sends.
Older Matrix-specific entry kinds remain readable as legacy event roles, but
new writes use the generic envelope; the already-installed old binary cannot
read this forward-only schema.

### The agent DB — the session registry

Each agent DB carries a synced **session registry** (`SESSIONS_STORE`, a
`Table<SessionRef>`). A `SessionRef` records a session's id plus
`exposed_on: Vec<String>` — the set of bridge labels (each a `login_id`) that
expose it:

```text
SessionRef { session_db_id: "...", exposed_on: ["@chaz:example"] }
```

This is the rendezvous. A bridge, on binding a channel to a session, calls
`expose_session_on(session_id, login_id)` to add its label; that write syncs to
the daemon, which is watching the registry. The daemon never has to be told about
a session out of band — it _discovers_ exposed sessions from the registry.

Session-DB access is granted by a `DelegatedTreeRef` from the session to the
**agent DB** (installed on attach, the same primitive spawned child sessions
use). Any key with access to the agent DB — the daemon's agent key, the bridge's
`bridge` key — transitively gets access to the session DB. No per-session
tickets.

## Inbound: message → session entry

The sequence shows ordinary Discord text in the direct-owner layout. It does not
describe a Matrix join or command.

```mermaid
sequenceDiagram
    participant U as User (transport)
    participant B as Bridge
    participant S as Session DB
    participant A as Agent DB
    participant D as Daemon

    U->>B: message in room/channel
    B->>B: get_or_create_channel_session(agent, login_id, transport, login_id, channel)
    Note over B,A: on create: bind channel into session DB,<br/>attach owning agent as host,<br/>expose_session_on(login_id)
    B->>S: write Message entry (inbound_user_entry)
    A-->>D: registry sync: SessionRef now exposed
    S-->>D: session sync: new Message entry
    D->>D: register_session + run agent
    D->>S: write Ack, ToolCall/ToolResult, Message (reply)
    S-->>B: reply syncs back
    B->>U: deliver reply (reconciler)
```

Discord's `Handler::handle_message` filters bots, repeated IDs and disallowed users,
handles commands, then charges the ordinary message quota. Guild and DM text take the
same path: `get_or_create_channel_session` uses the login's owning agent and the
Discord channel ID. `inbound_user_entry` becomes a session `Message`, not a
context-only observation.

Matrix's `backfill_joined_room` can bind an ordinary room **at join**, before anyone
asks a question. The live handler routes workspace traffic and commands separately.
For plain text it uses the room ID, not a thread ID: an eligible DM, structured
mention or confirmed group participation can wake the agent. Otherwise it looks up an
existing binding for an observation rather than creating one for that observation.
`Session::add_bridge_input` records the input according to the binding and wake
decision. The Lobby has no session; a ready workspace chat must resolve to its
recorded session.

Transport encryption terminates in the bridge. The Matrix bridge decrypts before its
message handler runs, through matrix-sdk with a persistent per-login crypto store. It
records accepted text as a waking message or observation just as for an unencrypted room, and it
encrypts replies on the way out. Recipient policy follows MSC4153: keys go only to
cross-signed devices. The bridge also requires cross-signed incoming senders. The session DB, peer sync, and model
backend see plaintext either way. See [Encrypted Rooms](../user_guide/matrix.md#encrypted-rooms).

## The daemon registry-watch

The daemon closes the loop in `watch_agent_session_registries`
(`server/build.rs`, with the machinery in `server/exposed_sessions.rs`), run once
at deferred startup. Discovery and acquisition are separate:

1. **One watcher per hosted Agent DB.** It reads exposures at a verified
   snapshot, subscribes with `on_write`, and rechecks the frontier after
   subscribing. The callback provides an initial snapshot and subsequent
   verified frontier changes. The watcher uses them as wake hints and reads
   the latest verified state of that agent's registry. Bursts can coalesce;
   the watcher reports only IDs that became exposed or unexposed.
2. **One acquisition coordinator for the daemon.** It keeps one pending slot
   per session DB ID, even when several agents expose that session. An unrelated
   write doesn't start work or move a retry deadline.
   - A session already local can register without waiting for a network pull.
   - A missing session queues its first pull as soon as it is exposed. A
     separate concurrency limit bounds those pulls.
   - Retryable failures share one timer (5s doubling to 60s per ID). Every
     retry checks local state first, so a tree that arrives by another route can
     be registered without another registry write.
   - A job session, disabled runtime, or explicit policy denial is not retried.
     If the final exposure is removed, its pending retry is discarded. An
     attempt still in flight rechecks the registry before adopting the session.

A transport watch alone is not a runtime claim. Discovery doesn't replace the
individual session DB watches that drive message processing, and unexposing a
session does not tear down an existing watch. On restart the daemon rebuilds the
pending state from the registries; it doesn't persist its retry queue. A new
Agent DB is watched after the next daemon restart.

There is no pinned Eidetica API returning the merged `SessionRef` rows changed
between two verified snapshots. The watcher compares complete lists for just
its own agent. The wire sync error also deliberately hides some authorization
failures as "tree not found". Chaz does not relax auth or try other credentials
to resolve that ambiguity; opaque misses stay on the bounded retry schedule.

On-commit sync setup must succeed before the daemon registers the session.
Incomplete delegated-parent ancestry can temporarily hide its signer from native
discovery even while a previously bound writer still works; the session stays
unregistered and is retried on the schedule, rather than retaining a runtime
without reply sync or with an empty cached extension set.

## Outbound: durable delivery onto the transport

Delivery is the transport-generic `DeliveryReconciler`
(`chaz_core::bridge::delivery`), installed once per **binding** — the
`(transport, login, channel, session)` tuple a bridge routes on. Progress is
persisted per binding in the peer-local `chaz_peer` database (store
`transport_delivery`), so two frontends sharing one Eidetica login keep
independent progress and new bindings cannot attach a second external channel to one session.
Existing multi-binding sessions require explicit migration rather than an
arbitrary choice of reply destination.

A progress record has two parts: `delivered_through`, an Eidetica snapshot of
the session at which every agent `Message` then present had been delivered, and
`entries`, per-row marks (acknowledged chunk prefix, or complete) for rows
delivered since that snapshot.
Unsupported addressed future events are left outside the delivered snapshot so
a newer reader can handle them; no progress mark acknowledges them. A pass reads the session at its current
snapshot, treats rows present at `delivered_through` as shown, sends the
remaining agent messages in order, and writes a mark only **after** the
transport acknowledged each chunk. When a pass ends converged, the snapshot
advances and the marks are cleared, so the record stays bounded by in-flight
work rather than session length. Rows are identified by their Eidetica table
row key, which sync preserves; timestamps and content are not identity.

Startup and reconnect reconcile against the record: a reply the executor
committed while the bridge was down is delivered on the first pass, and a
chunk prefix acknowledged before a crash is not re-sent. A binding with no
record starts with no acknowledged progress. An upgrade from a pre-progress
bridge can therefore repeat existing agent messages, but it cannot silently
discard a response committed while the bridge was offline. A failed send stops
the pass in order and schedules a bounded-backoff retry (1s doubling to 60s)
that does not wait for unrelated session activity; a later session write also
triggers a pass.

Every chunk carries a stable idempotency key derived from its binding, row, and
index. Matrix sends it as the event transaction ID and Discord as an enforced
message nonce, so a chunk repeated after a lost acknowledgement is collapsed by
the transport within its deduplication window. Outside that window — a
long-dead process, or a transport that cannot deduplicate — the repeat is
visible. Delivery is at-least-once; nothing here claims exactly-once external
delivery. The only transport-specific part is the `send` closure.

## Matrix feedback on a delivered reply (design)

If two people react 👍 to a reply in a thread, the next addressed message in
that thread is an opportunity to show `👍: 2` alongside that reply. The
reaction itself requests no turn. If context selection drops the reply, the
model should see neither the count nor a reminder that there was a reply.

**Where the link is missing today.** `bridge_reply_for_turn` checks the turn's
source, attachment and login owner. The daemon commits the final `Message`
with `routing.outbound_id` and an `Outbound` event whose destination has that
same Chaz-generated ID. `DeliveryReconciler` sends chunks under stable Matrix
transaction IDs. `RoomTarget::send_with_transaction_id` gets the actual event
ID back, but `send_response_chunk` discards it. The receipt's
`routing.reply_to` confirms the **Chaz** ID after the final chunk; it cannot identify
what someone reacted to. `handle_approval_reaction` knows Matrix event IDs for
approval prompts only.

**Bind at send, observe in the bridge.** Carry the outbound identity into the
Matrix send callback. Keep the acknowledged native event IDs on the current
route, paired with the unique owning agent's final row via `outbound_id`.
Require the complete delivery and its receipt before using feedback. Repeated
acknowledgements for the same chunk and event ID are idempotent; conflicting
IDs invalidate the binding. Chunks of one reply share one target. Neither
text, timestamps, transaction IDs nor “the last bot message” identify a target. An explicit tool send without a
paired final, a prompt, a notice, an old reply with no native binding, or a
partial/ambiguous send is ineligible. Failure to track feedback must never
retry an otherwise successful send.

Keep this index and its live contributions in memory. A reaction must be an
original `m.annotation` to a tracked event, in the joined room of that login.
Apply the login's live sender rule (including bot exclusion), workspace and
exact `ChannelRoute` checks. Take the thread from the sent event's binding,
not the reaction sender's choice of thread. A shared plaintext room is not
permission to import its totals: count only live events that pass these
ingress checks. Ignore encrypted or unknown encryption state in this first
version: a plaintext annotation or imported key is not evidence that a device
could read the encrypted reply. Don't look up members, keys or old relations.
Keep the existing approval path separate; ✅ on a normal reply is data, not an
approval, and no prompt reaction contributes to feedback.

Use a fixed emoji vocabulary (👍, 👎, ❤️, 🎉, ✅, ❌; accept the optional emoji
presentation selector). Count distinct authorized senders per key per reply,
not deliveries. Keep event IDs locally so replay is idempotent and a redaction
removes just its contribution, even if two chunks received the same emoji
from the same sender. Honor room-version redaction targets, including removal
by a moderator; a redacted target becomes ineligible. Remember removed IDs
for the lifetime of the binding, including a removal delivered before its
add. Bound these tombstones too: on overflow forget the bindings that would
need the discarded IDs to distinguish replay. Keep up to 32 recent replies
per login for one hour from send, with at most 16 chunks and 64 contributions per reply. Drop an expired, evicted or
overflowing reply as a unit rather than presenting partial totals. Discard
uncertain state on a sync gap, leave/rejoin, detach/rebind, session change,
`!chaz clear` or bridge restart. The clear marker is also a feedback cutoff;
it needn't delete the Chaz transcript. A late send or retry from before the
cutoff cannot re-register an old target. No reconstruction from history.

**Freeze with the next addressed input.** Use the normal message handler,
after command, duplicate, rate, workspace and channel checks. A DM, mention
or managed-thread input that would already wake the agent qualifies; ambient
participation alone does not. Match login, actual timeline or thread root,
route generation and session DB. In particular, an unmanaged thread message
can route as room-wide text today; it must not collect main-timeline feedback.
Put only changed nonempty counts and their final-row references in optional
routing metadata on this `Message`, not in its body or a separate session row.
`Session::add_bridge_input` must discard the metadata if it downgrades the
input to an observation. Default missing metadata to no feedback; validate the
bounded shape before use and never interpret free-form reaction text.
Serialize sampling with observed additions/removals; consume changes only on
successful addressed input commit. A removal observed
before this cut reduces the count; removing the last contribution means no
annotation. A later removal affects future samples, not this input, even if
the daemon hasn't made its call yet. A failed write does not consume changes.

The snapshot goes through the **existing session DB**, the channel between
the bridge and daemon. Anyone who can read that DB, including a later share
recipient who was never in the room, can inspect the accepted count and its
reply reference even if the model's context later omits that reply. Matrix redaction cannot recall that copy or a provider
request. No reactor ID, raw annotation, redaction log or native event index
belongs in the snapshot. The cap on the bridge cache is not a retention limit
on accepted inputs. Session read access never authorizes a Matrix read.

**Render from the selected request, not the room.** The daemon reads
`turn_context_view_at` for the executing request, the configured context
strategy selects items, and the runtime derives a request for each model call.
Use only that request ID's snapshot for its owning agent on the same current
attachment. Decorate the request copy of the selected `matrix_reply` envelope
with a typed count map, e.g. `"reaction_observation":{"👍":2}`. Keep its
`body`, role, native provider output and the user's input text unchanged. Join by the selected
final's row ID, not the outbox copy or a body match. A summary, pruned item
or unproven projection gets no decoration. Use the row IDs in the aligned
`ContextSource` list after compaction. Skip decoration if a rewriting
projector is in the chain: it need not preserve those coordinates. Keep the
existing complete-request budget check; omit optional feedback rather than
dropping history to fit it. Retries of a call use its frozen request. A later
turn doesn't re-render the old input's snapshot. No `/print` badge, separate
user utterance, tool, prompt instruction or wake decision.

This uses the shipped legacy session-entry path. An absent field means no
feedback; old readers may ignore the extra routing field. The
[ConversationStore](../architecture/sessions.md#conversationstore-v1-reads-and-fenced-writer-fixtures)
can read signed representations at an observed frontier, but its fenced
writers are fixtures, not the production Matrix ingest or outbox. A future
writer would need to bind an observation to the selected representation and
accepted input. Don't edit an old representation, fabricate a prepared call,
or enable a Store migration for this feature.

### Cases that distinguish feedback from a new turn

- In two threads with identical assistant reply text, react ✅ to the first
  reply, then redeliver the same event. With an approval prompt still open,
  there are no new model requests, bot posts or approval decisions. An
  addressed message in the second thread gets no feedback. The next addressed
  message in the first gets `{"✅":1}` on exactly its selected reply. The
  subsequent turn without a change gets none.
- Two authorized people react 👍 to one reply. Redact one reaction before
  the next addressed input commits: that input carries `{"👍":1}`. Redact
  the other after commit but before the daemon runs: the accepted input still
  yields one. The following turn has no annotation. The reacting users' IDs
  appear in neither the snapshot nor the label.
- Exclude the target from selected history while retaining the addressed
  input. The request still contains that user's original message, but no
  feedback or resurrected reply. A stale event after clear/rebind and a
  reaction from a non-allowed room member likewise supply no feedback.

## Tool approvals over the session DB

This is the one place a dumb bridge has to carry information _from_ the runtime
_to_ a human and back. In the in-process model the runtime sent an
`ApprovalExchange` over an mpsc to a co-located bridge; with the agent on a
different peer, that channel is gone. Approvals ride the session DB instead.

### The two control entry types

Two `EntryType`s carry the protocol, correlated by a `request_id` (a UUID):

| Entry              | Written by | Content (JSON)                                                                            |
| ------------------ | ---------- | ----------------------------------------------------------------------------------------- |
| `ApprovalRequest`  | daemon     | `ApprovalRequestPayload { request_id, tool_name, risk_level, arguments_display }`         |
| `ApprovalDecision` | bridge     | `ApprovalDecisionPayload { request_id, decision }` (`approve` \| `deny` \| `approve_all`) |

Both are **control entries**. They do not enter model context, start a turn,
or get sent by the reply reconciler. The approval watcher handles them instead. The
builders, parsers, and scan helpers are transport-generic, in `chaz_core::bridge`
(`approval_request_entry`, `approval_decision_entry`, `parse_approval_*`,
`resolved_decisions`, `unrendered_approval_requests`).

### The flow

```mermaid
sequenceDiagram
    participant RT as Runtime (daemon)
    participant PX as Approval proxy (daemon)
    participant S as Session DB
    participant B as Bridge
    participant H as Human (transport)

    RT->>RT: tool needs approval → request_approval(info)
    RT->>PX: ApprovalExchange (over approval_tx)
    PX->>S: write ApprovalRequest { request_id }
    Note over PX: track pending[request_id] = decision oneshot
    S-->>B: ApprovalRequest syncs over
    B->>H: render prompt (🔒 tool/risk/args), seed ✅/❌/⏭
    H->>B: react ✅ / or `!chaz approve`
    B->>S: write ApprovalDecision { request_id, decision }
    S-->>PX: ApprovalDecision syncs back
    PX->>PX: resolved_decisions → match request_id
    PX-->>RT: resolve oneshot → ReAct loop continues
```

The runtime is **unchanged**: it still calls
`security.request_approval(info)`, which sends an `ApprovalExchange` over
`SecurityContext.approval_callback` and blocks on a oneshot. The only new wiring
is _what consumes that channel_. For a bridge-exposed session,
exposed-session registration hands `register_session` an `approval_tx` produced by
`spawn_session_db_approval_proxy` (`server/approval_proxy.rs`) instead of `None`.

The proxy runs two tasks per exposed session:

- a **requester** that, per `ApprovalExchange`, records the pending oneshot
  (keyed by `request_id`) and writes the `ApprovalRequest` entry;
- a **resolver** driven by an `on_write` watch on the session DB that, on each
  write, scans `resolved_decisions` and completes any pending oneshot whose
  `request_id` now has a decision.

On the bridge side, `attach_approval_watcher` (installed alongside the
reconciler) watches the session DB, renders each `unrendered_approval_requests`
entry to its room/channel, and records a pending map from the posted message id
to `(session_db, request_id)`. A reaction handler (Matrix `add_event_handler` /
Discord `reaction_add`) or the `!chaz approve|deny` verbs look that up and call
`write_approval_decision`, appending the `ApprovalDecision` entry.

### Fail-closed

Every failure path denies — a bridge-exposed session never auto-_approves_:

- **No callback**, **closed request channel**, or **dropped reply** (for example,
  when the proxy cannot write the request) → the runtime records that the
  approval channel was unavailable. Only an explicit denial reports `Deny`.
- **No decision within the request's ceiling** (default 300s) → the daemon
  resolves the slot as `TimedOut`, which is not an approval. This keeps a down or
  silent bridge from hanging the ReAct loop forever.
- **No live bridge at all** → the request entry sits unanswered and times out.
  Until 4b, exposed sessions denied _silently_; now the outcome is visible as a
  `TimedOut` decision entry beside its request.

The client TUI reads the unavailable-channel result from the synced transcript;
it does not route approvals back to the daemon. Provider-owned approvals are a
future alignment point, not part of this result reporting path.

#### One clock, and it is the daemon's

The daemon reads `approvals.timeout`, stamps each request entry with its own
`timeout_secs`, and on expiry writes the `TimedOut` decision itself. **No bridge
compares a clock at any point.** It uses the ceiling only to render the window to
a human ("expires in 5 minutes"), and it learns the outcome the way it learns
everything else — by reading the session.

This matters because eidetica entries carry no time of their own. Every timestamp
in a session is one peer's wall clock written into an application payload, so a
bridge deciding "is this late?" would be comparing the daemon's clock against its
own, and on a split deployment those drift. A bridge that guessed early would
silently discard a human's answer.

So a bridge never guesses. It writes the answer it was given, and correctness
comes from resolution instead:

- Before writing, it checks whether the request already has a decision. If the
  daemon closed it, the bridge says so in the channel rather than writing.
- If it loses that race and writes anyway, nothing breaks. `resolved_decisions`
  treats **`TimedOut` as absorbing**: the daemon writes it only after claiming
  the pending slot, under the same lock a landing decision takes, so a `TimedOut`
  entry existing is equivalent to "the runtime was told `TimedOut`". Whatever
  else is written for that request, in any order, resolution names the outcome
  the daemon acted on. Among ordinary answers the first one stands, since the
  daemon took whichever reached it first.

Entry order in the tree is deliberately not the tiebreak — the entry stamped
earliest is not necessarily the one that arrived first.

So the worst case of any bug or outage is a denied tool, never an unsupervised
one. `auto_approved_tools` / `tool_policies.*.approval` still govern which tools
ask in the first place (see [Security → Tool Approval](../user_guide/security.md#tool-approval)).

## Invariants and gotchas

- **`on_write` also sees synced changes.** A verified frontier change from
  another peer wakes the registry watcher and the approval resolver just as a
  local commit does. Pending callbacks can coalesce; they aren't a write log.
- **Watchers don't write decisions.** The proxy's requester is driven by the
  runtime channel, not the watch. The bridge writes a decision from the
  reaction handler, not from the request watcher.
- **`request_id` is the only correlation.** The proxy's pending map and the
  bridge's pending map are independent; they agree only via the `request_id`
  carried in both entries. The session-DB entry id is _not_ used.
- **The `seen` set prevents re-rendering, not the decided set prevents
  re-resolving.** A bridge tracks already-posted `request_id`s so a churning
  session DB doesn't re-prompt; the proxy's pending map is the dedup for
  resolution (a resolved `request_id` is removed, so a later decision write is a
  no-op).

## Code map

| Concern                          | Where                                                                                                          |
| -------------------------------- | -------------------------------------------------------------------------------------------------------------- |
| Agent-loop gate                  | `BuildOptions::local` (`server/build.rs`) → `Server::new` (`server/mod.rs`)                                    |
| Session registry / `exposed_on`  | `agent_db.rs` (`SessionRef`, `register_session_ref`, `expose_session_on`)                                      |
| Transport bindings               | `session::transport` (`bind_transport`, `transport_bindings`)                                                  |
| Channel→session lookup           | `session::transport` (`get_or_create_channel_session`, `find_channel_session`)                                 |
| Daemon registry-watch            | `server/build.rs` (`watch_agent_session_registries`, `RegistryAcquirer`), `server/exposed_sessions.rs`         |
| Outbound delivery                | `chaz_core::bridge::delivery` (`DeliveryReconciler`, `DeliveryStore`, `DeliveryBinding`)                       |
| Bridge process startup           | `chaz_core::bridge::process` (`connect`, `bring_up_login`, `BridgeGeneration`), `instance::supervise_service`  |
| Approval entry types + helpers   | `session::EntryType`, `chaz_core::bridge` (`approval_*`, `resolved_decisions`, `unrendered_approval_requests`) |
| Approval proxy (daemon)          | `server/approval_proxy.rs` (`spawn_session_db_approval_proxy`)                                                 |
| Approval render/capture (bridge) | `attach_approval_watcher`, `handle_approval_reaction`, `resolve_pending_approval` in each bridge crate         |
| Matrix workspace rooms           | `chaz-matrix-bridge` `bridge::workspace`; see [Matrix Workspace](./matrix_workspace.md)                        |

## See also

- [Transport Bridges](../user_guide/bridges.md) — operator setup, config, the
  ticket/approval bootstrap
- [Session Messaging Primitive](./session_messaging.md) — the entry-write →
  callback invocation model these bridges build on
- [ReAct Runtime](../architecture/react.md) — where the approval gate sits in a
  turn
- [Security](../user_guide/security.md) — approval policy, capability grants
- [Session Sharing](../user_guide/session_sharing.md) — the ticket/delegation
  primitives the peers use to reach each other's DBs
