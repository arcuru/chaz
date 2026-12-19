# Extension Framework

The extension framework wires native Rust tools, commands, lifecycle hooks, routines and context endpoints. An extension declares what it can provide; instances publish the actual handlers. See the [operator guide](../user_guide/extensions.md) for built-ins, settings, and activation.

## Author contract

**Live** means dispatched in the current native build, not a stable plugin ABI. Use the public Rust traits in `chaz_core::extension` at the revision you build. Native extensions run as trusted code in the Chaz process. An endpoint's narrow input describes what the host supplies, not what arbitrary Rust in that process can access. Activation, manifests, model tool policy and host grants are separate controls.

### Hooks and registrations

The six drained lifecycle hooks below run inline, in Global registration order, and skip owners outside the hook context's active set. Instance handlers implement `extension::handler::HookHandler*`; the drain adapters consume `HookContext` for dispatch but do not pass it to these handlers. Do not use this API to await UI input. The drain adds no general per-hook timeout or stop polling; notification and result hooks catch panics while polling their futures, not necessarily while constructing them.

| Endpoint / `HookKind`                          | When and in what order                                                                                                                                    | Input → result                                                                                 | Scope, permission and failure                                                                                                                                                                                                                      |
| ---------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `session_start_hook` / `SessionStart`          | Executor registration, after activation is recorded/refreshed and before the watcher/catch-up starts                                                      | No arguments → `()`                                                                            | Global, active owner. Polling panic logged; this isn't an event on every frontend open.                                                                                                                                                            |
| `before_agent_start_hook` / `BeforeAgentStart` | After initial context assembly, before the first model request on a fresh tool-capable path; not on checkpoint resume or the no-tools fallback            | No arguments → `Vec<RuntimeMessage>` appended in handler order                                 | Global, active owner. Polling panic discards that handler's messages. Injections are request context, not new session entries.                                                                                                                     |
| `tool_call_hook` / `ToolCall`                  | After applicable approval and before executing an eligible tool; mutations flow to later handlers                                                         | Tool name, mutable JSON arguments → `Continue` or `Block { reason }`                           | Global, active owner. First block or panic stops the chain and blocks the call. The recorded model call retains original arguments. Current tool visibility and host grants still apply to execution.                                              |
| `tool_result_hook` / `ToolResult`              | After successful tool execution, before output leak scanning; each handler receives the previous result                                                   | Tool name, output string → replacement string                                                  | Global, active owner. Polling panic keeps the previous string. Not called for a denied, timed-out, or failed tool.                                                                                                                                 |
| `turn_complete_hook` / `TurnComplete`          | Enqueued on successful runtime completion before `AgentEnd`; background work serialized per session, then sorted by extension name within the observation | [`TurnCompleteContext`](#successful-turn-observation) → success/error, no replacement response | Global, Agent or Session instance; requires the manifest declaration and rechecks keys and activation. Errors/panics/15-second deadline isolate the endpoint. Originating stop or shutdown cancels the observation.                                |
| `agent_end_hook` / `AgentEnd`                  | Awaited on successful completion or stop of a running turn, not a guaranteed cleanup hook on errors or unloaded waits                                     | No arguments → `()`                                                                            | Global, active owner; polling panic logged. The reply waits for this hook, not for auxiliary `TurnComplete` work.                                                                                                                                  |
| `session_shutdown_hook` / `SessionShutdown`    | Explicit executor deregistration, after pending successful-turn observations for that session are cancelled and joined                                    | No arguments → `()`                                                                            | Global, active owner; polling panic logged. Not a process-exit guarantee and does not evict the instance.                                                                                                                                          |
| `tools` / `Tool`                               | Global registration installs definitions; the runtime invokes the tool only when allowed                                                                  | Tool descriptor plus `ToolContext` and JSON arguments at invocation → tool result/error        | Global, owner-attributed. Session/agent activation, scoped tool visibility, approval, host grants, runtime timeout and cancellation still apply.                                                                                                   |
| `commands` / `Command`                         | Global registration; invoked by the transport-neutral command dispatcher when the user submits the command                                                | Trimmed argument string and `HookContext` → `Text` or `Error`                                  | Global, active owner. Built-in command names are reserved; extension duplicates are first-write-wins. No arbitrary UI callbacks or session-switch return. Client roles install Global command providers only.                                      |
| `routine_handler` (not a `HookKind`)           | On a due fire, awaited serially by the routine engine; it handles rescheduling and failure accounting                                                     | Extension-defined JSON payload → `Result<()>`                                                  | Global endpoint. Global/session/agent routine storage scope is for the engine, not an instance scope or a grant. Fires bypass the session active set. Errors count toward auto-disable. No generic handler timeout or panic isolation at dispatch. |

Declare supported hook kinds consistently on the factory and in its manifest. The declaration lets the host validate and inspect the catalog and select paths such as command-only install or `TurnComplete`. It is not a sandbox permit: the executor's Global drain registers the slots actually returned by the instance.

### Composer UI declarations

Override `Extension::composer_ui` to return a static `extension::composer::ComposerUi`. The host attributes the contribution to the registered extension name; no instance, hook, or capability declaration is needed. A compatible connected TUI discovers this metadata from its own native catalog without instantiating runtime-only extensions. The executor does not project widgets or receive their keystrokes.

Declare a positive `state_version`, an `initial_state` function, and a `validate_state` predicate. State is JSON; the host checks its version, shape (via the predicate), and 4 KiB serialized envelope limit on every read and write. A new session or owner starts with the declared initial state. The initial value is not stored until an accepted shortcut changes it. A version mismatch or corrupt value hides the contribution; it is never interpreted as initial state. This API has no automatic migration. A fork has a distinct state slot.

`project` maps only that state to `ComposerText` (optional plain-text `above` and `below` rows, up to 4 KiB each). `ComposerShortcut` declares a bare function key and maps the same state to a replacement value. Keep callbacks fast, deterministic, and free of I/O or other side effects. The host validates the replacement and projection before committing. Only the reducer's changed state is written; nothing is submitted as chat or sent to the model. Native extensions are trusted Rust, not sandboxed plugins.

The host owns clipping, sanitation, layout, input precedence and conflict resolution. It names owners in collision diagnostics, rejects all claimants to a duplicate chord, and rechecks focus, Write authority, current activation and the binding before committing. A write already in flight is not rolled back on navigation.

Composer projections and actions have separate supervised admission limits from each other and from tab setup. A projection's 10-second deadline includes waiting for a read slot. Actions reserve one slot without queuing and stop waiting after 10 seconds; navigation or expiration retires the precommit focus check without cancelling admitted work or releasing its lock. Retired results cannot update the new focus. Shutdown drains admitted reads and writes after restoring the terminal.

Composer mutations on the same machine under the same OS account use a nonblocking advisory file lock keyed by the `chaz_peer` root. The lock directory is `.chaz-composer-locks` under the effective user's OS account home, independent of `HOME`, XDG settings, Chaz configuration, and the working directory. The home must exist at an absolute path, be owned by the effective user, and not be group- or world-writable. The host takes the lock before opening a fresh state transaction and holds it until commit returns. Reads do not take the lock. Closing the file releases it; do not delete or replace the lock directory or its files while clients are running. This coordinates cooperating local clients, not different OS accounts, hosts, or writers that bypass the composer API. See [Composer widgets and shortcuts](../user_guide/extensions.md#composer-widgets-and-shortcuts) for eligibility and the counter walkthrough.

### Context and capability endpoints

For composed instances, a session instance wins over an agent instance of the same name, which wins over Global when Global is eligible. Manifest `required_capabilities` and `requested_capabilities` are descriptive, not automatically satisfied imports or runtime grants. The host rejects a host-only capability in `provides_capabilities`.

| Owner / API                                                                                | Status and scope                                                        | Input, result, timing and authority                                                                                                                                                                                                                                                                                                                 |
| ------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Host: `SessionRead`, `SessionWrite`, `Settings`, `ToolRegistration`, `CommandRegistration` | Structural vocabulary, not callable capability handles                  | Session access comes from the relevant context; tools and commands publish through `ExtensionInstance`. Settings use the host/context operations, not an imported `Settings` trait.                                                                                                                                                                 |
| Host: `AgentStateAdmin`                                                                    | Callable scoped interface; used by schedule tools                       | Opens permitted agent state under the caller's actual identity and `agent_state_allowlist`, not a manifest's requested `agents` list.                                                                                                                                                                                                               |
| Extension: `prompt_augmentation`                                                           | Live, Agent/Session only                                                | Agent name, recent text and available tools → optional system text during assembly. Active owners in name order; no general panic/timeout wrapper here, and errors/empty results add nothing.                                                                                                                                                       |
| Extension: `context_tail`                                                                  | Live, Agent/Session only                                                | `ContextTailCall` with agent/session/request identity and recent text → optional tail in name order. Requires declaration and current activation; errors, panic and timeout omit the tail.                                                                                                                                                          |
| Extension: `context_strategy`                                                              | Live, composed scope, required                                          | Scoped read-only context, settings, identity and budget → `ContextPlan`. Must match the selected `context_strategy` and be declared and active. Invalid plan, missing provider, error, panic or timeout refuses dispatch. See [Required selection](#required-selection-and-typed-recall).                                                           |
| Extension: `context_projector`                                                             | Live, composed scope, explicit grant                                    | `ProjectionCall` and request copy → replacement model-facing request before each logical call. Conversation grants before full-context grants, each in configured order. Optional failure keeps the previous accepted request; required failure stops the call. No permission or transcript changes. See [Context projection](#context-projection). |
| Extension: `durable_context_contributor`                                                   | Live, composed scope, explicit grant                                    | Scoped selected rows, own state and contributions → batch of conversation text and optional next state before assembly. Host commits and reuses the request receipt; optional failed batches are discarded, while required failure or unreadable state stops dispatch. See [Durable context contributions](#durable-context-contributions).         |
| Extension: `status_segment`                                                                | Live, composed scope                                                    | Agent name → keyed text for frontend display. Refreshed inline on registration/turn assembly and persisted by the host under the publisher's name. Not a model hook; the status refresh does not use the turn's active set.                                                                                                                         |
| Extension: `memory_access`, `messenger`, `extension_cap(TypeId)`                           | Callable through native resolver; no production caller of that resolver | Instances can publish a typed endpoint. This does not automatically install a tool, route a message, or grant access. Shipped memory tools and bridge routing use their own host paths.                                                                                                                                                             |
| Instance `shutdown`, external refs and sandbox loading                                     | Reserved / unwired                                                      | No eviction or `shutdown()` invocation, no Git/IPLD/Eidetica extension loader and no WASM plugin runtime. Existing Global hook lifecycle notifications do not imply instance teardown.                                                                                                                                                              |

### Run a minimal extension

Start with the built-in [`path_normalizer`](https://github.com/arcuru/chaz/blob/main/crates/lib/src/extensions/path_normalizer.rs). It has one Global instance, declares `ToolCall`, and exposes one handler that normalizes filesystem `path` arguments. It does not own any tools, ask for capability handles, access the filesystem itself or grant authority to a tool. `all_builtins` wires it in; no plugin loader or config stanza is needed. For a new built-in, follow the same factory → instance → endpoint pattern and add the factory to `all_builtins`.

1. From the repository root, run its handler tests without a model or credentials:

   ```bash
   nix run .#test -- -E 'test(extensions::path_normalizer::tests)'
   ```

2. In a disposable local setup from [Getting Started](../user_guide/getting_started.md), write a scratch file and ask the model to read it with a trailing slash. If it emits that `read_file` argument and the host allows the read, the hook strips the slash and the tool returns `extension demo`. The hook leaves root `/` and non-filesystem calls alone.

   ```bash
   printf 'extension demo\n' > sample.txt
   chaz --config config.yaml --session extension-demo -p "Test the filesystem extension: call read_file with $PWD/sample.txt/ exactly."
   ```

3. Disable the hook (not the filesystem tool), inspect the session's effective state, and repeat using the same tool argument:

   ```bash
   chaz --config config.yaml cmd --session extension-demo '/extensions remove path_normalizer'
   chaz --config config.yaml cmd --session extension-demo '/extensions list'
   ```

   The list now shows `path_normalizer` without the `✓` marker. With the same trailing slash, Linux reports `Tool error: Failed to read file: Not a directory (os error 20)` instead of the file contents. Restore normal behavior with `chaz --config config.yaml cmd --session extension-demo '/extensions add path_normalizer'`. A model may correct a bad path on its own, so inspect its original tool call and the first tool result, not just the final response. Use a local stub for deterministic testing.

## Two-level model

Every extension is two traits, both in `crates/lib/src/extension/`:

- **`Extension`** (`mod.rs`) — the static declaration. It knows its
  `name()`, `manifest()`, `supported_hooks()`, the `scopes()` it lives
  at, and how to `instantiate(ScopeCtx) -> ExtensionInstance`. It holds
  no per-turn state.
- **`ExtensionInstance`** (`instance.rs`) — the runtime view, one per
  live scope. It publishes everything it contributes through typed
  endpoints, each defaulting to empty; an instance overrides only what
  it actually provides.

```rust,ignore
trait Extension: Send + Sync {
    fn name(&self) -> &'static str;
    fn extension_ref(&self) -> ExtensionRef;     // identity + version
    fn supported_hooks(&self) -> &[HookKind];     // declaration manifest
    fn manifest(&self) -> ExtensionManifest;      // identity + cap contract

    fn scopes(&self) -> &[Scope] { &[Scope::Global] }  // where it lives
    fn instantiate<'a>(&'a self, ctx: ScopeCtx<'a>)
        -> InstantiateFuture<'a>;
}
```

The declaration says _where_ the extension lives; the host instantiates
it once per scope and the resulting instance says _what_ it contributes.

## Scopes & lifecycle

`Scope` (`instance.rs`) has three values, each with its own lifecycle and
its own instance map on the hub:

| Scope        | Instances     | Keyed by                   | Populated              | Eviction |
| ------------ | ------------- | -------------------------- | ---------------------- | -------- |
| `Global`     | 1 per peer    | extension name             | end of `install_all`   | none     |
| `PerAgent`   | 1 per agent   | `(agent_db_root_id, name)` | lazily, first turn     | none     |
| `PerSession` | 1 per session | `(session_db_id, name)`    | lazily, first dispatch | none     |

An extension that contributes at multiple scopes returns each scope in
the slice (e.g. `memory` and `skills` are `[Global, PerSession]` — Global
tools/commands plus a per-session context tail). The host calls
`instantiate` once per scope; the `ScopeCtx` variant matches the scope
being built:

```rust,ignore
enum ScopeCtx<'a> {
    Global  { peer: &'a PeerHandles },
    Agent   { peer: &'a PeerHandles, agent_name: &'a str, agent_db: &'a Database },
    Session { peer: &'a PeerHandles, session_db_id: &'a str, session_db: &'a Database },
}
```

`PeerHandles` is the peer-level bag every instance closes over at
construction: the `SessionRegistry`, the three hosted indices (agent /
memory-bank / skill-bank), the embedder, the secret store, the
`server_cell` back-reference, and the operator `agent_state` allowlist.

There is **no teardown or eviction** for any scope today. Instances are
cached for the lifetime of the hub. `ExtensionInstance::shutdown()` exists
on the trait but is never triggered; `session_shutdown` _hooks_ fire but
do not drop the session's instance.

### Lazy population

`Global` instances are built eagerly at the tail of `install_all`.
`PerSession` and `PerAgent` instances are built lazily the first time a
turn touches them:

- `ensure_session_instances(session_db)` — instantiates every
  `PerSession` extension for a session, keyed by session DB root ID.
- `ensure_agent_instances(agent_name, agent_db)` — the mirror for
  `PerAgent`, keyed by agent DB root ID (so two sessions driven by the
  same agent share one instance).

Per-agent resolution at turn time goes through
`ensure_agent_instances_for_name`, which opens the Living Agent DB via
`peer_handles.server_cell`. It is **zero-cost until an extension declares
`PerAgent`**: `has_per_agent_extensions()` short-circuits the agent-DB
open when no extension opts in. Both helpers no-op when `peer_handles`
isn't wired (isolated unit tests), so those extensions simply don't
instantiate there.

## Two dispatch paths

### 1. Drain path (Global only)

`install_all` (`mod.rs`) validates every manifest, pushes the extensions
onto the hub, then for each `Global` extension builds its instance and
calls `drain_global_instance`. The drain pumps the instance's endpoints
into the hub's legacy registries:

- `tools()` → the owner-attributed tool map (and from there into the
  runtime `ToolRegistry`, built in `main.rs` from
  `hub.tools_for_registry()`).
- `commands()` → the hub command map (first-write-wins; built-in
  reserved names win over extension registrations).
- the six `*_hook()` handlers → the per-kind `RegisteredHook` vectors,
  wrapped by thin `hook_bridge::*Adapter`s that forward to the
  instance-published handler (the handlers take no context argument).
- `routine_handler()` → `installed[name].routine_handler`, where
  `dispatch_routine` looks it up.

The runtime's `fire_<kind>` paths then iterate those owner-tagged
vectors. **Per-agent and per-session instances are not drained** — tools,
commands, and hooks from non-Global scopes are not wired into dispatch
through this path. Scoped instances may still publish live endpoints such as context contributors, status, and `TurnComplete`.

### 2. Live-instance path (per-turn)

System-prompt and context-tail augmentation consult live instances
directly each turn. `augment_system_prompt` and the typed
`context_tails_for_call`
(`mod.rs`) call `context_instances(agent_name, session_db)`, which
returns the deduped union of per-session ∪ per-agent instances (session
wins on name collision; Global is intentionally excluded — those
endpoints need session/agent context Global instances don't carry), then
asks each for `prompt_augmentation` / `context_tail`. Per-session
active-set filtering applies.

Extension-to-extension caps resolve through `cap_resolver_for_turn` →
`HubCapResolver` (`mod.rs`), which walks `instances_for_turn`
(global ∪ agent ∪ session, deduped `session > agent > global`) and
returns the first instance answering `Some` for a given cap. This is
the forward resolution surface — it has no production consumer yet
(prompt/context-tail augmentation iterate instances directly via
`context_instances`; `Messenger`/`MemoryAccess` are published but not
yet consumed). It's kept as the instance-based resolver the WASM host
boundary will bind against.

```rust,ignore
trait CapResolver: Send + Sync {
    fn memory(&self) -> Option<Arc<dyn MemoryAccess>>;
    fn messenger(&self) -> Option<Arc<dyn Messenger>>;
    fn context_tail(&self) -> Option<Arc<dyn ContextTail>>;
    fn prompt_augmentation(&self) -> Option<Arc<dyn PromptAugmentation>>;
    fn extension_cap_by_id(&self, type_id: TypeId)
        -> Option<Arc<dyn Any + Send + Sync>>;
}
```

### Successful-turn observation

`TurnComplete` is a live-instance endpoint, not part of the Global hook drain.
After a successful runtime response, the runtime enqueues it to the composed Global/PerAgent/PerSession instance set (session wins by name).
Only instances declaring `HookKind::TurnComplete` and present in the effective session-minus-agent active set run.
Session keys and session/agent revocations are rechecked when queued work reaches each endpoint, without expanding the originating turn's authority.
Dispatch skips session preparation when no extension in the turn's active set declares `TurnComplete`, including factories for not-yet-created scoped instances.
The public request copy is built lazily, only after resolving at least one active live endpoint; no-endpoint turns do not clone the accepted request or tool definitions.
Endpoint-specific decisions (such as disabled or already-attempted naming) still run inside the endpoint.
Dispatch requires the current session to be openable by the registry's keys, sorts by extension name, and isolates each invocation's errors, panics and 15-second deadline.
The hub owns background tasks with copied public request data and cloned scoped host handles; neither reply completion nor `AgentEnd` waits for them.
Tasks serialize per session to preserve the naming attempt marker across overlapping turns.
The originating turn stop cancels its observation; session shutdown cancels and joins that session's tasks before shutdown hooks, and server shutdown cancels and joins all observations, refusing later dispatch.
Session start permits observation again without clearing persisted naming state.
Dropping the hub aborts remaining tasks; tasks do not retain the hub.
It does not fire on runtime errors.

`extension::turn::TurnCompleteContext` supplies a read-only public copy of the final accepted model request, the final reply and that request's tool definitions.
The runtime retains the last accepted projection instead of projecting again or exposing its unprojected baseline.
Assembled system content, selected history/summaries, replayed tool exchanges, injected pre-turn messages and current tool exchanges reflect the accepted request.
All opaque assistant provider fields are removed from this projection; the main model's continuation still receives them unchanged.
Excluded history/audit entries and other sessions are never fetched for the endpoint.
This seam does not transform requests or persisted history.

The context's host operations are scoped by private fields: `name()`, `set_name_if_unnamed()`, the invoking extension's `settings()`/`update_settings()`, and `complete()`.
There is no public database, backend or registry handle and no target-session argument.
Names use `SessionRegistry`'s canonical name index and session meta writes; local explicit/conditional renames serialize under the same registry lock, with a fresh name check after inference.
Names and settings retain their existing sync/peer-local semantics; this is not distributed compare-and-swap or a new naming store.
Settings reads use the checked host facility; corrupt or unavailable settings are errors, not permission to overwrite them with defaults.
Native Rust extensions remain trusted code, not a sandbox.

`complete()` accepts one instruction and an optional model override, sends the entire public context plus tool definitions as reference data, and routes through `BackendManager` with no executable tools.
It allows one call per endpoint invocation, 1–512 output tokens, a 10-second deadline and no runtime hooks or retries.
The selected model API is preserved: Chat Completions uses `max_completion_tokens`, Anthropic Messages uses `max_tokens` with output-budget raising disabled, and Responses uses `max_output_tokens`.
The auxiliary request does not replay native reasoning items or inherit the main Responses prompt-cache key.
Model reasoning configuration is preserved, so reasoning can consume the output budget and leave no usable name.
A known undersized model window refuses the call instead of shortening context.
Response metadata extras are removed; normalized usage remains available to the extension.
The built-in `session_naming` demonstrates this API with a persisted one-attempt marker and a 192-token cap; see [its configuration and walkthrough](../user_guide/extensions.md#model-assisted-session-names).
Its on-demand path (`SessionCommand::GenerateMetadata`) runs on the executor outside any turn: `ExtensionHub::generate_session_metadata` builds the same context over a command-supplied transcript, resolves settings for the requesting agent, and holds the session's observation lock so it never overlaps an automatic attempt.
Writes go through `SessionRegistry::apply_generated_metadata`, a per-field compare-and-set against the values read before inference.

## Hook kinds

Declare the kinds your extension supplies in `supported_hooks()` and the manifest. See [Hooks and registrations](#hooks-and-registrations) for the current dispatch and failure behavior.

## Capabilities

See [Context and capability endpoints](#context-and-capability-endpoints) for the host-only/extension-provided split. `CapabilityKind::is_host_only` in `caps.rs` is the source of truth.

## Context projection

Before **every logical model call** — the first call of a turn, each
tool-loop continuation, and the no-tools single-shot path — the runtime
builds a fresh baseline (assembled context, `before_agent_start`
injections, and the current attempt's completed exchanges) and runs the
granted projection chain over a copy of it
(`extension/projection.rs`, `RoundProjector` in `runtime.rs`). The
accepted result is what the backend receives; transport retries inside
`llm_call_with_retry` resend exactly that request without projecting
again. The runtime's own message vector, the recorder stream, and the
session transcript keep the originals, and the next call projects a new
baseline rather than the previous output.

```rust,ignore
trait ContextProjector: Send + Sync {
    fn project<'a>(&'a self, call: &'a ProjectionCall<'a>,
                   request: ProjectedRequest) -> CapFuture<'a, ProjectedRequest>;
}
struct ProjectedRequest { messages: Vec<RuntimeMessage>, tools: Vec<ToolDefinition> }
```

`ProjectionCall` is read-only: agent, session DB id, turn request id,
attempt id, resolved model, model round, the granted authority and
required flag, the round's baseline, its index-aligned `ContextSource`
provenance (`Instructions`, `PersistedSessionEntry { id }`,
`SessionEntry { index, sender, timestamp }` for callers without row IDs,
`ReplayedExchange { request_id, attempt_id, model_sequence }`,
`DurableContribution { source_id, extension }`, `ContextTail`,
`TurnInjection`, `CurrentAttempt { model_sequence }`), and
the request budget. It carries no database handle or write path.

**Eligibility, checked at each call.** A projector runs when all hold:
listed in the operator's `context_projection` config; instantiated for
the agent or session (per-session over per-agent over Global by name —
the same precedence as other instance lookups); in the turn's active
set (session set minus agent opt-outs); still active in the session's
extension log at that call, so `/extensions remove` takes effect at the
next model call; current agent opt-outs also attenuate the turn set;
manifest provides `ContextProjection`; and `context_projector()` returns `Some`.

**Order.** Conversation grants run first, then full-context grants;
within a phase, configured list order. Each step receives the previous
accepted output.

**Authority.** `conversation` may rewrite, drop, or add conversation
messages but must return the System messages and tool declarations
unchanged. `full_context` may also rewrite instructions and the
model-facing tool declarations, but may only keep, drop, or re-describe
tools the call already exposes. Neither touches execution: tool calls are
resolved against the turn's `ScopedTools`, so a hidden but granted tool is
still executable and an out-of-scope one is still refused. The host rechecks
session/agent extension activation immediately before execution, after
approval and hooks; revocation therefore stops execution even within a
batch already returned by the model. Unowned tools retain their existing
scope/grant checks.

**Host validation** (every step, both authorities): non-empty request;
no empty tool-call messages; each tool-call group kept whole (call message, then one result per call,
in order) or omitted whole; call ids, names, arguments and opaque
`provider_extra` byte-identical to the baseline; no invented, repeated,
or reordered groups; exchanges completed by the current attempt kept;
estimated size of the complete request (messages, call arguments,
provider data, tool declarations) within the budget (context window minus
reserved output). Result bodies and other text may change, and whole
historical exchanges may be dropped.
Retained assistant output without tool calls follows the same provider-data,
occurrence-order and current-attempt protections, including host routing
provenance kept alongside native output.

Each assistant call group or retained assistant output carries a host-assigned `exchange_id`, its message
index in that logical call's baseline. Projectors preserve it through edits.
This distinguishes separate occurrences even when a provider reuses identical
call IDs, arguments and echo data. The host strips these request-local
coordinates before backend dispatch; neither provider payloads nor recorded
transcripts change.

**Failure.** A required grant that is unavailable, errors, panics, times
out (30 s), or returns invalid output stops the call before any request
is sent; the turn ends with that error. An optional step that fails is
skipped and its validated input — including earlier required edits —
continues down the chain. Optional grants that are inactive are never
invoked. Whatever survives must still pass the budget gate; an
over-budget baseline is not a fallback. With no grants configured the
runtime does no projection work and every request is byte-identical to
before.

This is a guardrail for operator-trusted in-process extensions, not a
sandbox: an instance can still use handles captured at construction.

## Routine handlers

Cron, fixed-delay interval, and one-shot work fires through the routine engine (`crates/lib/src/routine/`),
not as a hook. A Global instance returns a `routine_handler()`; the
engine dispatches via `ExtensionHub::dispatch_routine(name, &scope,
payload)`.

```rust,ignore
trait RoutineHandler: Send + Sync {
    fn on_fire<'a>(&'a self, payload: Value)
        -> HandlerFuture<'a, anyhow::Result<()>>;
}
```

The handler reads whatever session/agent it targets out of its own
opaque `payload` (e.g. `agent_schedule` deserializes an
`AgentSchedulePayload` and fires the turn through the server). The
`scope` passed to `dispatch_routine` is recorded for tracing. Three fire
scopes exist on the engine side (`RoutineScope::Global` from
`chaz_peer.routines`, `Session(id)` from a session DB's `routines` table,
`Agent(id)` from an agent DB) — they control where the routine is stored
and rescheduled, not what the handler receives.

The engine owns recurring rescheduling, one-shot row deletion, and
auto-disable after `max_failures` consecutive errors; the handler just
does the per-fire work. Routine fires are **not** gated by the
per-session active set.

## Per-session active set

Each session has an _active set_ — the subset of peer-installed
extensions that fire hooks, contribute tools, and dispatch commands on
that session. Different sessions on the same peer can differ.

```rust,ignore
impl Server {
    pub async fn active_extensions_for(&self, session_db_id: &str)
        -> HashSet<String>;                              // session-scoped set
    pub async fn agent_disabled_extensions(&self, agent_name: &str)
        -> HashSet<String>;                              // agent opt-outs
    pub async fn active_extensions_for_agent(&self, session_db_id, agent_name)
        -> HashSet<String>;                              // session − agent
}
```

The effective set is `active_extensions_for(session) − agent_disabled`.
It flows into hook firing through `HookContext.active_extensions`, into
tool listing through `ScopedTools::with_active_extensions`, and into the
per-turn context path. `fire_<kind>` skips handlers whose owner isn't in
the set; `try_dispatch_command` returns `None` for inactive owners;
`ScopedTools` hides inactive owners' tools from the LLM entirely.

MCP-loaded tools register in the shared `ToolRegistry` with
`owner: Some("mcp-<server_name>")`. They pass the same per-session
active-extension filter as built-in extension tools: the named MCP owner
must be in the effective set. Asynchronous startup affects when the tools
appear, not their ownership or filtering.

## Activation event log

Active state is persisted as an event log, in a `Table<ExtensionEvent>`
store named `extensions`:

```rust,ignore
enum ExtensionEvent {
    Activated   { name, extension_ref, timestamp },
    Deactivated { name, timestamp },
}
```

There are two logs, with deliberately different shapes:

- **Session DB — comprehensive.** `record_active(session_db)` runs at
  every `session_start` and writes `Activated` for the full installed
  set (skipping no-op repeats). `read_active` folds it: per `name`, the
  latest event by timestamp wins.
- **Agent DB — sparse.** Only explicit opt-outs (`Deactivated`) are
  written. `read_disabled(agent_db)` folds it into the set of names the
  agent has opted out of. An agent with no records filters nothing.

Executor registration serializes initialization per session and finishes
`session_start`, including activation recording and the active-set cache refresh,
before installing the watcher and queuing catch-up. An overlapping registration
waits for that initialization, even when its `Auto` runtime claim would be skipped.
`watch_session` alone remains transport-only; it does not activate extensions.
Explicit deactivations survive registration, and required context selection still
refuses dispatch when its provider is inactive.

**Intersection rule.** The effective set is
`session_active − agent_disabled`: both scopes must agree, and an agent
can only _narrow_ — never widen past what the session allows. This gives
zero-migration backward compatibility (agents with no records behave
exactly as before).

`/extensions add|remove <name> [agent|session]` drives both logs;
`session` is the default target. To survive restarts, `record_active`
and the add/remove commands clamp event timestamps to
`max(Utc::now(), latest_observed_ts + 1ms)` so a freshly-written event
always wins the fold — important under CRDT sync with skewed clocks.

```mermaid
graph LR
    S[Session log<br/>comprehensive] --> X{session_active}
    A[Agent log<br/>sparse opt-outs] --> Y{agent_disabled}
    X --> E[effective = session_active − agent_disabled]
    Y --> E
```

## Per-session settings

Settings synchronize with the session in its `extension_settings_v2` DocStore.
Chaz 0.4.0 is the minimum supported reader **and writer** for native-v2 sessions.
This is a coordinated cutover, not mixed-version operation; see the [operator procedure](../user_guide/extensions.md#coordinated-settings-cutover).
JSON remains the host/API representation, not the persistence format.

| API value                                    | Native representation                                              |
| -------------------------------------------- | ------------------------------------------------------------------ |
| Null, boolean, signed 64-bit integer, string | `Value::Null`, `Bool`, `Int`, `Text`                               |
| Object                                       | Recursive `Doc` with native child values                           |
| Array                                        | Native `List` inside an atomic `Doc` under reserved key `~array`   |
| Float or unsigned integer above `i64::MAX`   | Decimal `Text` inside an atomic `Doc` under reserved key `~number` |

The wrappers address limitations of the pinned Eidetica API, not an alternative JSON storage format.
`Value` has no float or unsigned integer variant; its numeric `From` implementations truncate/wrap, so Chaz does not use them for those values.
A `List` merges by position and has no atomic replacement mode.
Settings arrays, including `attached_banks`, are complete values; an atomic wrapper prevents shortened lists retaining stale tails or concurrent attachment lists being combined incorrectly.

Ordinary keys, empty keys and Unicode stay unchanged.
Only keys containing dots or starting with `~` use `~` followed by lowercase hexadecimal UTF-8 bytes.
The pinned `Doc` setters interpret dots as paths and offer no literal dotted-key setter, including through `FromIterator` or `PathBuf`.
Escaping `~` prevents collisions with wrappers and escaped keys.
The same rule applies to extension names, keeping a literal dotted name separate from a nested path.

`read_settings_checked` uses one transaction: absence means `{}`, corruption or backend failure is an error.
`read_settings` retains lenient display/default behavior.
All production editors use a source-bound transaction, without a mutex, custom merge engine or distributed CAS.
Internal read/edit operations emit native deltas only for changed paths, recursively through objects; removals emit native tombstones.
Independent nested edits survive on separate handles/peers, and unchanged edits write nothing.
Same-path conflicts converge under Eidetica's deterministic history composition (height, then entry ID order), not wall-clock command order.

Assignment is different from editing subfields.
`/extensions set` and turn-complete patches assign complete top-level values; supplied objects and lists **replace** those fields.
They use native atomic Docs, including empty objects and list wrappers, so omitted children disappear.
`write_settings` and `HookContext::set_settings` replace the entire extension's settings.
These intentional replacements can conflict with concurrent edits in the replaced subtree.
Memory/skills attachment changes replace only `attached_banks`; autocompact edits only changed policy paths.
Checked turn patches refuse corruption; lenient explicit edits can repair it, including autocompact's existing invalid-policy recovery.

Retained scalar JSON and the earlier hex-key/JSON-leaf format in `extension_settings` are read-only conversion inputs.
An existing native-v2 override takes precedence; readers never copy retained state and new writes never update the old store.
Ordinary edits refuse valid retained settings until explicit offline conversion; deliberate whole-value replacement can supersede them.
Conversion validates every effective native/retained override and commits all conversions together, or none on corruption/authorization failure.
It preserves the old store/history rather than deleting data and never runs at startup or lazily during reads/edits.
The operator must synchronize all pending histories, stop/upgrade every sharing client, convert once, and distribute that conversion before resuming.
Old binaries are unsupported afterwards; binary rollback cannot reverse synchronized data.

### Declared preferences

Extensions can opt in to the field editor with `Extension::setting_fields()`.
The host validates descriptors and their defaults at registration, including command-only registration; no extension instance is needed.
Session overrides stay in `extension_settings_v2`. Agent defaults use a sibling key in the Agent DB's `config` DocStore, outside the atomic agent definition record.
The host resolves declared fields for the turn's bound Agent DB and overlays them on raw session settings in memory. Raw inspection and runtime patches still operate on the session document alone.
See the [extension settings design](../design/extension_settings.md) for the storage and compatibility contract.

## Extension identity

Every extension carries an `ExtensionRef`, written to the activation log
so the active set can be replayed on another peer:

```rust,ignore
enum ExtensionRef {
    Builtin  { name, chaz_version },
    Eidetica { name, db_id, version },
    Ipld     { name, cid },
    Git      { name, repo, sha },
}
```

Only `Builtin` is produced today (every built-in defaults to
`ExtensionRef::builtin(self.name())`). The other variants are
placeholders for non-compile-time loader paths. `name()` and `version()`
flatten the variants; the type serializes with `#[serde(tag = "kind")]`
so it round-trips through eidetica.

## Module layout

| Path                                             | Purpose                                                                                                                                                   |
| ------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `crates/lib/src/extension/mod.rs`                | Framework: `Extension` trait, `ExtensionHub`, `install_all`, dispatch, activation log                                                                     |
| `crates/lib/src/extension/instance.rs`           | `ExtensionInstance`, `Scope`, `ScopeCtx`, `PeerHandles`, `CapResolver`                                                                                    |
| `crates/lib/src/extension/caps.rs`               | Cap traits (`Messenger`, `MemoryAccess`, `PromptAugmentation`, `ContextTail`, `AgentStateAdmin`) + `CapabilityKind`/`CapabilityRequest` declaration vocab |
| `crates/lib/src/extension/agent_state.rs`        | `AgentStateAdmin` cap + scoped impl                                                                                                                       |
| `crates/lib/src/extension/manifest.rs`           | `ExtensionManifest` + per-manifest validation                                                                                                             |
| `crates/lib/src/extension/projection.rs`         | Per-model-call context projection: grants, `ContextProjector`, chain runner and host validation                                                           |
| `crates/lib/src/extension/handler.rs`            | Hook-handler traits + `InstalledExtension` (Global drain target)                                                                                          |
| `crates/lib/src/extension/hook_bridge.rs`        | Adapters bridging instance hook handlers into the fire vecs                                                                                               |
| `crates/lib/src/extension/hooks.rs`              | Per-kind hook trait definitions + `HookKind`                                                                                                              |
| `crates/lib/src/extensions/mod.rs`               | `all_builtins` + `BuiltinDeps` — wires the built-in set                                                                                                   |
| `crates/lib/src/extensions/context_report.rs`    | `/context` report and its one-shot snapshot context tail                                                                                                  |
| `crates/lib/src/extensions/core.rs`              | `shell`, `compact`, `spawn_agent`, `job_status`, `job_wait`, `spawn_worker`                                                                               |
| `crates/lib/src/extensions/fs.rs`                | `read_file`, `write_file`, `edit_file`                                                                                                                    |
| `crates/lib/src/extensions/system.rs`            | `get_time`, `calculate`, `describe_tool`                                                                                                                  |
| `crates/lib/src/extensions/web.rs`               | `web_fetch`, `web_search`                                                                                                                                 |
| `crates/lib/src/extensions/memory.rs`            | `remember`, `recall`, `list_memory_banks`, `/memory`, recall context tail                                                                                 |
| `crates/lib/src/extensions/skills.rs`            | skill tools + `/skills`, prompt augmentation                                                                                                              |
| `crates/lib/src/extensions/schedule.rs`          | schedule tools + `/schedule` (agent-owned schedules)                                                                                                      |
| `crates/lib/src/extensions/agent_schedule.rs`    | routine handler running the agent-owned schedule fire path                                                                                                |
| `crates/lib/src/extensions/mcp.rs`               | `McpExtension` — one per configured MCP server                                                                                                            |
| `crates/lib/src/extensions/path_normalizer.rs`   | `tool_call` hook stripping trailing `/` from path args                                                                                                    |
| `crates/lib/src/extensions/security_warnings.rs` | `tool_result` hook scanning for prompt-injection patterns                                                                                                 |

## Non-executing frontends

The shared server builder uses `ExtensionHub::install_commands` for a client
role. It validates and registers the same extension manifests, but instantiates
only global providers declaring `HookKind::Command`. It drains their commands
through the usual attribution and reserved-name checks, not their tools, hooks
or routine handlers. Runtime-only extensions remain in the catalog so clients
can edit session activation/settings without loading an executor runtime.
The memory and skills command providers do not require an embedder; embedding
and web-search setup belong to the executor. Reconnect constructs a new hub
under the same role, rather than upgrading a client hub to execution authority.

## Built-in extensions

See the [operator catalog](../user_guide/extensions.md#built-in-extension-catalog) for built-ins and configured MCP servers. `all_builtins` in `crates/lib/src/extensions/mod.rs` is the native inventory.

## Adding a new extension

See [Run a minimal extension](#run-a-minimal-extension). If the extension needs peer-wide dependencies not already carried by `ScopeCtx`, wire them through `BuiltinDeps` and the server builder. Non-Global tools, commands and the six drained hooks are not dispatched. Instance eviction and non-builtin loaders are not implemented.

## Durable context contributions

`DurableContextContributor` is an instance endpoint in the normal build, not a
loader or Cargo feature. Its manifest provides `DurableContext`; the operator
must separately grant it in `durable_context`. The host resolves session over
agent over global instances, attenuated by the turn's active set and current
session/agent revocations. Built-ins have no bypass.

`ExtensionHub::prepare_durable_context` is the scoped host operation. The server
calls it before assembly. A contributor receives selected transcript rows,
complete selected exchanges, stable row/request identities, its own committed
contributions and its own JSON strategy state. It receives no raw DB handle.
It returns a batch of conversation text plus an optional state replacement.
The host assigns all provenance and commits state, text and the invocation
receipt in one transaction before reconstructing the model view. Dropping a
staged transaction exposes none of them. Each batch is limited to 64 messages
and 64 KiB of serialized text/state; the final request has its own budget gate.

The backward-compatible session stores are `context_contributions` (versioned
batch/receipt rows) and `context_strategy_state` (namespace-keyed state). A
namespace is the tuple of version, session root, responding agent, instance
scope and extension name. An invocation adds the durable request ID, **not**
the attempt ID. Message source IDs add the batch index. Tuple JSON encoding
avoids delimiter collisions. Reopen or another attempt for that same request
uses the receipt without invoking the extension again; a new request can
contribute again. An empty batch is also a receipt. Existing sessions need no
migration. Old transcript encodings are unchanged.

`SessionContextView` groups each context row with its origin, protection status
and selected completed transcript records. The Session reader loads these
and the committed contributions at one immutable snapshot. Every contribution
state row must match a receipt in that snapshot. A failed read is
not replaced with a resident transcript. There is no projection cache. Sync
updates appear at the next snapshot; a pinned view remains unchanged. The
existing runtime claim/turn serialization still owns execution. These stores
are not a new execution lock or cross-peer exactly-once effect engine; a
contributor must not perform external side effects before returning its batch.
Concurrent legitimate state updates use Eidetica's existing table merge rules,
not a new compare-and-swap protocol.

Durable text is host-framed, escaped User data appended after selected history
and ephemeral tails. It cannot supply System messages or native calls/results.
This initial reconstruction retains granted contributions independently of the
summary boundary; it does not infer that a summary covered them. Original
entries and native transcripts stay untouched. Strategy state does not become
live instructions, tools or grants. Projectors still receive a disposable copy
and current execution checks remain independent. At every logical model call,
required durable grants and current-request receipts are checked; optional
revoked text is filtered from the request copy, without deleting its record.
Transport retries reuse that accepted request.

Required missing/failed contributors stop dispatch. Optional errors, panics,
timeouts or invalid batches discard that batch, then reconstruct a fresh
validated committed view, retaining earlier successful contributions. Read or
state-integrity errors stop even optional fallback. The legacy schedule-turn
caller has no durable request ID: optional new writes are skipped, required
writes refuse, while an existing granted contribution can still be read. Its
private wake prompt remains invocation-scoped. Direct runtime callers must
prepare through the host too; required receipts cannot be bypassed.

Compaction coverage and completed-attempt selection retain their existing
rules. In particular, this API does not repair the older positional-summary
case where a request queued _before_ the summary is hidden. It preserves rows
selected by that reader, including current and queued rows after the boundary.
It also retains the existing eager transcript hydration; a separate keyed
reader can adopt the same pinned-view boundary without changing this schema.

## Required selection and typed recall

`ContextStrategy` is a normal instance endpoint declared as `ContextStrategy`
and selected by the operator's `ContextStrategyGrant`. Resolution uses the same
session-over-agent-over-global precedence and current activation attenuation as
projection. The grant has no optional flag: absence, failure, panic, timeout or
invalid references refuse dispatch. The runtime rechecks the selected instance
before each logical call; transport retries reuse the accepted request/options.

`ContextStrategyCall` carries identity, budget, the instance's current session
settings and a read-only `ScopedContext`. Its public selection/hydration methods
expose only host-selected rows. `ScopedContext::groups` supplies the row kind,
UTC date and index for the entry and its exchange. `ContextPlan` chooses
instructions, entry indices, date boundaries, bounded native exchanges, the
ephemeral tail and committed contribution references. Existing strategies can
still use `entries` and `entry_date`. `ContextItem::Date(index)` renders only that metadata and must immediately
precede `Entry(index)`; its `DateBoundary` provenance does not expose the row body.
The baseline strategy includes the first retained date and each date change,
reserving their exact costs before allocating native replay. Custom strategies
can select date boundaries through the same scoped facilities.
Core rejects duplicates, foreign indices, reordered entries, detached dates and
non-adjacent exchanges; it owns rendering, provider echo, stable provenance and
final budgets.
The built-in `BaselineContext` uses only this public facility. Its algorithm no
longer lives in `ContextBuilder`.

The Session reader loads completed transcript records eagerly and keeps their
native row keys through the join. Scoped item rendering and replay are lazy
and bounded by the chosen budget.
Tests measure returned Table row/byte volume separately from selection elapsed
cost; this is not a measurement of physical backend I/O or provider cache hits.

### Published outputs and selection records

`extension_outputs` and `context_selections` keep their session-bound DocStores
and the `docstore:v0` Eidetica type. An output key is the publisher name; a
selection key is the existing JSON tuple of agent and selected extension. The
pinned DocStore still treats dots in store keys as path separators. This change
neither rekeys those records nor repairs ambiguous historical keys.

New values are atomic Docs with an integer `version: 1`. An output has a
`status` Doc of text segments. A selection has an `extension` string and a
complete `settings` value using the same [native value encoding](#per-session-settings)
as session settings, not its patch semantics. Dotted and reserved-prefix status
labels use the same literal-key escapes. Text segments are opaque, even when
one happens to contain JSON. The outer atomic Doc prevents concurrent versions
of the same record from merging individual fields. A publisher's removal writes
a tombstone; unchanged records don't advance the DAG.

The DocStore codec encodes tagged Eidetica values as subtree bytes. The entry
embeds those bytes in DAG-CBOR for content IDs and signatures; Chaz does not
recode old entries. A pinned snapshot can still read its old Text value. Current
readers accept retained Text and v1. Strict status reads report invalid or
unavailable records instead of clearing the frontend's last good status. A
failed required selection write still stops assembly. A selection record is
not an activation event, request cache, or execution grant.

`ContextTailCall` replaces the native recall endpoint's loose argument pair with
agent/session/request identity and the same recent-text input. Current activation
and declarations gate the production call; errors, panic and timeout discard only
that optional tail. Native memory's search policy and ephemeral default are
unchanged. The durable recall example is synthetic and explicitly granted; it
does not authorize private-data retention or external recall rollout.

`ProjectedRequest.cache` carries typed `CacheOptions` through the existing
runtime/backend path. Anchors use final-request indices, not raw provider fields.
Adapters cap and map markers, including the precise pre-coalescing message block
on native Anthropic, and omit them for incompatible providers. The built-in's
legacy/default policy remains last tool, system, latest user with five-minute TTL.
Host-side durable revocation remaps surviving message anchors and drops anchors
on removed messages. Projectors own the final indices of their returned request.
An empty or over-budget request cannot pass the final dispatch gate.

## Scoped retained tool evidence

`ProjectionCall` carries current per-extension settings and a host-created
`ScopedHistory`. Projection scope contains only selected historical source/call
pairs from that logical call's baseline. `ToolContext::history()` offers the
same read-only facility under the caller's session and current source-tool
ceiling for normal recovery tools, independent of context compaction.
Neither exposes a database or execution handle. Strict settings/source reads
fail the invoking projection step; optional failure preserves accepted edits
and does not bypass later required steps.

The host reads retained completed attempts and their original request rows at
one Eidetica snapshot, validates complete native exchanges with the existing
replay validator, then checks current participation and extension/tool
visibility before releasing bytes, intersecting revocations with the caller's
existing tool-extension ceiling rather than replacing it. For Living Agents,
the scope carries the host-resolved agent identity/key and checks its current
Active Write membership in AuthSettings. The roster is a display cache, not
authority. Revoked membership keys prevent last-member detach from being
mistaken for a legacy session. Pre-Living-Agent sessions without a roster or
recorded agent membership keys retain their matching-name (or unmarked)
legacy behavior. Stable versioned references hash the session
root and recorded source; no visible index or mutable lookup table is needed.
Pages count stored UTF-8 bytes rather than serialized JSON/framing overhead.
Unknown or invisible references share a non-disclosing missing status. A
recording truncation marker is reported without promising pre-recording bytes.

The normal-build `context_prune` extension uses this public facility in batched
per-call projection. Its policy is opt-in, shrink-only pointer replacement of
untouched successful historical result bodies. It leaves recovery output and
all current exchanges alone. It has no committed strategy state: settings,
selected sources and recorded bytes reconstruct every decision. The generic
host's integrity, current-authority and final-budget gates apply unchanged.
Actual recovery executes a normal owner-attributed tool, not a privileged
built-in path, and never re-executes the source tool.
