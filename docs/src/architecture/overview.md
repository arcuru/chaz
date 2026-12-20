# Architecture Overview

Chaz is structured as a layered system: bridges handle transport concerns, the server coordinates agent execution, and the runtime runs the ReAct loop.

Each process obtains its Eidetica `Instance` from the shared connector. A
direct connection owns its backend; a `unix://` connection logs into an
independent Eidetica daemon. That ownership axis is separate from the explicit
`execution: executor | client` role: only executors install model/tool and
routine-driving runtime, while clients retain observation, submission,
approval, discovery, and native data operations. Long-lived service executors
replace a failed connection only after tearing down the complete prior Chaz
runtime, then rebuild hooks and reconcile durable request state.

`instance::supervise_service` borrows the caller's installed generation. The
caller must signal shutdown and keep awaiting supervision. The daemon and
service bridges share that signal with `ServiceStartup` because supervision
awaits each rebuild directly. Dropping either future can interrupt cleanup
or discard a candidate that already started background tasks.

The liveness probe is a read with a deadline (`SERVICE_READ_DEADLINE`);
expiry is a typed
`ConnectError::Unresponsive` generation fault, not a transient disconnect,
because one ordered service connection cannot make progress past a stuck
response. For cold daemon startup and service rebuilds, `ServiceStartup`
bounds the pre-login open (socket connection, handshake and instance metadata
read) with the same deadline. A deadline or shutdown drops that unfinished
open and closes the socket; no login or data write has started. An immediate
transport error still follows the normal reconnect backoff on a rebuild.

After open, `ServiceStartup` probes during login and runtime construction,
including catalog reads and bridge login publication. These phases share one
shutdown listener with supervision. The deadline bounds each probe, not the
entire login or build. A plain transport EOF is transient whether the build or
the probe sees it first. If the probe wins, the guard fences any existing
runtime, retires the connection, and drains the build, discarding any late
login or abandoning any late runtime before returning. Shutdown takes priority,
and a non-transient build error is preserved. Startup recognizes socket loss
from login, native Eidetica errors from catalog reads, and the registry's
read-only root reference lookup, including calls released by retirement.
Rejected credentials, unusable root references without socket loss, protocol
errors surfaced as such (for example during handshake), and unrelated I/O
failures do not qualify. After the handshake, Eidetica reports loss of its
socket reader, including a frame read or decode failure, as `ConnectionAborted`;
Chaz treats that as a disconnect. Root initialization errors are not retried:
creation or reference writes may already have committed. Cold startup returns
the error to its caller. During a rebuild, a disconnected candidate that was
never installed can be retried with bounded backoff. A final probe before
handing off the built candidate catches disconnects hidden by best-effort
discovery; it does not re-arm recovery. Probe timeout still latches a terminal
fault. Retirement cannot roll back started writes; supervision does not
resubmit them.

On an ordinary disconnect, supervision retires the socket first, then runs
replacement shutdown before trying to reconnect. In contrast, requested
shutdown of an installed runtime keeps the connection available for
database-backed shutdown hooks and continues to probe while cleanup runs. If
the service fails during that cleanup, supervision fences and retires the
connection, then drains the same cleanup without restarting it. For an
installed-generation fault, supervision instead fences first (stops admission
and requests cancellation of owned tasks), then calls Eidetica's
`RemoteConnection::retire` so every clone is closed and pending callers settle
with native errors. Cancellation is cooperative: an already running poll can
continue until it yields. `ServiceGeneration::abandon` then joins that work
and deregisters sessions locally, skipping database-backed shutdown hooks.

A second disconnect of an installed generation is terminal until a successful
probe started after `ServiceGeneration::reconciled` re-arms recovery. For a
bridge this means the server's startup gate is open and its first resident
adoption scan has settled, not that every transport has finished starting.
If a Matrix workspace startup read reports socket loss before the probe does,
it counts against the same recovery limit. Malformed records, identity
mismatches and unrelated transport errors still end the bridge without a
rebuild. A terminal service fault leaves supervision quiescent until an
explicit stop rather than restart cycling.

Discord hands ordinary messages to the parent runtime after filtering and
quota checks. One admission covers channel creation, binding, host registration,
publication, delivery setup and the inbound entry write. A shared command also
drains its channel lookup or creation, not the command itself. A healthy stop
rejects new work and waits for admitted writes even if Serenity drops the
callback. The next message reuses the published session. A service fault can
still interrupt writes: lookup only finds sessions exposed on this login. It
cannot repair an unpublished session or replay a missing message.

