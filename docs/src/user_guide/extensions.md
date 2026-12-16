# Extensions

Chaz's tools, hooks, and slash commands are organized into **extensions** —
each one a bundle of related capabilities (filesystem tools, web tools,
the schedule scheduler, etc.). Every session has its own active subset:
you can disable an extension on one session and keep it on another.
Individual agents can also opt out of an extension just for themselves
(see [Per-agent scope](#per-agent-scope)).

The `/extensions` command controls activation and settings.

## Composer widgets and shortcuts

Native extensions can add plain-text rows above or below the composer. The TUI looks up the active providers in its own build, even when connected to a separate executor. It checks both the session and the responding agent's activation, and requires existing native Write access. A widget is optional: an unavailable provider is hidden, and rows disappear before the composer, an approval prompt, or a service notice loses space.

| Control                                            | What it does                                                                                                                                               |
| -------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `/extensions add NAME` / `/extensions remove NAME` | Show or hide that extension's contribution for the current session without a model turn. Agent opt-outs still apply.                                       |
| Bare **F3–F12** (if declared)                      | Run a local state-only action in unobstructed writable chat. Modified keys, reported repeats/releases, observers, approvals, and overlays do not dispatch. |
| **F1**, **F2**, and other host or editor keys      | Remain owned by the TUI. Duplicate eligible claims disable that key for every claimant and produce a warning in the TUI log.                               |

State belongs to the pair of session root and extension name in this peer's `chaz_peer` database. It survives tab closure, TUI restart, and disable/re-enable; it neither travels to another peer nor follows a fork. If a value is unavailable, the TUI hides the affected widget and suppresses its shortcuts until a later read succeeds. The [native API](../architecture/extensions.md#composer-ui-declarations) explains how extensions declare rows and actions.

Local TUIs running as the same OS user can share that peer. Only one composer shortcut can update it at a time, even across sessions. If an action is already pending in this TUI, it shows `Composer shortcut busy; retry after it finishes`. If the shared lock is busy or unavailable, it shows `Composer shortcut not applied; retry`. There is no write queue.

The TUI waits up to 10 seconds for a shortcut result. If it reports `Composer shortcut outcome unknown; check state before using it again`, the write may still finish. The TUI refreshes the widget but does not repeat the shortcut. An unchanged widget just after the timeout does not mean the write failed. Switching tabs stops waiting for the old tab's result and lets the new tab read its widget without waiting for that write.

The lock uses the effective OS user's account home, not `$HOME` or XDG settings. That home must be an existing absolute directory, owned by the effective user and not writable by group or others. The effective user must be able to create or write the private `.chaz-composer-locks` directory (mode `0700`) and its lock files (mode `0600`). If these requirements are not met, shortcuts do not write; widgets can still display. The lock does not span machines or OS accounts.

### Walk through a counter

The counter is a native test extension, not a built-in you can enable in a stock TUI. Run the fixtures from the source tree without a model or a live terminal:

```sh
nix run .#test -- -E 'test(composer_counter_works_on_both_install_paths) | test(composer_unix_clients_reject_overlapping_write_and_reopen)'
```

1. On both catalog install paths, the first session projects `Count: 0` above the composer and `F4: increment` below it. The fixture applies F4 twice and reopens the session: it reads `Count: 2` with no session log changes. The second session remains at `Count: 0`.
2. Disabling `counter` at the session or agent hides it and rejects its key. Re-enabling restores `Count: 2`. Adding `other-counter` then rejects F4 with `F4: conflicting composer shortcuts (counter, other-counter)`.
3. With an unsupported saved state version, the fixture reads no counter row but can still use `other-counter` on F5. Restoring the saved value brings back `Count: 2`.
4. A separate fixture starts at `Count: 0` with two clients connected to a disposable Unix socket. While the first update is staged, the second receives `composer write busy; retry shortcut`. After the first commits, the second retries; a newly connected client reads `Count: 2`. This fixture uses a temporary lock directory.

## Built-in extension catalog

These ship in the chaz binary today. The "Provides" column lists the
[hook kinds](../architecture/extensions.md#hook-kinds) the extension
declares — `Tool` and `Command` are registrations; the other hook kinds run at specific points in the lifecycle.

| Extension           | Provides                     | What it gives you                                                                                                                                    |
| ------------------- | ---------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| `context_prune`     | Tool, _(context projection)_ | Opt-in historical pointers and `tool_history_query`; see [Pointers instead of old tool payloads](#pointers-instead-of-old-tool-payloads).            |
| `baseline_context`  | _(context strategy)_         | Required default history/layout selection; see [One required context strategy](#one-required-context-strategy).                                      |
| `core`              | Tool                         | `shell`, `compact`, `spawn_agent`, `job_status`, `job_wait`, `spawn_worker`. Core execution and orchestration tools.                                 |
| `system`            | Tool                         | `get_time`, `calculate`, `describe_tool`. Small dependency-free helpers.                                                                             |
| `fs`                | Tool                         | `read_file`, `write_file`, `edit_file`.                                                                                                              |
| `web`               | Tool                         | `web_fetch`, `web_search`.                                                                                                                           |
| `context`           | Command                      | `/context`: context-window usage, shared with the agent's next turn. See [Usage](usage.md#context-window-snapshots-context).                         |
| `memory`            | Command, Tool                | `/memory` + `remember` / `recall` / `list_memory_banks`. See [Memory](memory.md).                                                                    |
| `skills`            | Command, Tool                | `/skills` + `skill_list` / `skill_search` / `skill_show`, plus the per-session catalog prompt injection.                                             |
| `schedule`          | Command, Tool                | `/schedule` + `schedule_add` / `schedule_modify` / `schedule_remove` / `schedule_list` / `schedule_once`.                                            |
| `agent_schedule`    | _(routine handler)_          | Standalone fire path for agent-owned schedules. Not directly toggled by users; no tools or commands.                                                 |
| `mcp-<server>`      | Tool                         | One extension per configured [MCP server](mcp.md), named `mcp-<server_name>`. Wraps the server and registers its tools under the server's namespace. |
| `path_normalizer`   | ToolCall                     | Strips trailing slashes from `path` arguments on filesystem tools before they execute.                                                               |
| `session_naming`    | TurnComplete                 | Opt-in automatic names and descriptions, or `/autoname` on demand. See [Model-assisted session names](#model-assisted-session-names).                |
| `autocompact`       | Command                      | `/autocompact`: opt-in summary of older context when a request grows past a size. See [Automatic compaction](#automatic-compaction).                 |
| `security_warnings` | ToolResult                   | Scans tool output for prompt-injection patterns and logs warnings (warning-only — output is unmodified).                                             |

Disabling an extension hides its tools from the LLM and stops its activation-gated hooks and slash commands. It does not stop scheduled routine fires or evict the extension instance. The `core` and `system`
extensions are practical floors — chaz still runs without them, but
agents lose `shell`, `spawn_agent`, `get_time`, etc. The configured context
strategy is different: disabling it stops model dispatch, rather than hiding tools.

## Listing extensions

```
/extensions
/extensions list
```

Both forms show every extension registered on this peer, marked for the
agent responding in this session:

```
Extensions on this peer (✓ = live for agent 'chaz' this session; ✗ = disabled for this agent):
  ✓ baseline_context [0.4.0] — —
  ✓ core [0.4.0] — Tool
  ✓ path_normalizer [0.4.0] — ToolCall
  ✓ security_warnings [0.4.0] — ToolResult
  ✓ fs [0.4.0] — Tool
  ✓ system [0.4.0] — Tool
  ✓ web [0.4.0] — Tool
  ✓ memory [0.4.0] — Command, Tool
  ✓ skills [0.4.0] — Command, Tool
  ✓ agent_schedule [0.4.0] — —
  ✓ mcp-filesystem [0.4.0] — Tool
  ✗ schedule [0.4.0] — Command, Tool  (session: on, agent: off)
```

The version in brackets is the chaz binary version that registered the
extension. The trailing list is the hook kinds it declared — handy for
seeing at a glance which extensions provide tools, which provide
commands, and which only hook into the agent lifecycle.

The marker reflects the **effective** state for the responding agent:

- `✓` — active for this agent on this session.
- `✗` — the agent opted out. `(session: on, agent: off)` means the session still has it on for other agents.
- Blank — not active for the session, with no agent opt-out.
- `⚠` — the Global instance failed to install.

An executor records the default activation set during session registration. A catalog entry alone does not prove its endpoint is active or granted; for example, model-assisted naming needs its own opt-in.

## Adding an extension

```
/extensions add memory
```

Activates `memory` on the current session. This makes its slash command eligible and makes its tools and context tail eligible on the next turn, subject to the responding agent's opt-outs and normal tool permissions.

Re-running `/extensions add` on an already-active extension is a no-op
and reports back that it's already active.

## Removing an extension

```
/extensions remove memory
```

Deactivates `memory` on the current session. Takes effect on the next
agent turn — the next LLM call won't see `remember` / `recall` /
`list_memory_banks` in its tool list, hooks stop firing, and any of the
extension's slash commands return a clear error pointing back to
`/extensions add`.

**Removal persists across restarts.** Each add/remove appends an event
to the session's eidetica `extensions` log; the session-start
reconciler folds the log to determine the current set rather than
defaulting everything back on. If you want the extension back, run
`/extensions add` explicitly.

Some extensions are practical floors (`core`, `system`) — chaz still
runs without them, but you lose `shell`, `spawn_agent`, `get_time`,
etc. Disable at your own risk.

## Per-agent scope

`add` and `remove` take an optional trailing scope token — `session`
(the default) or `agent`:

```
/extensions remove schedule agent
/extensions add schedule agent
```

- **`session`** (default) — edits the session's `extensions` log.
  Affects every agent responding in the session.
- **`agent`** — edits the _responding agent's_ Living Agent DB. The
  agent can only **narrow** the session set: `remove … agent` records an
  opt-out for that one agent, and `add … agent` clears a prior opt-out.
  It cannot turn an extension on that the session has turned off — the
  session set is the upper bound.

The effective set for a turn is therefore **session set minus the
agent's opt-outs**. An agent's opt-outs travel with it when the agent
syncs to other peers, so a shared agent keeps its narrowed set
everywhere it runs. `remove … agent` only works for an agent hosted on
this peer (the one whose DB this peer can write).

This is useful when several agents share a room but one of them
shouldn't, say, touch the scheduler — disable it for that agent without
affecting the others.

## Editing extension preferences

| Where                         | Keys                                                                                                                           | What changes                                                                                        |
| ----------------------------- | ------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------- |
| Peer Settings → Extensions    | In the hub, `s`, `5`, then `Enter`; pick a hosted agent and press `Enter`.                                                     | That agent's default.                                                                               |
| Session Settings → Extensions | In chat, `Ctrl+S`, `7`, then `Enter`; pick an authorized agent to view as.                                                     | A session override shared by all agents in that session. Picking an agent only changes the preview. |
| Field sheet                   | `↑`/`↓` select; `Enter` edit or save; `r` then `y` removes the selected override/default; `Esc` cancels a prompt or goes back. | One field at a time. Read-only targets show values without edit controls.                           |

The highlighted field shows its **Effective** value and where it comes **From**. The scope above the fields tells you where a save will write. While editing, the **Draft** is separate from the effective value until you save. A session override wins; otherwise Chaz checks the selected agent's default, then the extension's default. Two agents in the same session can inherit different models. Changing an agent default does not copy it to any session, and sessions with an override keep it. Reset removes only the stored choice at the current scope. It does not mean off, zero, or **Use turn model**.

Only extensions that declare preferences have fields here. The sheet does not show credentials, runtime status or retry markers. Saving a preference does not activate an extension or make a model request. An older executor still uses session settings; upgrade the executors before relying on agent defaults. A retained session settings document can be inspected without writing it; to edit it, follow the [offline conversion procedure](#coordinated-settings-cutover).

### Walkthrough: inherit a naming model, then pin it for one session

1. From the hub open Peer Settings → Extensions and choose **Edit agent defaults** with `Enter`. Pick `alpha`. Select `session_naming / Model`, press `Enter`, type your configured model ID (for example `demo:small`), and press `Enter` to see `Saved`.
2. Open a session with `alpha`, then open Session Settings → Extensions and view as `alpha`. The model shows `Agent: alpha`. To use the turn's model in this session instead, edit the field and press `Tab` to select `Use turn model`, then save. The field now says `From: Session override`.
3. Select `context_prune / Minimum result bytes` and try `-1`. The sheet shows `Invalid: expected an unsigned integer from 0 to …` and leaves the prompt open. Correct it to a nonnegative byte count or press `Esc` to discard the draft. This setting does not enable pruning.
4. Return to the naming model and press `r`, then `y`. The `Session override` disappears and the value inherits from `alpha` again. The agent default and existing retry state are unchanged.

## Inspecting settings

```
/extensions settings schedule
```

Prints the per-session settings JSON for the named extension. With no
overrides written, this returns `{}` — extensions fall back to their
own [`default_settings`](../architecture/extensions.md#per-session-settings)
when a key is missing.

## Changing settings

```
/extensions set <name> <key> <value>
```

Merges `key = value` into the named extension's per-session settings.
`<value>` is JSON-parsed first, so:

- `/extensions set schedule max_retries 3` stores the number `3`
- `/extensions set schedule enabled true` stores the boolean `true`
- `/extensions set schedule label "morning sweep"` stores a string
- `/extensions set schedule tags '["urgent","ops"]'` stores an array
- `/extensions set schedule label foo` — `foo` doesn't parse as JSON,
  so it's stored as the string `"foo"`

Each call replaces just that key. For declared fields, Chaz checks the type and range before it writes. `/extensions reset <name> <key>` removes a declared field's session override; it leaves every other field alone. Storing `null` is **not** a reset.

For example, set a naming model and then remove the override:

```text
/extensions set session_naming model demo:small
Set session_naming.model = "demo:small"
/extensions reset session_naming model
Reset session_naming.model on this session.
```

`/extensions settings session_naming` no longer lists `model`. If you set `model` to `null` instead, the stored field reads `"model": null` (use the turn model). `enabled` requires a boolean: if `enabled 0` is refused, use `enabled false` to turn automatic naming off. None of these commands requests a name.

Undeclared keys keep the raw session setter. They cannot be removed with `/extensions reset`; the extension's own commands and runtime still manage their state.

## Coordinated settings cutover

| Command / requirement                                | Meaning                                                                                                                                       |
| ---------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------- |
| Chaz **0.4.0** or later on every sharing client      | Minimum supported native-v2 settings reader and writer, including executors, TUI, CLI, Matrix, Discord and rollback targets.                  |
| `/extensions migrate-settings --old-clients-stopped` | Explicit offline conversion of all retained settings values on the selected session; any corrupt value or failed write aborts the conversion. |
| `/extensions settings <name>`                        | Reads both retained and native settings without converting anything; display remains lenient on read errors.                                  |

Settings are native Eidetica values and nested documents, not JSON strings hidden inside documents.
Different fields can be edited concurrently without discarding each other, including internal edits to independent nested paths.
The JSON you see in commands is an input/output format.
See the [native schema](../architecture/extensions.md#per-session-settings) for the pinned API's numeric, dotted-key and array limitations and their lossless representations.

`/extensions set` and turn-complete patches **assign** each supplied field as a whole.
For example, setting `options` to `{"limit":4}` removes old children of `options` that are not supplied; it does not recursively merge them.
Arrays are also whole values: shortening a list removes its old tail.
Competing assignments to the same field converge to Eidetica's deterministic winner, not necessarily the last wall-clock command.
Literal keys such as `a.b` remain literal, not nested path commands.
Setting a field to `null` stores null; it does not delete it.
Host APIs that deliberately replace an entire settings object still remove omitted fields.
Memory/skills attach/detach only change `attached_banks`, and `/autocompact off` only changes `enabled` on a valid policy.

This upgrade requires a coordinated cutover, **not** rolling mixed-version operation.
Do not start new writers alongside old clients, even on sessions without existing overrides.
Old Chaz 0.3.x clients only see the retained store, not native-v2 overrides.
They can show stale settings or defaults and write divergent retained values that new clients no longer use.
No automatic version negotiation or distributed fencing makes that safe.
The confirmation flag is an operator assertion, not a detector of running peers.
A source upgrade alone is not authorization to perform a live cutover.

### Walkthrough: convert a retained session safely

1. Plan an approved maintenance window and inventory **every** peer/client sharing the affected sessions, including disconnected peers and rollback binaries.
   Reconcile/synchronize their pending old writes to a common session frontier while still on old clients, then stop all executors/daemons, TUI/CLI processes, Matrix/Discord bridges and other session-sharing writers/readers.
   Prevent old clients from reconnecting; if a peer's pending history is unknown, stop here rather than converting a disconnected copy.
   Back up each peer's complete Eidetica state and record the synchronized frontiers and old/new binary versions.
   Check the original extension names too: old clients interpreted dots as storage paths.
   If any retained extension name contained dots, stop and verify/repair its old keys from the catalog and backup before automatic conversion; the converter cannot reconstruct ambiguous historical names.
2. Install Chaz >= 0.4.0 for **all** clients, without restarting normal execution.
   Use one nominated upgraded peer's offline `cmd` interface, selecting each retained session explicitly (replace config/session names with your actual ones):

   ```sh
   chaz --config config.yaml --session work cmd '/extensions migrate-settings --old-clients-stopped'
   ```

   Expected output for a session with two retained overrides:

   ```text
   Converted 2 retained extension settings values to native v2. Only Chaz >= 0.4.0 clients may share this session.
   ```

   Do not independently convert stale copies on other peers.
   On a fresh/already converted session, the count is `0`.
   Conversion preserves scalar, object and array values, including explicit nulls and numeric precision; it also accepts the earlier hex-key/JSON-leaf format.
   Retained stores/history are not deleted, but native overrides take precedence and old clients must stay stopped.

3. If conversion fails, no partial conversion is committed.
   For example, corrupt retained JSON reports an error beginning:

   ```text
   Error: Settings conversion aborted: invalid settings for extension 'memory'
   ```

   Keep normal execution stopped, diagnose/repair the identified retained data from the backup using authorized tools, then retry.
   Omitting the confirmation flag prints usage instead of converting.
   Ordinary edits to an unconverted value also refuse with `retained extension settings require offline conversion`; no background fallback rewrites it.

4. Synchronize the conversion from the nominated upgraded peer to every other upgraded peer before allowing normal execution again.
   Verify the settings, especially explicit `enabled: false`, on each peer and reopen the session to confirm them.
   Then resume only upgraded clients and test an independent-field edit from two clients, for example a label and a custom limit.
   Repeat for every retained session, including inactive sessions before reopening them.
5. Do **not** roll back only the binary after conversion: the new data and history have synchronized.
   Recovery requires keeping incompatible clients stopped and a coordinated restore of the pre-cutover state across all participating peers (or an explicitly designed reverse migration).
   Reconnecting an old/unrestored replica can reintroduce incompatible writes; keep backups and version/frontier custody until the cutover is accepted.

## What "active on this session" means

Activation status is **per session**, persisted in the session's
eidetica DB, and syncs along with the session via eidetica's
replication. The same chaz binary can have one session with `memory`
disabled and another with it enabled.

When a session is opened on a peer where the binary supports an
extension that didn't exist when the session was last touched, that
new extension is default-activated on the first executor registration. When a
session is opened on a peer where the binary is missing an extension
that the session had been using, the activation event for that
extension stays in the log but does nothing — chaz can't load code
it doesn't have. Re-opening the session on a peer that has the
extension reactivates it from the existing log.

## Context projection grants

An extension can offer a **context projector**: code that sees the
request about to be sent to the model and returns a reshaped one, such
as recall inserted near the end, a large old tool output replaced with a
stub, or secrets redacted. It runs before every model call of a turn,
including each step of a tool loop, not once per turn. The required baseline selection runs before this optional projection chain.

What is automatic and what you control:

- **You grant it.** Only extensions listed in `context_projection` in
  the config ([reference](configuration.md#extensions)) ever run as
  projectors. Installing or `/extensions add`-ing one is not a grant.
- **Activation still applies.** A granted projector runs only while the
  extension is active for the session and the responding agent.
  `/extensions remove` stops it from the next model call, even mid-turn.
  Session removal and agent opt-outs also stop the extension's tools at
  their next actual execution; changing model-facing declarations does
  not freeze earlier execution permissions.
- **Authority is per grant.** `conversation` projectors cannot change the
  system instructions or the tool list the model sees. `full_context`
  projectors can, but they can only hide or re-describe tools the turn
  already has. Neither affects what tools actually run.
- **The originals are kept.** The session transcript, the stored tool
  results, and the next call's starting point are the unprojected
  originals. A projection never becomes history.

The host checks every projector's output: tool calls and their results
must stay paired and unaltered (a whole old exchange may be dropped),
opaque provider data must match, the current turn's own tool exchanges
must stay, and the whole request must fit the model's context budget.

Failure modes:

| Situation                                                | `required: false`                       | `required: true`                      |
| -------------------------------------------------------- | --------------------------------------- | ------------------------------------- |
| Extension missing, inactive, or not offering a projector | Skipped; never called                   | Turn ends with an error; nothing sent |
| Projector errors, panics, takes over 30 s                | Skipped; earlier projectors' edits kept | Turn ends with an error; nothing sent |
| Output breaks a rule above                               | Output discarded; earlier edits kept    | Turn ends with an error; nothing sent |
| Request over budget after every step                     | Turn ends with an error; nothing sent   | Turn ends with an error; nothing sent |

Mark a projector `required` when sending without it would be wrong, as
with redaction. Leave it optional when it only saves tokens.

## Walkthrough: a required projector that gets switched off

Scenario: your config grants a `redactor` extension as a required
conversation projector, and someone disables it in one session.

1. The grant in `config.yaml`:

   ```yaml
   context_projection:
     - extension: redactor
       required: true
   ```

   Every model call in every session now passes through `redactor`
   first.

2. In one session, someone runs:

   ```
   /extensions remove redactor
   ```

3. The next model call in that session is refused before anything
   reaches the model provider. The turn ends with an error entry:

   ```
   Error: required context projector 'redactor' is unavailable: it is not active for this session and agent
   ```

   If the extension is not installed on this peer at all, the reason
   reads `no instance exists for this agent or session` instead.

4. **Recovery:** run `/extensions add redactor` in that session and send
   the message again. To let the session continue without redaction,
   set `required: false` (or remove the entry) and restart chaz; the
   projector is then skipped wherever it is inactive.

## Walkthrough: disable scheduling for one agent in a shared room

Scenario: three agents (`chaz`, `nova`, `archivist`) share one Matrix room. You want `nova` to stop being able to schedule itself — but `chaz` and `archivist` should keep their schedulers.

1. From the TUI or Matrix room, while `nova` is the responding agent, scope the change to the agent:

   ```
   /extensions remove schedule agent
   ```

   This writes a `Deactivated` event to `nova`'s Living Agent DB. The session's active set is untouched.

2. Verify with `/extensions`. While `nova` is responding you'll see:

   ```
   ✗ schedule [0.4.0] — Command, Tool  (session: on, agent: off)
   ```

   Switch the responding agent to `chaz` (`@chaz: …` in the room) and run `/extensions` again — `schedule` is `✓` for `chaz`. The opt-out only narrows `nova`.

3. Confirm `nova` can't use the surface. Have `nova` try:

   ```
   @nova: schedule a daily summary for 9am
   ```

   The `schedule_*` tools aren't in `nova`'s tool list any more. If `nova` (or you, while `nova` is responding) tries `/schedule list`, the dispatcher returns:

   ```
   /schedule is provided by the 'schedule' extension, which is not active on this session. Use `/extensions add schedule` to enable it.
   ```

   (The slash-command check fires on the session set; for an agent-only opt-out the slash command still works for other agents in the same session — only the tools disappear for `nova`'s turns.)

4. **Recovery**: to undo the opt-out, run `/extensions add schedule agent` while `nova` is responding. The agent's DB records an `Activated` event that clears the opt-out; the next `nova` turn picks it up.

5. **Cross-peer note**: agent opt-outs travel with the agent DB through eidetica sync. If `nova` is co-owned with another peer, that peer also stops surfacing `schedule` for `nova` once the event has synced — no need to repeat the command there.

## Matrix syntax

In Matrix rooms, the command works the same way under the `!chaz`
prefix:

```
!chaz extensions
!chaz extensions add memory
!chaz extensions remove memory
!chaz extensions remove schedule agent
!chaz extensions settings schedule
!chaz extensions set schedule poll_secs 60
```

## Where extensions come from today

Native extensions are compiled into the binary. Each configured MCP server also supplies tools through the built-in MCP adapter; that does not load new native hooks. Syncing an activation record does not install code, and Chaz cannot load extension code from Git, IPLD, an Eidetica database, or a WASM file. See the [author contract](../architecture/extensions.md#author-contract) for the Rust interface, lifecycle and runnable example.

## Durable context is an explicit write

A context projector changes only the next request. A durable contributor
intentionally stores conversation text and strategy state in the session's
Eidetica database, so they survive reopen and sync to the session's peers.
No shipped extension uses this endpoint yet. It is available to trusted
in-tree extensions without a feature flag or plugin loader.

| Setting                       | Default | Meaning                                                                                                                                     |
| ----------------------------- | ------- | ------------------------------------------------------------------------------------------------------------------------------------------- |
| `durable_context[].extension` | —       | Contributor's manifest name; distinct names run in list order.                                                                              |
| `durable_context[].required`  | `false` | Stop dispatch if this contributor is absent, inactive or fails. Optional failures discard the new batch and require a valid committed view. |

Installation and activation are not write grants. The responding agent and
session bound the contributor's text/state namespace, with session instances
taking precedence over agent and global instances. It cannot write another
extension's state. The host commits a batch and its dedup receipt together,
then builds context. A retry of the same request does not inject again; a new
request may. This also applies after reopening the session.

Stored text is escaped conversation data, not a new instruction or tool grant.
Current instructions and tools always come from current authority. Disabling
the extension hides its durable text at the next model call but does not erase
its records. Re-enabling it can expose those records again. Contributions are
retained independently of compaction summaries and must still fit the request
budget. An oversized request is refused, not silently sent or summarized.

Do not use this capability to persist private external recall into a synced
session. It grants no new audience, auxiliary model calls or retention policy.
The legacy schedule-turn path cannot create a contribution without a durable
request identity; optional writes skip and required writes refuse there.

## Walkthrough: retry and disable a durable contributor

This example assumes your trusted in-tree extension `notes` provides the
`DurableContextContributor` endpoint and returns one text item, `remember this`.
It is an example consumer, not a preinstalled extension.

1. Grant it and restart with the updated config:

   ```yaml
   durable_context:
     - extension: notes
       required: true
   ```

   Send a message. The model sees this host-framed User item only after its
   batch has committed:

   ```text
   <custom_context>
   remember this
   </custom_context>
   ```

2. If the turn is interrupted, retry that same request. Reopening the session
   does not change the result: the stored receipt prevents a second injection.
   A later, genuinely new message has a distinct invocation and can add notes.

3. Disable `notes` with `/extensions remove notes`. The next turn is refused
   before any provider request, with this error entry:

   ```text
   Error: required durable contributor 'notes' is unavailable or inactive
   ```

4. Recover with `/extensions add notes`, then send a new message. The refusal
   above is recorded as a completed error, so `/retry` cannot reopen it; an
   earlier interrupted request can still be retried. To continue without notes,
   remove its grant or set `required: false` and restart. Optional failure keeps
   earlier committed batches only if the database view remains coherent;
   storage corruption is never a reason to use a stale in-memory fallback.

## One required context strategy

`baseline_context` ships in the normal build and is selected by default.
It keeps the existing layout: current instructions, recent selected history
with complete prior tool exchanges when they fit, ephemeral recall, then
explicit durable contributions. The newest selected entry remains included;
an oversized final request is refused at dispatch rather than silently sent.

| Control                                    | Default                                   | Meaning                                                                                    |
| ------------------------------------------ | ----------------------------------------- | ------------------------------------------------------------------------------------------ |
| `context_strategy.extension`               | `baseline_context`                        | Required installed selection provider; replacement is explicit.                            |
| `baseline_context` session setting `cache` | Last tool, system, latest user; 5 minutes | Typed anchor/TTL choices, not provider fields.                                             |
| `cache.anchors`                            | `["last_tool", "system", "latest_user"]`  | At most four anchors; `{"message": 1}` selects a final-request conversation item by index. |
| `cache.ttl`                                | `five_minutes`                            | `five_minutes` or `one_hour`; unsupported providers omit markers.                          |

Selection is a permission boundary, not an optimization with a hidden fallback.
Disabling or losing the configured strategy stops the next model call, including
an active tool loop. Another trusted in-tree extension can replace it through
`context_strategy.extension`; it must publish `ContextStrategy` and be active.
Activation alone cannot select a replacement or grant it extra tools.

The host reads a coherent Eidetica view. The extension chooses scoped references;
the host renders transport framing, complete native exchanges and durable text,
and assigns source identities. The selected name and settings are recorded in
session-backed, agent/extension-scoped `context_selections` state. Session settings
remain in `extension_settings_v2` and are read anew each turn. Neither is a saved
model request or an execution grant. There is no projection cache.
See [upgrading session readers](#upgrading-session-readers) before sharing a session
with a daemon that writes native records.

Native memory recall still uses its existing activation, bank eligibility,
query extraction and per-bank search budgets. Its typed invocation carries the
agent, session and request identity plus recent message text. Recall is still
ephemeral: changing recall does not accumulate old tails in the session. A recall
failure keeps the successful required selection; it never substitutes another
strategy. Persisting recall requires a separate explicit durable contributor
and grant; native memory does not install one.

Adapters map selected anchors to supported wire fields. Native Anthropic and
OpenRouter's Anthropic models support explicit markers; other OpenAI-compatible
providers receive no markers. A message anchor stays on that item's last block,
even if Anthropic coalesces adjacent User messages. Marker placement does not
prove a provider cache hit, and the default policy is unchanged.
If an optional durable contribution is revoked, the host removes its message
anchors and remaps the remaining anchors before projection. A projector that
changes message positions must update its returned cache indices as well.

## Upgrading session readers

| Session record       | What it holds                                                           | When it changes                                                     |
| -------------------- | ----------------------------------------------------------------------- | ------------------------------------------------------------------- |
| `extension_outputs`  | Each publisher's status-bar labels and text.                            | A changed publication replaces it; a vanished publisher is removed. |
| `context_selections` | The strategy name and settings last recorded for an agent and strategy. | A successful selection with different settings replaces the record. |

These stores use versioned native Eidetica records. New Chaz binaries also read
retained JSON-text records. There is no conversion command or background rewrite:
unchanged records keep their original format until replaced or removed. The session
DAG and its old entries are not rewritten. This is separate from
[`/extensions migrate-settings`](#coordinated-settings-cutover).

1. Before starting a daemon or other executor with native writers, upgrade every
   client that reads or writes these stores on shared sessions, including the TUI.
   Keep a consistent pre-cutover backup if you need to roll back the binaries.
2. Reopen a session with the upgraded TUI and send a normal turn. Status still
   appears in the strip, and the configured strategy still controls selection.
   A recorded selection does not grant the strategy permission to run.
3. If a client was missed, an old TUI can fail to refresh a converted status row,
   and an old executor can stop before a model call when its selection has already
   been converted. An old executor reports:

   ```text
   Type mismatch in store 'context_selections': expected String, found Doc
   ```

   Upgrade the missed client rather than clearing a store. An old lenient reader may
   just omit the native status rows, so a blank strip does not prove no one published.

Once native writes have occurred, switching binaries back does not roll back the
session. Keep the newer record readers, or restore the pre-cutover data on all
sharing peers as a coordinated recovery; that loses later changes. Do not rejoin
peers that still hold the newer history to the restored session. Mixed old/new
writers and in-place downgrade are not supported.

## Walkthrough: change cache settings and recover a disabled strategy

1. Inspect and change the baseline's session settings:

   ```text
   /extensions settings baseline_context
   Settings for 'baseline_context' on this session:
   {}
   /extensions set baseline_context cache {"anchors":["last_tool","system","latest_user"],"ttl":"five_minutes"}
   Set baseline_context.cache = {"anchors":["last_tool","system","latest_user"],"ttl":"five_minutes"}
   ```

   The next turn reads the new setting. This example keeps the default policy;
   changing TTL or anchors is a deliberate operator choice, not an automatic
   optimization. Invalid types, indices or more than four anchors stop selection.

2. Disable it in this session:

   ```text
   /extensions remove baseline_context
   ```

   Send a new message. No provider request is sent; the error reads:

   ```text
   Error: required context strategy 'baseline_context' is unavailable or inactive
   ```

3. Recover with `/extensions add baseline_context`, then send a new message.
   The refusal was recorded as a completed error, so it is not a retry target.
   An earlier interrupted request can still be retried through the usual path.

4. To use a replacement, install its trusted in-tree implementation and activate
   it, then restart with:

   ```yaml
   context_strategy:
     extension: my_context
   ```

   `my_context` now owns selection. Removing it refuses dispatch even though
   `baseline_context` remains installed. No external loader or Cargo variant
   is needed or provided.

## Pointers instead of old tool payloads

`context_prune` ships in the normal build, but does not substitute anything by
default. It needs an operator `context_projection` grant, current session/agent
activation, and the session setting `enabled: true`. Keep the grant optional:
pruning is an optimization, not the required context strategy.

| Setting or tool                   | Default  | Meaning                                                                                      |
| --------------------------------- | -------- | -------------------------------------------------------------------------------------------- |
| `context_prune.enabled`           | `false`  | Substitute eligible historical results in outgoing requests only.                            |
| `context_prune.min_bytes`         | `16384`  | Minimum retained result size in UTF-8 bytes.                                                 |
| `context_prune.min_savings_bytes` | `1024`   | Minimum reduction in the framed request payload; replacements must also be strictly shorter. |
| `context_prune.exclude_tools`     | `[]`     | Tool names whose results stay unchanged.                                                     |
| `tool_history_query.reference`    | Required | `tr1:` from a tool-result pointer, or `cr1:…:<index>` from a durable automatic fold.         |
| `tool_history_query.offset`       | `0`      | Stored UTF-8 byte offset; must be a character boundary.                                      |
| `tool_history_query.max_bytes`    | `16384`  | Page bound in stored bytes, from 1 through 16384.                                            |

The thresholds deliberately leave small results alone. No model chooses them,
no summary is generated, and no auxiliary inference runs. A pointer reports
the recorded byte length, content hash, stored truncation marker and recovery
call. The host preserves the tool-result envelope, call arguments, identities,
order and opaque provider continuation data.

Only successful results in completed historical exchanges are eligible.
Current or incomplete exchanges, recovery-tool output, and bodies already
edited by an earlier transform stay unchanged. If the model-facing tool list
omits `tool_history_query`, no pointers are emitted. The selected required
strategy still controls which exchanges enter the request; pruning does not
retrieve extra history or silently replace that strategy.

### Retained evidence is not an archive promise

Recovery reads existing Eidetica `turn_transcript` records. The reference binds
the session and immutable recorded source, including its bytes. It survives a
real database reopen and context compaction because neither a visible-vector
index nor an in-memory replacement map participates in its identity.

A reference is not permission. Recovery requires the normal current tool grant
for `tool_history_query`, current extension activation and session participation,
and current scoped visibility of the original source tool. Living Agent
participation requires its current Active Write key, even if the roster cache
still lists it. Detaching the last agent denies recovery from an already-running
turn; an empty roster does not restore legacy access. Removing that source
from the caller's allowed tools makes its results unavailable to recovery.
Session/agent extension revocations attenuate this scope. Possessing a synced
database or a `full_context` projection grant alone does not grant recovery or
permission to execute the original tool. Reading evidence never executes it;
filesystem/network execution grants remain separate resource permissions.
Compaction hides context, not retained evidence authorized under this scope.

`status: "missing_or_not_authorized"` reports an unavailable source without
revealing whether it exists elsewhere. `stored_truncation_marker: true` reports
the recording bound's marker; legacy records have no independent truncation
bit, so even a literal marker is reported conservatively. Recovery promises
only recorded, retained bytes after tool hooks, security scanning and recording
bounds. It cannot restore earlier output, bytes never recorded, or sources
removed by a future retention policy.

Disabling `enabled` stops all substitutions on the next logical call. The
required baseline exposes retained originals under its normal selection and
budgeting policy. If the resulting request exceeds the final budget, the host
sends nothing; it does not secretly keep a disabled pruner running. Re-enabling
reconstructs fresh pointers from current sources and settings. There is no
persisted replacement state to leak across toggles. Optional read/projector
failure keeps the preceding accepted request, including required transforms;
the remaining chain and final budget check still run.

### Walkthrough: enable, recover, and disable

1. Add an optional grant to `config.yaml` and restart your disposable/test peer:

   ```yaml
   context_projection:
     - extension: context_prune
       authority: conversation
       required: false
   ```

   Permit `tool_history_query` and the desired original source tools in the
   agent's allowed tools. Activate the extension if it was removed:

   ```text
   /extensions add context_prune
   /extensions set context_prune enabled true
   Set context_prune.enabled = true
   ```

2. Complete a turn that produces a large tool result, then send another message.
   The historical result can become a pointer inside the same `tool_output`
   envelope. Copy its `tr1:` reference into a recovery call (replace `REF` with
   the full reference):

   ```json
   { "reference": "REF", "offset": 0, "max_bytes": 4096 }
   ```

   `tool_history_query` returns JSON with `status: "retained"`, `content`,
   `stored_bytes`, `sha256`, `stored_truncation_marker` and `next_offset`.
   Request the next page using that offset until `next_offset` is `null`.
   Reopen the peer or compact context and the same authorized reference still
   resolves while its records are retained.

3. Remove the source tool from the caller's allowed tools and try the reference
   again. The response reports:

   ```json
   {
     "reference": "REF",
     "status": "missing_or_not_authorized",
     "offset": 0,
     "next_offset": null,
     "stored_bytes": 0,
     "sha256": null,
     "stored_truncation_marker": false,
     "content": ""
   }
   ```

   Restore the source-tool allowlist to recover access. A foreign-session or
   forged reference returns the same unavailable status. Removing the recovery
   tool itself instead prevents tool execution.

4. Stop substitutions without revoking read-only recovery:

   ```text
   /extensions set context_prune enabled false
   Set context_prune.enabled = false
   ```

   Send another message: original historical payloads return, subject to normal
   baseline budgeting. An over-budget final request is refused before provider
   dispatch. Set `enabled true` again to reconstruct pointers, or remove the
   optional projection grant to stop projection everywhere on this peer.

## Model-assisted session names

`session_naming` is a built-in extension. It adds no tool to the main model.
It is active by default, but automatic calls are off unless enabled. Set an agent default in **Peer Settings → Extensions → Edit agent defaults**, or override it in **Session Settings → Extensions**. A session override wins over the agent default; Reset restores inheritance. To enable automatic naming for just this session:

```
/extensions set session_naming enabled true
```

| Setting / command                     | Default | Effect                                                                                                                                   |
| ------------------------------------- | ------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| `enabled`                             | `false` | Attempt naming after a successful, nonempty top-level reply.                                                                             |
| `model`                               | `null`  | Use the effective turn model; a string selects a model through the usual configured backend routing, including `backend:model` prefixes. |
| `attempted`                           | `false` | Written before inference; set to `false` explicitly to permit one retry.                                                                 |
| `/extensions settings session_naming` | —       | Inspect settings, `status`, and `last_usage`.                                                                                            |
| `/extensions remove session_naming`   | —       | Stop the endpoint on this session; agent opt-outs work too.                                                                              |
| `/name <text>`                        | —       | Set an explicit name; automatic naming never replaces it.                                                                                |
| `/name`                               | —       | Clear the name; does not reset the naming attempt.                                                                                       |
| `/autoname`                           | —       | Generate now: one call that (re)writes name and description, whether or not `enabled` is set. See [Generate now](#generate-now).         |

The first eligible turn spends at most one auxiliary completion: 192 output tokens and a 10-second deadline, without tools or retries.
That one reply supplies both a name and a one-sentence description; the description fills only an absent [session description](tui.md#session) and an unusable one never costs the name.
For Chat Completions servers that require the legacy `max_tokens` field, configure the backend's [auxiliary output-limit dialect](configuration.md#auxiliary-output-limits-use-an-explicit-chat-dialect); the default remains `max_completion_tokens`.
Naming runs in the background: neither the successful reply nor its end hooks wait for the auxiliary completion.
Observations serialize per session, so a later turn cannot start a second naming call while the first is pending.
The attempt marker persists with the session, so restarting the daemon, clearing the name, or removing/re-adding the extension does not repeat inference.
There is no periodic renaming: automatic naming **preserves every existing name and description**, including manual values and values generated earlier.
Replacing them is always an explicit [Generate now](#generate-now).
An explicit rename made while inference is in flight is rechecked before applying the result.
Child-agent turns and silent replies do not trigger naming.
Settings changes take effect on the next eligible turn; they do not start inference by themselves.

### What the naming model sees

The extension receives the public context of the final model request plus the final reply: assembled system content (including skills, memory and room notes), selected session messages and summaries, historical tool exchanges, and this turn's tool calls/results.
It observes the accepted request after context projection, so extension edits and revocations match what the main model saw rather than an earlier baseline.
The tool definitions available to the main model are included as reference data, not executable tools.
This is **not** a short last-message excerpt or a second read of the session's entire history.
Existing summary boundaries, context projection, context-budget truncation and tool-result truncation/wrappers remain in force.
Opaque provider continuation fields (including hidden reasoning), opaque response metadata extras, excluded audit entries and other sessions are deliberately not exposed.
A known smaller naming-model window causes a failed attempt rather than silently shortening the context.
Selecting another model sends this same public context to that model's configured backend; choose it with the same care as the session model.

Names must be nonempty, one line, at most 80 characters, and pass the runtime's secret-leak scan.
Descriptions follow `/description`'s rules (one line, at most 200 characters) and the same scan.
An unavailable model, timeout, tool-call response, invalid name or name already taken by another session leaves the user reply intact and consumes the attempt.
`status` is `attempting`, `named`, `preserved` (a name appeared during inference), or `failed`.
Stopping the originating turn, closing its session, or shutting down the daemon cancels pending naming work; dropping the runtime also aborts it.
A cancellation, crash or endpoint deadline can leave `attempting`; it still prevents automatic retries.
Short-lived one-shot sessions may exit before a name is generated.
Failures are logged, not inserted as user-visible conversation errors.

Auxiliary usage metadata returned with a text response is stored separately in `last_usage` under this extension's settings, even if the resulting name cannot be applied.
It does not replace the main reply's cost or context-occupancy metadata and is not included in `/costs` or the main turn's usage totals.
Failed/truncated requests and rejected tool-call responses have no retained auxiliary usage; their provider-side cost can be unknown, **not zero**.
The configured backend/proxy still sees the request.
The selected model's API is preserved: Chat Completions, Anthropic Messages, or Responses, with a native output limit on each.
Naming does not invoke context projectors again or replay opaque provider continuation items.
Names use the existing session metadata and peer-local name index, so session lists and open TUI tabs update through the normal session-write notification.
As with `/name`, a name collision is an error, not a reason to take over another session's alias.

### Walkthrough: name a troubleshooting session and retry a failed attempt

1. Open an unnamed session with `/new`, then enable naming:

   ```text
   /extensions set session_naming enabled true
   Set session_naming.enabled = true
   ```

2. Ask the agent to diagnose a migration problem.
   It replies without waiting for naming; the reply text is never changed by naming.
   While the auxiliary request is pending, you can continue the conversation and settings may show `"status": "attempting"`.
   When the auxiliary request returns `Migration diagnosis`, the open tab and session picker show `Migration diagnosis`, and `/join Migration diagnosis` resolves through the same alias index as `/name`.
   `/extensions settings session_naming` now includes `"status": "named"` and `"attempted": true`.
   Further turns do not rename it or spend another naming call.

3. In another unnamed session, enable naming and let a turn succeed while the backend fails the subsequent auxiliary request.
   The naming failure does not change the main reply.
   With no explicit naming-model override and a failed auxiliary request, inspection shows:

   ```text
   /extensions settings session_naming
   Settings for 'session_naming' on this session:
   {
     "attempted": true,
     "enabled": true,
     "last_usage": null,
     "status": "failed"
   }
   ```

4. Restore the backend, then explicitly allow one retry:

   ```text
   /extensions set session_naming attempted false
   Set session_naming.attempted = false
   ```

   Send the next user prompt; its successful reply triggers one fresh naming attempt.
   Alternatively, use `/name Migration investigation` for a manual name with no naming-model call.
   To replace an existing name, use `/autoname` instead (see the next walkthrough).

### Generate now

`/autoname` (TUI: **Settings → Session → Overview**, key `g`) is an explicit action, separate from the `enabled` preference.
It is how to name a session without turning on automatic calls, and how to regenerate a name or description that already exists.

- **One request, one call.** An eligible invocation sends one auxiliary completion to the session's executor, with the same output limit, deadline and tool refusal as automatic naming. Nothing runs when you open, save or reset settings.
- **Independent of automatic naming.** It works with `enabled: false`, and it neither reads nor writes `attempted`; it never enables later automatic calls. It still requires `session_naming` to be active for the session and agent, so `/extensions remove session_naming` or an agent opt-out also stops it.
- **Same settings.** `model` resolves as for a turn: a session pin, then the current agent's preference, then the turn model. Usage is stored in `last_usage` and `status` becomes `generated`, `preserved` (nothing changed) or `failed`.
- **Replaces, but never over an edit.** Both fields are read before inference. Each is written only if it still holds that value, so a `/name` or `/description` made while the call is pending wins and is reported. An invalid, secret-bearing or already-taken suggestion leaves that field unchanged with a note.
- **Narrower context.** Generate now runs outside any turn, so it sends a transcript of the session's context messages, directives and summaries since the last summary — the same material `/compact` reads — with no system prompt, tool definitions, tool output or audit entries.

### Walkthrough: generate on demand, and keep an edit made meanwhile

1. In a session with automatic naming off, after a few turns about a database migration:

   ```text
   /autoname
   Session name set: Migration diagnosis
   Session description set: Diagnosing a failed schema migration on the staging database.
   ```

   The tab, the session picker and `/info` show the new values. `/extensions settings session_naming` shows `"status": "generated"`, the call's `last_usage`, and no `attempted` marker.

2. Run `/autoname` again and, while it is pending, set a description yourself from another client:

   ```text
   /description Staging migration post-mortem
   ```

   The pending generation then reports:

   ```text
   Session name set: Staging migration rollback
   Description not changed: edited during generation
   ```

   Your description is kept and the name is regenerated.

3. With no messages yet, the command refuses without a model call:

   ```text
   /autoname
   Command <command-id> failed: the conversation has no messages to name yet
   ```

## Automatic compaction

`autocompact` keeps a long session or a long tool loop inside the model's context window by summarizing older messages, the way [Pi](https://github.com/earendil-works/pi) does.
It is off until you turn it on for a session.

| Command or setting      | Default               | Meaning                                                                                                                                   |
| ----------------------- | --------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- |
| `/autocompact`          | —                     | Show the settings and the last compaction status, including provider-reported summary usage.                                              |
| `/autocompact <length>` | —                     | Turn on with this trigger. `27000`, `27k` and `27K` all mean 27,000 tokens; zero, negative, fractional or overflowing values are refused. |
| `/autocompact on`       | —                     | Turn on at the default trigger.                                                                                                           |
| `/autocompact off`      | —                     | Stop new automatic summaries. Manual `/compact` and existing history are unchanged.                                                       |
| `enabled`               | `false`               | Allow automatic summary calls for this session. `/autocompact on`, `off` or a length changes this setting.                                |
| `trigger_tokens`        | unset = 80% of window | Estimated size of the next model request that starts a summary. Never above the request budget.                                           |
| `keep_recent_tokens`    | `20000`               | Recent messages kept word for word (Pi's default), capped at half the trigger.                                                            |
| `summary_max_tokens`    | `8192`                | Output ceiling for one summary call, bounded by the backend ceiling and remaining model window. A ceiling, not a target.                  |
| `cache_aware`           | `false`               | Require scoped history and known cache prices/lifetime before preparing. Fenced writer fixtures only.                                     |

Change `keep_recent_tokens` and `summary_max_tokens` with `/extensions set autocompact <key> <value>`.
Settings and activation changes take effect on the next turn, as with other extensions.

### What gets summarized, and what never is

Counts are Chaz's local estimate of the **next complete model request** (instructions, tool schemas, messages and tool results), not billed tokens or session totals.
When the estimate reaches the trigger, Chaz walks back from the newest message, keeps about `keep_recent_tokens` of recent history, and cuts at a user or assistant message, never between a tool call and its results.
Everything before the cut is summarized, including completed tool exchanges from earlier in the request that is still running.
A long tool loop can therefore keep working after its early results no longer fit.

These are never summarized: your current message, queued messages and a retried request; instructions; extension context tails, injections and durable contributions; tool calls that have not finished.
They stay word for word in the same place.
Older history and the active request's earlier work get separate summaries, so the summary of earlier work sits after your message, not in place of it.
A later compaction updates the previous summary with only the newly covered messages rather than re-reading everything.

### When it runs, and what it costs

By default the summary is prepared in the background while the agent keeps calling tools; it takes effect at the next model call after it is ready.
Nothing is restarted: tool results, approvals and call order stay as they were, and no tool runs twice.
Only when the next request would be over the request budget does the call wait for the summary.

A preparation makes at most two tool-free calls (older history and active-request prefix), one at a time.
Each summary is one tool-free call to the turn's own model and backend, separately metered: its usage appears under `/autocompact`, not in the reply's token counts.
Turning the feature on authorizes these calls under the existing backend access and budget limits.
They use the backend's configured request timeout.
Completed summary calls keep their reported usage even if a later segment is cancelled. Provider errors or cancellation of an in-flight call may leave that call's usage unknown; estimates are not substituted for it.
There is one summary in flight at a time and no automatic retry.

In ordinary sessions, automatic summaries replace history only in what the model is sent.
The transcript, `/print` and tool-result records keep every original message.
Summaries are local to the running turn; a later turn may summarize its selected history again.
They do not change which summaries other agents or peers consume.
The summary is labelled as a record of earlier messages, not instructions; that framing does not guarantee a summary is faithful.

### Durable citations and cache timing in the fenced fixture

The [fenced ConversationStore fixture](../architecture/sessions.md#conversationstore-v1-reads-and-fenced-writer-fixtures) reuses an applied fold on later turns.
Its automatic summaries carry a host-assigned `cr1:` reference with a range of source indices.
An index addresses one covered user or assistant message, including older messages covered by a superseded fold.
The reader resolves it against the signed replacement at the accepted session history, then checks the current recovery tool grant, extension activation and session membership.
An assistant message with tool calls also requires visibility of every source tool, since removing a field would no longer be exact recall.
The returned bytes are the original stored JSON fact, not a reformatted transcript, a raw provider response or a second archive.
Legacy summaries and manually written summaries don't gain citations.

With `cache_aware: true` in the fixture, the normal size trigger still applies.
At the first call of a turn, known expiry and projected savings may justify preparing and applying the fold before sending the request.
During a turn, a recent provider-reported cache hit or write and enough projected future calls may justify background preparation despite a cache rewrite.
Both estimates include the full summary prompt and the bounded output, not stand-in prices.
An in-budget request can proceed unchanged if preparation is deferred or fails.
At hard pressure, a fully priced eligible fold does not need to pay for itself, but an unknown price or lifetime still prevents preparation and an oversized request is never sent.
The policy doesn't warm caches or prove provider savings.

In a disposable fenced session, say the summary provides `cr1:…:<index>, indices 0 through 2`.

1. With `context_prune` active and `tool_history_query` allowed, substitute the complete prefix from the summary and use index `0`: `{"reference":"cr1:…:0","offset":0}`.
   The tool reports `"status":"retained"` and a page of the original JSON bytes. Append the decoded `content` strings and follow `next_offset` until it is `null`.
2. Reopen the session; the same reference still works. If you remove the original source tool from the allowlist, a cited assistant message that called it returns `"status":"missing_or_not_authorized"` instead.
   Restore the grant to read it again; a reference from a different session stays unavailable.
3. If the test route is missing `cache_lifetime_seconds`, an above-trigger but in-budget turn sends its original context and `/autocompact` reports `Last: timing-deferred — cache-aware preparation needs scoped history, valid cache prices and a known lifetime`.
   Supply verified [model cache metadata](configuration.md#per-model-cache-metadata) before testing the priced path; no production session can opt into the fenced writer here.

### Failure modes

- A summary that fails, times out, is empty, hits its output ceiling, asks for a tool, or does not make the request smaller is discarded and reported as `failed` or `no-progress`.
  The same range is not summarized again until the history grows past it.
- A summary whose covered messages or native compaction coverage changed is discarded as `stale`. Competing manual compaction stops background preparation for the rest of that turn.
- If what must be kept word for word is itself over the request budget, the call fails with `over-budget` rather than truncating anything.
- Stopping the turn cancels a pending summary.

### Walkthrough: turn it on, watch it apply, recover from an oversized request

1. Turn it on with a 27k trigger and check it:

   ```text
   /autocompact 27k
   Autocompaction on at 27000 tokens of model-facing context.
   /autocompact
   Autocompaction: on (trigger 27000 tokens; keep ~20000 recent tokens; summary ceiling 8192 tokens)
   Usage: /autocompact [<length> | on | off]  (length: 27000 or 27k)
   ```

2. Ask for a long investigation.
   When the agent's tool results push the next request past 27,000 tokens, it keeps working while the summary is prepared, and the following model call carries it.
   Afterwards:

   ```text
   /autocompact
   Autocompaction: on (trigger 27000 tokens; keep ~20000 recent tokens; summary ceiling 8192 tokens)
   Last: applied — summarized 1 segment(s) before message 14 (estimated ~27400 -> ~14100 tokens)
   Summary call on example/chat-model: 13280 input / 912 output tokens (provider-reported where available)
   Usage: /autocompact [<length> | on | off]  (length: 27000 or 27k)
   ```

3. Failure and recovery: paste a single message larger than the model's request budget.
   Your message is never summarized, so there is nothing to compact, and the turn fails instead of sending a request that will not fit:

   ```text
   /autocompact
   Autocompaction: on (trigger 27000 tokens; keep ~20000 recent tokens; summary ceiling 8192 tokens)
   Last: over-budget — request is ~131500 tokens, over the 126000-token budget, and autocompaction found nothing more to summarize
   Usage: /autocompact [<length> | on | off]  (length: 27000 or 27k)
   ```

   Send the material in smaller pieces or switch to a larger-window model, then continue.
   `/autocompact off` stops new summaries without changing anything already in the session.

The design and its Pi source pin are in [Automatic Compaction](../design/autocompaction.md).