Discord serializes each poll of a reply, prompt, reaction or delivery retry
with the generation fence. Text and reaction callbacks hand approval decisions
to the parent runtime before removing a pending prompt. Canceling a callback
can suppress its reply but cannot cancel an admitted decision. Shutdown waits
for those decisions, registrations and delivery progress writes to settle. It cannot
retract requests already submitted to Discord. An unacknowledged chunk stays
pending for the replacement, which uses the same nonce.

The offline Discord tests exercise callbacks and the send fence against local
HTTP, not a live gateway. Their short listener timeout checks for another
request during that interval, not that no request can ever be sent.

## System Diagram

```mermaid
graph TD
    subgraph "Frontends and transports"
        MG[Matrix or Discord bridge]
        TG[Local TUI or CLI]
    end

    subgraph Server
        SV[Server<br/>on_write callbacks]
        SR[SessionRegistry<br/>peer-local routing and catalog]
    end

    subgraph "Agent Runtime"
        RT[ReAct Loop<br/>runtime::execute]
        TS[Tool System<br/>ScopedTools + ToolPolicy]
        LLM[LLM Backend<br/>OpenAI-compatible]
    end

    subgraph Storage
        EI[(Per-session DBs<br/>entries + meta)]
        LA[(Living Agent DBs<br/>config, memory, meta, history)]
        MB[(Memory Bank DBs<br/>shared memory)]
        CG[(chaz_group DB<br/>peer-local: routing, names, catalog)]
        CP[(chaz_peer DB<br/>peer-local: credentials,<br/>defaults, schedule state)]
        HI[HostedIndex<br/>in-memory cache<br/>built from user.databases]
    end

    MG -->|write SessionEntry| EI
    TG -->|write SessionEntry| EI
    EI -->|on_write| SV
    SV -->|spawn agent task| RT
    RT <-->|tool calls| TS
    RT <-->|LLM calls| LLM
    RT -->|write response| EI
    EI -->|addressed BridgeEvent| MG
    EI -->|callback| TG
    SV --> SR
    SR --> CG
    TS --> CP
    SV --> HI
    HI -.->|classify by meta.kind| LA
    HI -.->|classify by meta.kind| MB
```

**Three peer-local layers, none synced:** `user.databases()` (eidetica's catalog of every DB this peer holds keys for) is the source of truth for "which DBs do we host"; `HostedIndex` is an in-memory cache derived from it at startup; `chaz_group` holds local routing, name indices and the session catalog; `chaz_peer` holds credentials, peer defaults and runtime bookkeeping. The registry opens the two bookkeeping DBs by ID from references in the login's Eidetica Account (see [Finding the registry's roots](sessions.md#finding-the-registrys-roots)). Sync-ful state lives in per-session, per-agent, and per-bank DBs.

## Key Components

### Bridges

Clients and transport bridges exchange messages through session databases. They:

- Write user messages as `SessionEntry` records to the session DB
- Register `on_write` callbacks to detect agent responses
- Deliver responses to their transport

Matrix and Discord are separate binaries. Local TUI and CLI live in the main binary. Transport adapters use the session attachment and reply-routing contract, not a UI callback from agent code.

**Design stance — a bridge is a transport, not a CLI mode.** Matrix in particular is "expose this session to a room," not "run chaz in matrix mode."

The CLI surface picks how this process is driven, and nothing else. `chaz` opens the TUI; `-p` runs one turn and exits; `cmd` runs one `/command` and exits; `daemon` runs the peer with no user interface at all, for systemd, containers, and tests that cannot supply the TTY the TUI's raw mode needs. Transport bridges are not modes here — they are separate binaries (`chaz-matrix`, `chaz-discord`) running independently. Direct-owner bridges hold their own keys and reach an agent's database through an access ticket; service-client bridges share the Eidetica daemon's login and do not use tickets. A bridge and a TUI can be up at once, driving the same hosted session through sync or the shared service. One bridge process serves each login, and a login belongs to exactly one agent, declared in that agent's `type`-tagged `logins:` list.

**Multi-agent rooms under the login model (interim).** A login is one agent's real Matrix account, so a room is owned by exactly one login/agent. When other agents participate in that room (e.g. a human `@mention`s one, or the host routes to a guest), their messages egress through the owning agent's single MXID, prefixed `[AgentName]` so readers can tell speakers apart; the owning agent speaks plain. This is the best a normal login can do — one account can only present as itself. It has two known sharp edges: (1) `/agent host` can point the default responder at a non-owner agent, which then answers `[prefixed]` through the owner's MXID — keep host = owner to avoid the confusing mismatch; (2) joining two chaz logins into the _same_ room gives each its own per-`(login_id, room)` session, i.e. parallel conversations — don't; use one login per room plus `@mention` for guests. Chaz does not provide a separate Matrix identity for each agent in this layout.

**Source**: `crates/bin/src/bridge/` (TUI and CLI), `crates/matrix-bridge/` and `crates/discord-bridge/`

### TUI backend boundary

The terminal owner draws the first frame before starting the connector and
runtime builder.
An owned, supervised startup worker uses the connector capabilities and
`BuildOptions`, including targeted service-client loading and the executor
startup gate.
A named launch resolves and hydrates its session in that worker; the UI holds
only a local draft/loading label until a real database-backed tab is ready.
It does not fabricate a session handle or submit the prefilled prompt.
On exit, including terminal input/draw errors, restoration precedes joining
construction and launch work; only the connection-read phase is cancellable.
The initialized runtime then enters the existing reconnect-generation loop.

The TUI's input routers and completion application are synchronous. They mutate
`App`/`Tab`, enqueue accepted actions, or request presentation reads; storage
awaits belong to owned workers. One bounded FIFO preserves accepted command and
message order. Each completion carries its original session/tab incarnation and
navigation generation, so data can reach a background tab without moving local
focus or touching a closed/reopened view. Admission backpressure retains
unaccepted drafts rather than dropping input.

Presentation reads coalesce per tab/kind, retain last-good values on error, and
supervise timeouts/panics/cancellation. Writes are not rollback-safe: their
deadline warns without cancelling or starting a successor, and uncertain
outcomes are never automatically retried. Tab-close cancels its reads and
observation/approval forwarder, not an already accepted write. The terminal
owner restores the terminal on exit/error/unwind; caught background panics do
not restore a live terminal.

A service-connected executable gives the TUI ownership of its `BuiltServer`.
Transport loss stops new backend admission and cancels presentation work while
keeping cached views/drafts. After accepted actions settle, one owned worker
shuts down the old runtime before using the existing connector/build path to
replace it. Fresh handles apply only to still-existing tab incarnations,
independently of snapshot/status hydration. Failed per-tab opens or observations
retry on the healthy generation with an owned ticketed read; they do not reconstruct the
runtime or replay accepted writes. Presentation failures retain last-good caches.
Catalog completions validate their generation before releasing task ownership.
Defaults edits capture selected row identities and apply semantically against
ordered worker state, not stale UI replacement snapshots. A health-read timeout
is not itself proof of transport loss, and runtime replacement does not replay
UI actions. See
[background refresh](../user_guide/tui.md#responsiveness-and-background-refresh)
for pending, failure and exit behavior.

Job overview reads have an owned generation ticket; disconnect invalidates it
before replacing read ownership. Observe-only job tabs use the same per-tab
refresh slots and reconnect through the existing Write-authorized job opener,
not ordinary session registration. Accepted steering publications use the FIFO;
uncertain request IDs survive tab closure for the client lifetime. Transcript
cache invalidation includes local observer-detail toggles and input receipts.

### Server

The callback-driven server watches session databases and reconciles durable
turn requests:

1. An executor server calls `register_session` to set up `on_write` callbacks;
   a transport-only client can watch a session without claiming execution
2. Registration pairs a snapshot catch-up with the callback, so requests that
   arrived before the observer attached are considered too
3. A non-agent `Message` or `Directive` is selected from the queued request
   rows, then the executor records an attempt before spawning an agent task
4. The agent commits its final response or error entry with attempt completion;
   a queued later request is then eligible to run

Per-session serialization ensures one local executor task runs at a time. The
durable attempt relation prevents a completed request from running again after
restart, but it is not distributed fencing or an exactly-once guarantee for
external effects. See [Session Model](sessions.md#durable-turn-recovery).

`spawn_agent` prepares a delegated child session with one Directive before publishing its DB ID to the watched catalog. The executor then validates parent authority, pins inherited limits and accepts that same child before running it; `spawn_worker` remains a separate Worker-template path (synchronous by default).

**Source**: `crates/lib/src/server.rs`

### Agent configuration: accepted bundle and local projection

Agent configuration is synchronized data with an explicit filesystem editing interface. It is separate from session history and from peer/provider configuration in the global YAML. The [operator guide](../user_guide/agents.md#the-agent-db-decides) gives the editing procedure; the implementation has three boundaries:

1. **One coherent DB value.** `AgentDbConfig` stores typed settings and `PromptSources` in the same serialized value in the Agent DB's `config` DocStore. A read cannot combine a setting from one committed revision with source text from another. The bundle retains individual normalized relative paths and UTF-8 texts, not just an assembled prompt or a pointer into unsynchronized `chaz_peer` storage. Parent and worker runtime prompts are derived from this accepted snapshot. Extension prompt augmentation remains a later context-assembly step.
2. **One trusted update path.** `server/agent_config.rs` serializes each agent's operator updates, explicit imports and projection. Scalar/inline edits reuse accepted source texts; only an explicit source-list import or full folder reload reads files. `AgentDocument` defines the replacement scope, excluding identity, bookkeeping and unrelated resource state. Reload parses/validates metadata, nested fields and every referenced source before the DB write. Key/ownership and attenuation checks remain in place; the model query surface gains no mutating command.
3. **Recoverable, peer-local projection.** `AgentFolders` exports `agent.yaml` and source files under a local identity-derived directory. A file lock serializes trusted processes using that root. The deterministic projection identity hashes the sorted document/source representation, not the entire DB tip. Existing DB notifications therefore catch local and synced configuration changes without memory/history writes clobbering local drafts or creating a DB feedback loop. Projection itself writes no Agent DB data.

The default executable setup supplies a writable local root; library servers do not implicitly write to the user's home. Roots, file locks and `.projection.json` stay local to the filesystem. The journal records the full agent identity, last completed content identity, managed files and pending projection. An unrelated directory or untracked target-file collision is refused rather than adopted.

#### Import and projection are different failure domains

The DB commit and filesystem writes are not one atomic transaction. After acceptance, the runtime uses the new DB configuration even if outward projection fails. The projector persists pending intent, preflights targets, atomically replaces individual files, removes only obsolete tracked sources, and marks completion last. `/agent project` retries outward using the latest accepted DB state. Reload refuses an incomplete or behind-DB projection rather than consuming a half-written folder. No recovery path imports stale files automatically.

Startup subscribes to Agent DB notifications before reading/projecting the latest config. When the completed config/source identity is unchanged and no projection is pending, it leaves local drafts untouched, including invalid YAML. Changed accepted data or a pending journal triggers outward projection. There is no file watcher and no import on restart.

Opening a TUI client tab hydrates from the accepted DB and queues projection for its attached agents on the existing per-agent config watchers. The tab does not wait for the local folder lock. The watcher still takes the same locks and reads the latest DB revision after acquiring them.

Hosted agents are registered from accepted DB configuration before the turn gate opens. Executor startup, session opens, and complete-index discovery queue exports on the per-agent watchers. A held lock delays that agent's export, not other agents' exports or turns.

A legacy agent still needs its one-time migration before it can run. The session wake loop parks its affected sessions before starting their turns and continues processing other sessions. One migration task per Agent DB re-wakes those sessions only after a read confirms accepted migrated configuration. The ordinary turn preflight then rechecks the request and execution authority. Scheduled turns and already suspended waits have their own tasks and can wait there. After about a second Chaz reports the migration hold and names the lock file; the notice does not cancel migration. Explicit import (`/agent reload`) and repair (`/agent project`) keep their serialized waits. A one-shot process can exit before a background export finishes; the next start queues it again.

Legacy migration is the one-time DB-format transition, not routine projection: it preserves the saved effective parent prompt exactly, retaining original fragments only when they reproduce it. Otherwise it stores the saved text as a verbatim source. Missing saved content or unrecoverable worker sources blocks migration without replacing legacy data. Execution on a folder-configured peer refuses an unmigrated agent instead of guessing a prompt. All configuration-writing peers must be upgraded before using bundles; rolling back binaries does not revert synchronized data.

The model-facing host separately denies direct file-tool writes to the managed root and aliases. This does not isolate native same-user shell or trusted extensions; see the [security boundary](../user_guide/security.md#agent-configuration-is-operator-owned).

**Source**: `crates/lib/src/agent_bundle.rs`, `agent_folder.rs`, `agent_db.rs`, `server/agent_config.rs`, `agent.rs`, and `tool_host.rs`.

### Runtime

The ReAct loop (`runtime::execute`) drives agent reasoning:

1. Build context from session history
2. Call LLM with tool definitions
3. If the LLM returns tool calls: check approval, execute with timeout, scan for leaks, feed results back
4. On a final response, complete the turn; otherwise continue the tool loop subject to cancellation and runtime guards

The runtime emits `RuntimeEvent`s (ToolCall, ToolResult) via an optional event sink for audit trail logging.

**Source**: `crates/lib/src/runtime.rs`

### Session Model

Each conversation is an eidetica `Database` containing a `Table<SessionEntry>` (history) and a `DocStore` called `meta` (session config: name, agent, model, role, backend). Sessions are identified globally by their DB root ID. The `SessionRegistry` holds index stores only: `sessions` and `session_names`; External attachments live in each session DB and permit one publishable transport/login/channel; TUI stays a local interface.

See [Session Model](sessions.md) for details.

The Matrix bridge creates or reuses a room session on join without importing
the room's history. `bridge/bootstrap.rs` checks membership and stores join
checkpoints as metadata. `bridge/history.rs` keeps a one-page window of
pre-join event IDs for sync replay suppression, independent of message
timestamps. Older text is available through the [opt-in history tool](../user_guide/matrix.md#search-and-read-older-room-messages-on-demand): `bridge/history/on_demand.rs` serves bounded pages up to the visible clear,
prior leave, previous join checkpoint, or room start. It does not insert the
returned text into the transcript as messages.

### Tool System

Tools implement the `Tool` trait (descriptor + execute). `ToolPolicy` controls risk level, approval requirements, and timeouts. `ScopedTools` provides per-agent tool visibility with transitive narrowing.

Tools access system resources through the `ToolHost` trait. `NativeToolHost` enforces grants in-process. This is not a sandbox for native extensions.

See [Tool System](tools.md) for details.

## Source Layout

```text
crates/lib/src/
  config.rs            Peer config, backend settings and security policy
  types.rs             ConversationId
  util.rs              Shared utilities
  agent.rs             Agent definitions, AgentRegistry, spawn permissions
  agent_db.rs          Living Agents — AgentDb (config/memory/meta/history/memory_banks/skills/schedules stores)
  agent_bundle.rs      Scoped agent document, synchronized prompt sources, validation and exact-preserving migration
  agent_folder.rs      Peer-local identity-bound folders, projection journal and outward recovery
  server/agent_config.rs Operator update/commit/project path and config-notification handling
  memory_bank_db.rs    Standalone Memory Bank DBs (parallel to agent_db)
  skill_bank_db.rs     Standalone Skill Bank DBs (parallel to memory_bank_db)
  db_kind.rs           meta.kind + display_name markers on entity DBs
  hosted_index.rs      In-memory peer-local pubkey/name → DB cache, built from user.databases()
  server.rs            Callback-driven server, agent task spawning, home-peer gate, fire_agent_schedule
  runtime.rs           ReAct loop, RuntimeEvent, approval gates, leak/injection scanning, loop detector
  context.rs           ContextBuilder — token-budgeted context assembly (tiktoken), room note + augmentation
  tool.rs              Tool trait, ToolPolicy, ToolRegistry, ScopedTools, ToolProfile, ToolError, RateLimiter
  tool_host.rs         ToolHost trait and native grant enforcement
  grants.rs            Typed capability grants (shell/network/fs)
  error.rs             Error + LlmError (retryable/permanent classification)
  backends.rs          LLMBackend trait, BackendManager, ChatContext
  openai.rs            OpenAI-compatible backend (async-openai byot)
  embedding.rs         Embedder trait + OpenAiEmbedder (for memory/skill semantic search)
  defaults.rs          Built-in runtime defaults
  routine/             RoutineEngine — sleep-until-next driver for cron, interval + one-shot Routines
    mod.rs             Module root + re-exports
    engine.rs          Engine — register/reload/deregister, fire_due, dispatch through ExtensionHub
    types.rs           Routine, RoutineId, RoutineScope (Global/Session/Agent), AgentSchedulePayload
  session/             SessionRegistry, Session, EntryType, SessionMeta
    mod.rs             Public types (EntryType, SessionEntry, AgentRef, SessionMeta) + helpers
    registry.rs        SessionRegistry struct, chaz_group/chaz_peer accessors, session CRUD
    roots.rs           chaz_group/chaz_peer Account references: open, initialize, record
    transport.rs         Session attachment and addressed delivery
    agents.rs          attach/detach + turn-taking resolve_agent (home_pubkey set on attach)
    keys.rs            agent DB helpers, ephemeral keys, user_lock accessor
    usage.rs           Per-session/model/total cost rollups from assistant ResponseMetadata
  commands/            Transport-neutral session commands
    mod.rs             Command, CommandContext, CommandOutcome, dispatch, CoOwnerPermission
    session.rs         /sessions, /info, /name, /description, /share, /sync, etc.
    agent.rs           /agent add|remove|list|host|new|set|delete|share|import|invite|revoke-peer|rehost|home-status
    sharing.rs         /sharing queue handlers (bootstrap requests across agents/banks/sessions)
    extensions.rs      /extensions list|add|remove (session/agent scope split)
  extension/           Extension framework (declaration + per-scope instance model)
    mod.rs             Extension trait, ExtensionHub, install_all, dispatch, activation log
    instance.rs        ExtensionInstance trait, Scope, ScopeCtx, PeerHandles, CapResolver
    caps.rs            CapabilityKind, CapabilityRequest, cap traits (Messenger, MemoryAccess, …)
    agent_state.rs     AgentStateAdmin cap + ScopedAgentStateAdmin
    manifest.rs        ExtensionManifest + validation
    handler.rs         Hook handler traits + InstalledExtension (Global drain target)
    hook_bridge.rs     Adapters bridging instance hook handlers into the fire vecs
    hooks.rs           Per-kind hook trait definitions + HookKind
  extensions/          Built-in extensions (each declares scopes + caps + endpoints)
    mod.rs             all_builtins, BuiltinDeps
    context_report.rs  /context report + one-shot snapshot context tail
    core.rs            shell, compact, spawn_agent, job_status, job_wait, spawn_worker
    fs.rs              read_file, write_file, edit_file
    system.rs          get_time, calculate, describe_tool
    web.rs             web_fetch, web_search (Tavily/Brave/Serper/SearxNG/Kagi + DuckDuckGo fallback)
    memory.rs          remember, recall, list_memory_banks, /memory, recall context tail
    skills.rs          skill tools, /skills, prompt augmentation
    schedule.rs        schedule_add|modify|remove|list|once, /schedule (agent-owned)
    agent_schedule.rs  routine handler running the standalone agent-owned schedule fire path
    mcp.rs             McpExtension — one per configured MCP server
    path_normalizer.rs tool_call hook stripping trailing `/` from path args
    security_warnings.rs tool_result hook scanning for prompt-injection patterns
  tools/               Built-in tool impls (referenced from extensions/* above)
    agent.rs           spawn_agent (submit a hosted Agent job)
    jobs.rs            job_status, job_wait (observe an Agent job)
    worker.rs          spawn_worker (invoke a per-Agent Worker template — no keys, no identity)
    shell.rs           shell execution with allowlist/denylist
    file.rs            read_file, write_file
    edit.rs            edit_file
    web.rs             web_fetch with network policy
    search.rs          WebSearch + SearchBackend variants
    memory.rs          Remember, Recall, ListMemoryBanks (+ shared search_memory helper)
    schedule.rs        ScheduleAdd, ScheduleModify, ScheduleRemove, ScheduleList, ScheduleOnce
    compact.rs         compact — write Summary entry for context compaction
    describe.rs        describe_tool — on-demand tool discovery
    time.rs            get_time
    calculate.rs       calculate (meval)
  security/            SecurityContext bundle
    mod.rs             SecurityContext
    secrets.rs         SecretStore (chaz_peer.credentials backed)
    leak_detector.rs   12-pattern secret scanner
    network.rs         Endpoint allowlisting, SSRF protection
    sanitizer.rs       Prompt injection detection
  mcp/                 MCP integration (stdio + Streamable HTTP)
    mod.rs             MCP server lifecycle
    parse.rs           JSON-RPC framing
    transport.rs       Stdio + HTTP transports
    server.rs          Tool descriptor + invoke
  bridge/              Transport-neutral types, including Bridge and ApprovalExchange
```
