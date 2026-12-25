# Tools

Chaz agents interact with the world through tools. The ReAct loop calls tools based on LLM decisions, subject to security policies and approval gates.

## Built-in Tools

Every built-in is owned by an [extension](extensions.md); disabling an extension hides its tools from the LLM. The owning extension is shown so you can find a tool's lifecycle (and disable it per-session/per-agent) at a glance.

| Tool                      | Owner      | Risk   | Approval           | Description                                                            |
| ------------------------- | ---------- | ------ | ------------------ | ---------------------------------------------------------------------- |
| `get_time`                | `system`   | Low    | Never              | Returns the current UTC time                                           |
| `calculate`               | `system`   | Low    | Never              | Evaluates math expressions (via meval)                                 |
| `describe_tool`           | `system`   | Low    | Never              | Returns a tool's description and parameter summary                     |
| `chaz`                    | `core`     | Low    | Never              | Query this runtime's session, identity, callable tools, or usage       |
| `compact`                 | `core`     | Low    | Never              | Summarize and compact conversation context                             |
| `spawn_agent`             | `core`     | Medium | UnlessAutoApproved | Submits a durable Agent job and returns its DB handle immediately      |
| `job_status`              | `core`     | Low    | Never              | Reads the durable state and typed result of an Agent job               |
| `job_wait`                | `core`     | Low    | Never              | Observes a job with a deadline, yielding the Agent's execution slot    |
| `job_reply`               | `core`     | Medium | UnlessAutoApproved | Answers a paused Agent job's question from its direct parent           |
| `spawn_worker`            | `core`     | Medium | UnlessAutoApproved | Invokes a Worker template; yields its slot while waiting synchronously |
| `worker_wait`             | `core`     | Low    | Never              | Observes one or more Workers spawned by the current invocation         |
| `shell`                   | `core`     | High   | Always             | Executes a shell command                                               |
| `read_file`               | `fs`       | Low    | Never              | Reads a text file from disk, one bounded page of lines at a time       |
| `glob`                    | `fs`       | Low    | Never              | Lists matching regular files in deterministic path order               |
| `grep`                    | `fs`       | Low    | Never              | Searches text files without shell; returns numbered matches            |
| `write_file`              | `fs`       | Medium | UnlessAutoApproved | Writes content to a file                                               |
| `edit_file`               | `fs`       | Medium | UnlessAutoApproved | Replace exact text in a file (single or atomic-multi-edit)             |
| `web_fetch`               | `web`      | Medium | UnlessAutoApproved | HTTP GET or POST requests                                              |
| `web_search`              | `web`      | Low    | Never              | Search the web; returns title/url/snippet per result                   |
| `remember`                | `memory`   | Low    | Never              | Stores a key-value fact in the agent's own memory (or a granted bank)  |
| `recall`                  | `memory`   | Low    | Never              | Searches the agent's own memory (or a granted bank) by keyword         |
| `list_memory_banks`       | `memory`   | Low    | Never              | Lists the memory banks this agent has been granted access to           |
| `browse_sessions`         | `memory`   | Low    | Never              | Lists readable sessions with the current ID, or pages chat excerpts    |
| `import_session_messages` | `memory`   | Medium | UnlessAutoApproved | Copies [selected excerpts to a bank](memory.md#session-excerpt-tools)  |
| `skill_list`              | `skills`   | Low    | Never              | List the skills available to this agent (progressive disclosure)       |
| `skill_search`            | `skills`   | Low    | Never              | Search the skill catalog by keyword                                    |
| `skill_show`              | `skills`   | Low    | Never              | Fetch a skill's body — the "activation" half of progressive disclosure |
| `schedule_add`            | `schedule` | Low    | Never              | Add a recurring agent-owned cron or interval schedule                  |
| `schedule_modify`         | `schedule` | Low    | Never              | Partial update of an existing schedule                                 |
| `schedule_remove`         | `schedule` | Low    | Never              | Delete a schedule by id                                                |
| `schedule_list`           | `schedule` | Low    | Never              | List an agent's schedules                                              |
| `schedule_once`           | `schedule` | Low    | Never              | Add a one-shot schedule firing after N seconds                         |

Built-in tools are grouped by extension. External tools from [MCP servers](mcp.md) plug in under the same policy layer and show up here too, namespaced as `<server>__<tool>` (matches the Anthropic Agent SDK / Claude Code `mcp__server__tool` convention so OpenAI-compatible providers, which reject dots in function names, accept them).

## Errors do not undo effects

A missing reply does not mean an operation failed to happen.
A POST may have been accepted, or an MCP process may have written a file before dying.
Chaz invokes each admitted tool once under its total policy timeout; it does not automatically repeat the call on network failure or timeout.
The model still receives the error and can issue a new call, so this is not an exactly-once guarantee.
Inspect the operation's state before asking it to repeat an effect.

| Failure                                     | What happens                                                                                  |
| ------------------------------------------- | --------------------------------------------------------------------------------------------- |
| Network error or timeout                    | A tool error is recorded and returned; the runtime does not resubmit the call.                |
| Active `tool_call` decision hook panics     | Execution is blocked, even after partial argument mutation; later decision hooks are skipped. |
| MCP stdio process dies                      | Connection recovery prepares later calls without replaying the failed call.                   |
| MCP HTTP rejects an issued session with 404 | Reinitialize and retry once; no-session 404 and lost send/body replies remain errors.         |

Approval, grants, and MCP tool hints do not prove an effect is safe to repeat.
Interrupted-turn recovery and the narrow checkpointed `job_wait` exception are unchanged; see [Durable turn recovery](../architecture/sessions.md#durable-turn-recovery).

### Walkthrough: a committed write with a lost MCP reply

This model-free regression uses a disposable local MCP process, not a live service:

```bash
nix run .#test -- -E 'test(mcp_stdio_process_death_is_not_replayed_by_either_layer)'
```

1. The mock `local__mutate` tool writes and flushes one effect, then exits before returning its reply.
   The first call returns this tool-result text (before XML wrapping):

   ```text
   Tool error: network error: MCP server 'local' closed stdout
   ```

   There is one effect, not two; reconnecting has not repeated the write.

2. Inspect the destination or the service's operation log before repeating a real mutation.
   If the effect already exists, keep it and do not ask the model to run it again.
   The failed result stays in history rather than being presented as a success.
3. A new, separately issued call can use the recovered connection.
   The regression issues that second call and receives:

   ```text
   ok
   ```

   It now has two effects because two calls were issued, not because the first was retried.

## Your runtime-local view

The builtin `chaz` tool is a read-only mirror of the calling runtime, not a peer-wide catalog.
It can answer where you are, who is calling, which tools are callable, and what usage is recorded in this session.
It cannot look up other sessions or agents, inspect full configuration or memory, or change anything.
The `core` extension publishes the whole bundle under one tool name; a restrictive `allowed_tools` list must include `chaz` to permit any of its queries.
Normal policy overrides, approval, timeout, rate limiting, and output safety processing still apply.
No shell, filesystem, or network capability is needed for these self-only reads.

Both `query` and `period` are required, and no other arguments are accepted.
For `session`, `agent`, and `tools`, `period` must be JSON `null`.
For `usage`, it must be `all`, `today`, `week`, or `month`.

| Query     | Result fields                                            | Meaning                                                                                                                     |
| --------- | -------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------- |
| `session` | `session_db_id`, `name`                                  | Only the current session; `name` is null if no name is available.                                                           |
| `agent`   | `name`, `call_depth`, `max_call_depth`                   | Runtime caller identity and nested spawn depth, not a ReAct iteration limit. A Worker inherits its owning Agent's identity. |
| `tools`   | `tools`                                                  | Callable tools sorted by name, within this runtime's narrowed scope and active extensions.                                  |
| `usage`   | `session_db_id`, `period`, `since`, `total`, `per_model` | Recorded Message metadata in the loaded current session; `since` is a UTC RFC3339 boundary or null for `all`.               |

Each tool row contains only `name`, `presentation`, `risk`, `approval`, `timeout_seconds`, `rate_limit`, and `effective_grants`.
Enums use their normal lowercase encodings: presentation is `full`, `brief`, `summary`, or `hidden`.
`effective_grants` has the existing shell/network/filesystem grant shape, attenuated by the session, caller, and per-tool ceilings, including persisted Agent-job ceilings.
`rate_limit` is the configured calls-per-minute limit or null, not remaining quota.
`approval` reports the resolved requirement, not a guarantee that a future call will execute automatically.
A Hidden tool is still callable and appears here as `hidden`; removing it from `allowed_tools` revokes access, while disabling its extension also removes it from this view.
Use `describe_tool` (when permitted) for descriptions and parameter summaries.

Usage periods are the current **UTC calendar** day, Monday-start week, or month, not rolling windows or local time.
Entries exactly at the boundary are included.
`total` contains `calls`, `prompt_tokens`, `completion_tokens`, `cached_tokens`, `cache_creation_tokens`, `reasoning_tokens`, `cost_usd`, and `cost_reported`.
Each `per_model` row retains `calls` plus reported-only `prompt_tokens`, `completion_tokens`, `cost_usd`, and `cost_reported`, with additive `estimated` and `coverage` fields (see [usage coverage](usage.md#reported-estimated-and-unknown)).
`calls` counts deduplicated observations, including calls whose usage is missing.
`calls` counts Message metadata records, not individual backend requests.
Usage includes all qualifying participants in this session, but excludes other sessions and the current turn's final message until it is committed.
Missing costs are not estimated; `cost_reported: true` means at least one cost was reported, not complete coverage.
With no qualifying metadata, totals are zero, `cost_reported` is false, and `per_model` is empty.
For the operator's peer-wide view, use the unchanged [usage CLI or `/costs`](usage.md).

### Walkthrough: inspect yourself, not a neighboring session

1. In a session named `planning`, let the model call:

   ```json
   { "query": "session", "period": null }
   ```

   The tool result JSON (before the runtime's safety wrapper) is:

   ```json
   { "session_db_id": "<current session DB ID>", "name": "planning" }
   ```

2. Ask who is calling with `{"query":"agent","period":null}`.
   A root Chaz runtime with a spawn ceiling of three returns:

   ```json
   { "name": "chaz", "call_depth": 0, "max_call_depth": 3 }
   ```

   Then call `{"query":"tools","period":null}` to see the current callable names and effective constraints.
   A child may see fewer tools and narrower grants than its parent; there is no option to request the parent's view.

3. Check recorded usage with `{"query":"usage","period":"all"}`.
   In a session with no Message metadata yet, the result is:

   ```json
   {
     "session_db_id": "<current session DB ID>",
     "period": "all",
     "since": null,
     "total": {
       "calls": 0,
       "prompt_tokens": 0,
       "completion_tokens": 0,
       "cached_tokens": 0,
       "cache_creation_tokens": 0,
       "reasoning_tokens": 0,
       "cost_usd": 0.0,
       "cost_reported": false
     },
     "per_model": {}
   }
   ```

4. Trying `{"query":"session","period":null,"session_db_id":"<another DB ID>"}` fails before any state is read:

   ```text
   invalid argument: Expected exactly query (session, agent, tools, usage) and period (all, today, week, month for usage; null otherwise)
   ```

   Recover by dropping the target selector and repeating the first call.
   A known foreign DB ID is not authorization, and rename/attach/configuration queries are not supported.

## Risk Levels

- **Low** -- safe operations with no side effects
- **Medium** -- operations that modify state or access the network
- **High** -- operations that execute arbitrary code

## Approval Requirements

- **Never** -- tool runs without asking the user
- **UnlessAutoApproved** -- runs automatically if listed in `security.auto_approved_tools`, otherwise asks
- **Always** -- always asks the user before running

In the TUI, [tool approval](tui.md#tool-approval) uses an inline prompt. Select `y` or `a` and type the displayed code, press `n` to deny, or click a button directly. In Matrix, approval is not yet implemented -- unapproved tools time out.

## Tool Details

### get_time

Returns the current UTC timestamp. No arguments.

### calculate

Evaluates a mathematical expression string. Uses the `meval` crate.

```json
{ "expression": "2 * pi * 6371" }
```

### read_file / write_file

Read or write files on the host filesystem. Both go through the host's `FileRead` / `FileWrite` capabilities and honour the [`FsGrant`](#capability-boundary) `allow_read` / `allow_write` allowlists (advisory path-prefix confinement; symlinks not followed).

```json
{"path": "/tmp/notes.txt"}
{"path": "/tmp/output.txt", "content": "Hello, world!"}
```

`read_file` arguments:

| Argument | Type              | Default           | Meaning                                              |
| -------- | ----------------- | ----------------- | ---------------------------------------------------- |
| `path`   | string            | (required)        | File to read                                         |
| `offset` | integer or `null` | `1`               | 1-based line number to start from; must be 1 or more |
| `limit`  | integer or `null` | fill the page cap | Most lines to return; must be 1 or more              |

The schema stays strict-mode: `offset` and `limit` are listed as required but nullable, so a strict provider sends `null` for "use the default". Older path-only calls are still accepted.

For the output model and examples, see [Paged file reads](#paged-file-reads).

### edit_file

Replace exact text in a file. Each `old_text` must appear **exactly once** in the original file. Use the `edits` array to apply several replacements atomically (all or nothing): earlier replacements cannot introduce new targets for later edits. If any targets overlap or refer to the same location, the tool rejects the batch without writing.

```json
{"path": "/tmp/notes.txt", "old_text": "TODO: implement", "new_text": "Implemented in PR #42"}

{"path": "/tmp/config.toml", "edits": [
  {"old_text": "version = \"0.3.0\"", "new_text": "version = \"0.3.1\""},
  {"old_text": "verbose = false",     "new_text": "verbose = true"}
]}
```

### web_fetch

Performs HTTP requests. Subject to network policy (endpoint allowlisting, SSRF protection). Redirects are not followed: a 3xx response reports its `Location` URL, and fetching that URL is a new request checked against the grant (see [Redirects are never followed](security.md#redirects-are-never-followed)).

```json
{"url": "https://api.example.com/data", "method": "GET"}
{"url": "https://api.example.com/submit", "method": "POST", "body": "{\"key\": \"value\"}"}
```

### web_search

Runs a search query and returns up to 10 normalized results (`{title, url, snippet}`). Typically pairs with `web_fetch` — search for a topic, then fetch the most relevant result.

```json
{ "query": "CRDT synchronization algorithms", "max_results": 5 }
```

Backends are an **ordered preference list** configured under `web_search.backends` — the tool tries each in turn and falls through to the next on any error, returning the first success. Configuration lives in [Configuration](configuration.md#web-search). Supported backends:

- **kagi** — Kagi Search API (requires `api_key`; invite-only beta)
- **tavily** — LLM-oriented search API (requires `api_key`)
- **brave** — Brave Search API (requires `api_key`)
- **serper** — Google SERP via serper.dev (requires `api_key`)
- **searxng** — any SearxNG instance (requires `url:`, no key by default). Self-host or point at a public instance.
- **duckduckgo** — keyless fallback that scrapes DuckDuckGo's HTML page

Empty results are a legitimate answer and do **not** trigger failover — otherwise a bad query would mask itself by running through every backend. Only errors (network, HTTP non-2xx, bad JSON) advance to the next entry.

The tool is Low-risk and approval-free because the agent never supplies the destination URL — only a query string — and every HTTP destination is fixed by operator config.

The query is still model-chosen text sent to a third party, so each backend request is an `HttpRequest` through the tool host under `web_search`'s resolved [network grant](security.md#network-grants). A grant that excludes a backend's endpoint makes that backend fail, which fails over to the next; with network deny-all (`endpoints: []`) on any tier, every backend fails and nothing is sent. Each backend gets 15 seconds before the tool moves on. Redirects are not followed: a 3xx answer is a backend error. A private or local SearxNG instance needs `allow_private: true` on `web_search` ([migration](security.md#private-searxng-and-network-grants)).

### shell

Executes a shell command with `sh -c`. Subject to command allowlist/denylist filtering.

```json
{
  "command": "cargo test --workspace",
  "working_dir": "/srv/project",
  "timeout": 900
}
```

| Argument      | Required | Meaning                                                                                                         |
| ------------- | -------- | --------------------------------------------------------------------------------------------------------------- |
| `command`     | yes      | Shell command line.                                                                                             |
| `working_dir` | no       | Directory to run in.                                                                                            |
| `timeout`     | no       | Seconds, a positive number up to 2,147,483.647. Capped at an explicit policy ceiling; the command still starts. |

The command runs until it exits, its `timeout` expires, an explicit shell policy timeout is reached, or the user stops the turn. Timeouts and user stops kill the command's whole process group. See [Long-running shell commands](#long-running-shell-commands) for how the deadlines combine and what a stopped command returns.

**Output shape.** Results stay within 10,000 bytes, including labels, omission notices and exit status. Short results keep the existing format: stdout, then `[stderr] …` when stderr is present, then `[exit code N]` for a nonzero exit. A successful command with no output returns `[no output]`; a silent failure returns its exit-code line. Longer results label each present stream (`[stdout]` / `[stderr]`) and keep head and tail excerpts of clipped streams around a `[… N bytes omitted …]` notice. Cuts respect UTF-8 boundaries. Both streams receive preview space, with unused space going to the other stream, and the nonzero-exit verdict remains outside the clipped output.

### remember / recall

Persistent key-value memory. Pass `bank` to read or write a named bank that the agent can access. New agents start without a bank; see [Memory](memory.md#how-an-agent-gets-memory) to create one or grant an existing one. Omit `bank` only to use legacy self memory.

```json
{"key": "deadline", "value": "Friday", "bank": "project-alpha"}
{"query": "deadline", "bank": "project-alpha"}
```

There is no "global" scope: cross-agent sharing is always a bank with an explicit grant. Access is authoritatively enforced by the bank DB's eidetica `AuthSettings` — the agent's key must be authorized on the bank DB itself.

### list_memory_banks

Lists the agent's named bank references with their recorded permissions. Use these names with `remember` / `recall`'s `bank` argument. `self` appears only for agents with legacy self memory; for that source, omit `bank`.

### describe_tool

Returns a tool's description and a text summary of its parameters, within the calling agent's tool scope. Useful when Brief or Summary profiles hide those details.

Each parameter lists its type, required/optional marker, and description. Type alternatives appear in schema order, such as `integer | null` for `read_file`'s `offset` and `limit`. Missing, malformed, or unknown types appear as `any`. This is not the raw JSON Schema: constraints such as enums and nested properties are not listed separately.

```json
{ "name": "read_file" }
```

### compact

Writes the agent-provided summary as a `Summary` entry. The context builder treats the most recent Summary as the conversation start boundary, including for earlier tool calls.

A summary covers only work that has already run. Requests that have not been answered yet stay visible after the boundary: the request a turn is answering (including a `/retry` target) and any request still queued. Answered requests stay compacted. An interrupted request also stays behind the boundary until you retry it. `/compact` follows the same rule. See [Compaction](../architecture/sessions.md#compaction).

Walkthrough: a request queued behind a compacting turn.

1. You send `REQUEST-1`. While the agent is working on it, you send `REQUEST-2`, which waits in the queue.
2. The agent calls `compact` during `REQUEST-1` and then replies `FINAL-1`.
3. The turn for `REQUEST-2` sees `summary | REQUEST-2 | FINAL-1`. `REQUEST-1` is covered by the summary, but `REQUEST-2` is not, because no turn has answered it yet.
4. Failure and recovery: if the process stops after `compact` but before `FINAL-1`, `/interrupted` lists `REQUEST-1`. Later turns do not show it. `/retry <request_id>` makes it current again, so the retried turn sees `summary | REQUEST-1` rather than the summary alone.

### spawn_agent

For both spawn tools, optional `output_schema` requests a single JSON object submitted through [`finish`](#finish), not an ordinary reply. See [Structured spawn results](agents.md#structured-spawn-results) for the walkthrough.

| Field or result  | Meaning                                                                                                                          |
| ---------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| `output_schema`  | Optional object schema, validated before creating the child. Maximum 4096 compact JSON bytes and eight levels of schema nodes.   |
| `artifact`       | Validated object (up to 16384 reply bytes). Replaces the Worker `result` or leaves Agent `Succeeded.text` null.                  |
| `contract_error` | `empty_reply`, `too_large`, `invalid_json`, or `schema_mismatch`. Returned with failed state and no artifact or offending reply. |

Schema nodes require `type`: `object`, `array`, `string`, `integer`, `number`, or `boolean`. The root must be an object. Objects support `properties`, `required` (unique names declared in `properties`) and `additionalProperties` (boolean, default true). Arrays require `items`. Other keywords are rejected before submission. An `integer` can use decimal or exponent notation (such as `2.0` or `2e1`), but its value must be integral and preserved exactly in the artifact. `number` checks JSON numeric type, not exact decimal precision: fractional and exponent forms can round or underflow when parsed. Use strings if exact decimal digits are required.

For raw model calls that supply `output_schema`, Chaz rejects duplicate decoded member names and the reserved member name `$serde_json::private::RawValue` anywhere in the spawn arguments before submission. This check also rejects a reserved marker that would otherwise introduce a schema during parsing. It does not apply to calls supplied programmatically as already-parsed values. The same member-name rule applies to every object in the final reply, even in unconstrained properties; violations there return `invalid_json`.

Creates one child session DB with its Directive, publishes its ID to the watched catalog, and returns that handle before the executor accepts or runs it; use `job_status` or `job_wait` to observe completion. See [Agents](agents.md).

```json
{
  "agent_ref": "researcher",
  "task": "Find the latest papers on CRDT synchronization",
  "context": "Optional background"
}
```

### finish

`finish` is a runtime terminal action, like `no_reply`, not a registered tool. Only a spawned Agent or Worker turn with a stored `output_schema` gets it. The child needs a tool-capable model; no tool grant or allowlist entry is needed, even when ordinary tools are disabled.

Pass the object directly: `finish({"approved":true})`, not `finish({"artifact":{"approved":true}})`. It must be the sole call. If the model includes other calls, none run. Accompanying prose stays in the transcript. A valid submission ends the turn unless pending steering supersedes it, in which case the child reviews the new input and submits again.

Invalid arguments return feedback such as `schema_mismatch: check required fields, types and extra properties; retry finish`. The child gets up to three corrections per turn. A fourth rejection or ordinary final text instead of `finish` yields `contract_error: empty_reply`. Steering cannot extend the correction limit. Input still pending at the fourth rejection is reported as `NotApplied` when the attempt completes. An Agent can still send a [clarification question](agents.md#pausing-an-agent-job-for-clarification) as final text. If the parent lacks `job_reply`, the job fails without `contract_error`. An object passed to `finish` is data even if it looks like a question.

The runtime refuses the model call if the model lacks tool support, a tool named `finish` conflicts in the child's scope, or a context projector hides `finish` or changes its parameter schema in the final request. A rejected batch above 32 calls or 128 KiB of encoded response data (including provider metadata) fails execution instead of starting another correction. A backend that returns no message or text item can also report an execution error rather than an empty reply.

### job_status / job_wait

Use the `session_db_id` returned by `spawn_agent` to check a job, or wait for a bounded observation window:

```json
{"session_db_id":"<child DB ID>"}
{"session_db_id":"<child DB ID>","timeout_seconds":30}
```

`job_status` also accepts `execution_id` (with optional `search`, `offset`, and `limit` 1–50) to page through one execution branch's transcript instead of the status; see [Parallel executions of one job](agents.md#parallel-executions-of-one-job). When an ordering correction exists, `job_status` and `job_wait` wrap the status as `{"status":...,"execution_corrections":[...]}`.

The first object is for `job_status`; the second is for `job_wait` (`timeout_seconds` is an integer from 1 to 240, default 30). Both return `session_db_id` and a typed `state`: `Pending`, `Rejected`, `Queued`, `Running`, `StartedUnknown`, `Interrupted`, `NeedsInput`, `Succeeded`, or `Failed` (with attempt ID, recent-activity hint, text, or error as applicable). A timed-out wait returns current status; it does not cancel work. A start with no completion may already have caused effects: inspect and explicitly retry an interrupted request, never assume automatic replay. The one exception is a turn stopped inside a checkpointed `job_wait`: a restarted executor observes the same child again under the original absolute deadline and continues that turn without rerunning earlier work; see [Resuming a checkpointed wait after restart](agents.md#resuming-a-checkpointed-wait-after-restart). If creation returns an uncertain outcome, inspect the catalog before submitting another job; there is no stable request key or automatic submission retry. The handle does not grant session DB access. During an in-Agent wait, the parent yields its execution slot so queued children can run, then reacquires a slot before continuing. The observation deadline does not bound this subsequent capacity wait; see [Waiting without holding a slot](agents.md#waiting-without-holding-a-slot).

For a paused job, both tools return `state` as `{"NeedsInput":{"question_id":"<question ID>","question":"Which?"}}`. `job_wait` stops observing promptly on this state rather than waiting for an answer or for its deadline. Normal checkpoint retirement and slot reacquisition still apply.

### job_reply

Answers the current question of an accepted Agent job. Only the direct parent can call this tool, and only from a persisted turn. A job or question ID alone is not authorization. This tool does not apply to Workers.

```json
{
  "session_db_id": "<child DB ID>",
  "question_id": "<question ID>",
  "reply": "The second edition."
}
```

The direct parent's pinned tool scope must include `job_reply`; this protocol does not add it to older jobs or narrower scopes. All three arguments are required. Use the `session_db_id` from `spawn_agent` and the `question_id` from `NeedsInput`. The reply must be nonblank and at most 4,096 UTF-8 bytes. On success the tool returns `{"session_db_id":"<child DB ID>","state":"submitted"}`; call `job_wait` again to observe what happens next. A stale or duplicate reply fails with `stale or unknown job question`. If submission is uncertain, inspect status and the child transcript before retrying. See [Pausing an Agent job for clarification](agents.md#pausing-an-agent-job-for-clarification) for the protocol and a walkthrough.

### spawn_worker

Invokes a Worker template declared under the calling Agent. Workers are configured one-shot LLM calls — they have no identity, no keys, and no persistent state of their own; entries written to the child session are signed by the parent Agent's key. Use a Worker for focused, delegated work that doesn't need its own continuity; use `spawn_agent` when you want a named peer Agent (e.g. Chaz) with its own keys and persistent memory.

Worker templates are per-Agent (Chaz's `researcher` is distinct from Scout's `researcher`); resolution is scoped to the calling Agent only.

```json
{
  "name": "researcher",
  "task": "Read /tmp/log.json and summarise the error counts by minute",
  "tools": ["read_file", "calculate"],
  "async": false
}
```

`name` is required and selects the Worker template. `tools` narrows the resolved scope for this invocation (must be a subset of what the Worker template + parent Agent allow). `model` and `preset` are optional overrides. Unset fields on a Worker template fall back to the parent Agent's defaults. `max_spawn_depth` overrides the Worker's nested spawn-depth ceiling; it does not limit tool calls. A Worker, like an Agent, can keep calling tools before replying or ending the turn with a scoped terminal action. See [Spawn Permissions](agents.md#spawn-permissions) and [How a turn ends](agents.md#how-a-turn-ends).

By default, `spawn_worker` waits for the answer. It keeps the Agent's execution slot while registering the child and writing its Directive, then yields the slot during observation so the Worker can run even when all ten slots were occupied by parents. The runtime reacquires capacity and rechecks the parent job's execution branch before result hooks, another tool, or another model request. The default tool timeout remains 300 seconds; reacquiring capacity is outside that timeout. `async: true` returns after submission without yielding. A timeout or cancellation does not resubmit the Worker or guarantee that the child stopped; inspect its session before deciding whether another invocation is safe. See [Waiting without holding a slot](agents.md#waiting-without-holding-a-slot).

### worker_wait

| Argument          | Meaning                                                                                                                                    |
| ----------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `session_db_id`   | One child session DB ID from `spawn_worker`; returns one outcome object. Mutually exclusive with `session_db_ids`.                         |
| `session_db_ids`  | Array of 1–32 distinct, non-empty child session DB IDs; returns `{"results":[...]}` in input order, with `session_db_id` in each outcome.  |
| `mode`            | Array only: `all` (default) waits for every outcome; `any` stops waiting as soon as it observes one terminal outcome, including a failure. |
| `timeout_seconds` | Shared observation deadline, an integer from 1 to 240 (default 30).                                                                        |

An outcome has `state`: `completed`, `failed`, `cancelled`, `no_reply`, or `pending`. A committed reply or error may include `result`; structured observations use `artifact` or `contract_error` as in a single wait. `pending` means no outcome was observed for that handle before the wait returned, not that the Worker is still running. Missing, unrelated, ambiguous, or inaccessible evidence makes the request unavailable. A batch result larger than 100 KiB fails rather than returning partial JSON. `worker_wait` is not `job_wait`, does not resume across restarts, and must itself be allowed by any explicit tool list. See [Joining several Workers with one deadline](agents.md#joining-several-workers-with-one-deadline).

### skill_list / skill_search / skill_show

Progressive-disclosure access to the [skills catalog](skills.md#what-the-llm-sees). `skill_list` returns one line per available skill (`name — description`); `skill_search` filters that list by keyword. Neither loads the body. `skill_show` is what actually pulls a skill into the agent's view — call it with the name from the catalog.

```json
{ "query": "git" }
{ "skill": "release-checklist" }
```

Skills come from three sources merged at session start: disk skills shipped on this peer, skills written into the responding agent's own DB, and skills in any granted skill banks attached to the session. The merged catalog is exposed via these tools only when the `skills` extension is active for the agent.

### schedule_add / schedule_modify / schedule_remove / schedule_list

Agent-facing CRUD over agent-owned schedules, mirroring the `/schedule` slash commands described in [Agents — Schedules](agents.md#schedules). Schedules live in the owning agent's DB (not the session) and are fired by chaz's `RoutineEngine`, which sleeps until the next due fire instead of polling. `schedule_add` targets the current session (Pinned) by default, or a fresh session per fire. Pass exactly one trigger: `cron` uses 6 fields (`sec min hour day_of_month month day_of_week`), while `interval_seconds` is a fixed delay after each successful dispatch. The agent turn runs asynchronously, so an interval does not prevent overlapping turns.

`target` accepts only `"pinned"` or `"fresh"`. Pinned reuses the current session; Fresh creates a session for each fire. `schedule_add` rejects an existing ID. Use `schedule_modify` to change that row, or `schedule_remove` before adding a replacement.

```json
{
  "id": "morning-brief",
  "cron": "0 0 9 * * Mon-Fri",
  "task": "Summarize overnight activity"
}
```

For a five-minute fixed-delay check instead:

```json
{
  "id": "check-in",
  "interval_seconds": 300,
  "task": "Check for actionable updates"
}
```

`schedule_modify` accepts the same mutually exclusive `cron` and `interval_seconds` fields, plus `task`, `target`, `enabled`, `max_fires`, and `expires_at`. For example, this changes the period and pauses the schedule:

```json
{
  "id": "check-in",
  "interval_seconds": 600,
  "enabled": false
}
```

Intervals first fire after one period. A task-only or target-only edit keeps the current due time; changing the trigger or re-enabling the schedule starts a full new period. The dispatch anchor is saved across reloads and restarts. If chaz was down longer than the period, the interval fires as soon as it starts again. Missed cron ticks are skipped. Zero, chrono-unrepresentable, and overflowed-first-fire periods are rejected.

The `agent` field is optional — omit it to target yourself, or pass a display name / DB id to target another agent on this peer.

**Lifecycle bounds.** A recurring schedule can be retired automatically:

- `max_fires` — retire after this many fires. `cron` hourly + `max_fires: 8` expresses "wake hourly for 8 hours".
- `expires_at` — RFC 3339 timestamp after which it stops firing.

Whichever bound is hit first wins; both are optional (omit = unbounded). `fire_count` is tracked authoritatively in the agent DB so `max_fires` survives restarts. When a bound is reached the schedule is persisted as disabled (it shows in `schedule_list` as `(disabled)` with its `[fired N×]` count rather than being deleted, so the history stays auditable). `schedule_modify` can set/replace `max_fires`/`expires_at`; re-enabling a schedule that already passed a bound will simply retire again on its next fire.

```json
{
  "id": "check-in",
  "max_fires": 8,
  "expires_at": "2026-06-01T09:00:00Z"
}
```

Use `schedule_list` to inspect a schedule. There is no separate show tool. A failed turn does not consume a `max_fires` slot; chaz refunds the reservation and tries the interval again after its next period. To recover a schedule that reached a bound, raise or replace the bound and set `enabled` to `true` in the same `schedule_modify` call.

Schedules belong to one Agent. Only that Agent's home daemon executes them: Fresh schedules use the Agent-level home, and Pinned schedules use the Agent's home for that session. Other daemons skip the fire. Ownership changes are explicit through `/agent rehost`; this is not a distributed-locking or automatic-failover scheme.

### schedule_once

Schedule a one-shot wakeup for the calling Agent in this session after a delay. If the Agent attempts the turn, chaz normally deletes the schedule row afterward, even if the turn fails. Delivery is not guaranteed. For recurring or cross-agent work, use `schedule_add`.

```json
{
  "after_seconds": 1800,
  "task": "Check whether the build finished and report status."
}
```

- `after_seconds` is bounded to `[30, 2_592_000]` (30 seconds to 30 days).
- The wakeup time has up to 30 s of jitter past the requested delay (poll interval).
- Generated rule id has the form `wakeup-<epoch_ms>`; it surfaces in `/schedule list` and `schedule_list` with an `@YYYY-MM-DD HH:MM:SSZ` marker in place of a cron expression.
- If the session is busy when the wakeup is due, chaz can skip it before starting a turn. A skip or interruption can leave the schedule row behind without an automatic retry. Chaz does not replay a wakeup loaded after its deadline. Check the session for any work the wakeup already did before creating a new wakeup with a future deadline.

## Find files and matching lines without shell

`glob` discovers files by name; `grep` searches text one line at a time. Both are read-only tools in the `fs` extension on native Linux and macOS. Neither needs shell or write access. The host opens paths without following symlinks, including symlinks used as a starting path. Use the actual directory path instead of an alias. The host needs read and search permission on ancestor directories even if opening a known file there with `read_file` only needs search permission on those ancestors.

**Upgrading:** An Agent that enables `fs` without a tool allowlist can pick up both new tool names. At each tier independently (`security.tool_policies.<tool>.grants` and the Agent’s `grants.<tool>`), an omitted or `null` `fs.allow_read` for `glob` or `grep` falls back to that tier’s `read_file` read restriction, if configured. An explicit list takes precedence over that fallback at the same tier; `[]` denies all reads. Approval requirements and rate limits on `read_file` do not carry over: if you rely on them, configure `approval` and `rate_limit` separately for `glob` and `grep` before enabling them. No other `read_file` settings carry over. Agent and session capability ceilings still narrow every call. To keep the tools unavailable, exclude them from the tool allowlist. Previously accepted local Agent jobs keep their pinned tool lists and do not gain the new tools on restart.

Search resolves relative paths against the Chaz process working directory. When composing read limits, ambiguous pairs of roots (for example, one relative and one absolute) do not overlap. Use absolute roots in each tier to avoid this ambiguity.

For a read-only Worker, include `glob` and/or `grep` in the Worker's tool allowlist, and restrict reads in the named tool policies or the owning Agent's capability ceiling. A Worker template doesn't have a separate grants field. A restricted Worker must choose a base inside its read grant: searching a parent does not list granted subtrees.

| Arguments                                   | What they do                                                                                                                              |
| ------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- |
| Both: `path`, `offset`                      | Base directory (default: Chaz process working directory) or a single file; 1-based result offset (default: `1`).                          |
| `glob`: `pattern`, `max_results`            | Required base-relative glob; page size in paths (default: `100`, max: `1000`).                                                            |
| `grep`: `pattern`, `glob`, `max_matches`    | Required line regex; optional base-relative file glob; page size in matching lines (default: `100`, max: `1000`).                         |
| `grep`: `literal`, `ignore_case`, `context` | Literal instead of regex and case-insensitive matching (both default `false`); lines on either side of each match (`0`–`5`, default `0`). |

Use `*.rs` for files at the base or `**/*.rs` to also search subdirectories. Results use JSON-quoted paths relative to the base (just the basename for a single file), in sorted directory-entry order, depth first. For an explicit directory or file, `.gitignore` rules start at the nearest repository root within the read grant, or at the grant root if there is no repository. This lets you target a checkout directly even beneath a directory ignored by a broader search. An explicitly ignored start returns `[search path is excluded by .gitignore]`, not `[no results]`. Recursive scans still prune ignored children; when a scan enters a nested repository, it starts fresh with that repository's rules and uses the outer rules again for siblings. A `.git` directory or regular worktree marker identifies a repository without opening the marker or following its target. `.git` and its ASCII case variants, symlinks, and special files are skipped; explicitly starting inside `.git` metadata returns an error. Ignore rules match case-sensitively even on case-insensitive volumes. User-global Git ignore settings and `.git/info/exclude` are not read. `grep` skips non-UTF-8 files and files containing a NUL byte; files over 2 MiB are reported as skipped. Context is per match and can overlap.

Pages stop at the requested result count or at 2,000 lines / 51,200 bytes, notices included. Use the reported `offset` with the same arguments to continue. A full page does not check for another match, so the next page can be empty. Each page scans from the beginning; edits between calls can shift the results.

Search counts directory entries before filtering. A more selective `grep` glob can reduce file reads, but it does not prune traversal. Directories are collected before sorting, so a directory that exceeds the remaining entry budget contributes no entries. The starting path may have at most 64 components after lexical normalization, not counting the filesystem root. When you see a partial search notice, check its reason: for the 50,000-entry limit or 64-level traversal limit, choose a smaller directory or a single file instead of paging. Each call also has a 128 MiB read budget shared by `.gitignore` reads and `grep` file reads, including files without matches. The search reserves room for the next file's maximum read (plus one byte to detect overflow), so it can stop before reading the full 128 MiB. If you see `[partial search: stopped at file read budget]`, use a smaller base, or a tighter file glob for `grep`. Increasing the offset just rescans the same prefix; a tighter glob does not reduce `.gitignore` reads. An unreadable, invalid, or oversized `.gitignore` (over 64 KiB) omits the affected subtree rather than searching it without the rules.

Long grep lines show only their first 1,024 bytes (rounded down to a UTF-8 character boundary). To try `read_file`, join the reported path to the search directory (or reuse the original path for a single-file search) and pass the reported line number as the offset. This requires its own read permission and only works if the line fits in a `read_file` page.

Each process admits at most four concurrent searches. If all slots are occupied, new calls report that search is busy. Cancellation and deadlines stop traversal at checkpoints; they cannot interrupt an in-progress filesystem call. The tool runner can time out before a partial page is returned. A blocked search keeps its slot until its work exits.

### Walkthrough: search a read-only checkout

1. With `a.rs`, `b.rs`, and a `.gitignore` that excludes `generated/`, call `glob` with `{"path":"/work/project","pattern":"**/*.rs","max_results":1}`:

   ```text
   "a.rs"
   [page limit reached; continue with offset=2]
   ```

   Repeat with `offset: 2` to get `"b.rs"`.

2. If the Worker is only granted `/work/project`, using `"path":"/work"` returns:

   ```text
   Tool error: Filesystem search is outside the allowed read paths
   ```

   Recover by using the granted base. If `b.rs` has `fn parse() {}` on line 7, `grep` with `{"path":"/work/project","glob":"**/*.rs","pattern":"fn parse(","literal":true}` returns:

   ```text
   "b.rs":7
   7:fn parse() {}
   ```

## Paged file reads

A single `read_file` result is capped at **2,000 lines and 51,200 bytes, notices included**. The cap bounds what the model sees, not what the host reads: the host still reads the whole file through `FileRead` under the same grants, and paging slices the decoded text (invalid UTF-8 becomes U+FFFD, as before).

- **Short file from the start** (`offset` 1, no `limit` cutting it short, within both caps) comes back verbatim — exactly the decoded text, with no notice.
- **Anything else** is a _page_: whole lines, each with its original terminator (`\n` or `\r\n`), then one blank line and one `[bracketed]` notice. The notice gives the range shown, the file's total line count, and either `end of file` or why the page stopped (`the requested limit`, `the 2000-line output ceiling`, `the 51200-byte output ceiling`) plus `Use offset=N to continue`. A page reserves two lines and 512 bytes for the separator and notice, leaving at most 1,998 file lines and 50,688 content bytes.
- Pages end only on line boundaries, so a multibyte character is never cut. Concatenating the pages' content reproduces the decoded text, except for the separator newline added when the last file line has no final newline. The final notice identifies that case; remove that one added newline when reconstructing the text. A trailing file newline does not count as an extra empty line.
- **An oversized line** (one line over the 50,688-byte page content budget) is never cut or silently skipped. The page before it stops early; asking for it returns only a notice giving its size, a bounded shell recipe, and the offset after it (or says it is the last line).
- **Errors**: an `offset`/`limit` that is zero, negative, fractional, or not a number is rejected before the host is called. An `offset` past the last line is rejected after the authorized read determines the total. Grant denials and I/O failures from the host come back unchanged.

### Paging walkthrough

**1. Read the first page** of a 5,000-line file with short lines:

```text
→ {"path": "/var/log/app.log"}
00001 starting
…
01998 request 1997 ok

[Lines 1-1998 of 5000; stopped at the 2000-line output ceiling. Use offset=1999 to continue.]

```

**2. Pass back the notice's offset** until the notice says `end of file`:

```text
→ {"path": "/var/log/app.log", "offset": 1999}
01999 request 1998 ok
…
03996 request 3995 ok

[Lines 1999-3996 of 5000; stopped at the 2000-line output ceiling. Use offset=3997 to continue.]

→ {"path": "/var/log/app.log", "offset": 3997}
03997 request 3996 ok
…
05000 shutdown

[Lines 3997-5000 of 5000; end of file.]
```

**3. Recover from a bad offset** by requesting a range inside the file. Use `limit` when you only need a small window:

```text
→ {"path": "/var/log/app.log", "offset": 5001}
Tool error: invalid argument: offset 5001 is beyond the end of the file (5000 lines)

→ {"path": "/var/log/app.log", "offset": 20, "limit": 2}
00020 request 19 ok
00021 request 20 ok

[Lines 20-21 of 5000; stopped at the requested limit. Use offset=22 to continue.]
```

### Edge cases and failures

```text
→ {"path": "/tmp/empty.txt"}
[Empty file: 0 lines.]

→ {"path": "/tmp/notes.txt", "offset": 99}
Tool error: invalid argument: offset 99 is beyond the end of the file (12 lines)

→ {"path": "/tmp/notes.txt", "limit": 0}
Tool error: invalid argument: 'limit' must be a positive integer (1 or more), got 0

→ {"path": "/data/min.js", "offset": 2}
[Line 2 of 3 is 80001 bytes, over the 50688-byte page content budget (the 51200-byte output ceiling includes the notice), so it was not returned. Read a bounded slice of it with the shell tool (for example: sed -n '2p' FILE | head -c 50000), or use offset=3 to skip it.]

→ {"path": "/etc/shadow"}
Tool error: Filesystem read of '/etc/shadow' is outside the allowed paths
```

## Long-running shell commands

A `shell` call has **no execution deadline by default**. It runs until it exits or the user stops the turn. The model can request a finite positive `timeout` in seconds, and an operator can set a finite policy ceiling. No generic 30- or 60-second timeout is added to shell calls. Other tools keep their own defaults.

| Shell configuration / call                  | Behavior                              |
| ------------------------------------------- | ------------------------------------- |
| No policy `timeout`, no call `timeout`      | Run until exit or user stop           |
| No policy ceiling, call `timeout: 600`      | Allow up to 600 seconds               |
| Policy `timeout: 900`, no call `timeout`    | Stop at the 900-second ceiling        |
| Policy `timeout: 900`, call `timeout: 600`  | Stop at the requested 600 seconds     |
| Policy `timeout: 900`, call `timeout: 1200` | Stop at the 900-second ceiling        |
| Policy `timeout: null`                      | Explicitly remove the policy deadline |

**Policy inheritance.** Each configured field overrides only that field of the tool's default policy. For example, `approval: never` on shell preserves its `high` risk, unbounded default timeout, and all other fields. An omitted `timeout` inherits; an explicit YAML `null` means unbounded. See [Tool policy overrides](security.md#tool-policy-overrides) for all fields. For a finite shell ceiling, no other fields need restating:

```yaml
security:
  tool_policies:
    shell:
      timeout: 900 # seconds; still high risk, always asks for approval
```

The backend's `request_timeout` is a different clock. It bounds each LLM HTTP request, never a tool call.

**What a stop returns.** Chaz runs the command in its own process group, so stopping it also stops background children it started:

- **Requested timeout or policy ceiling expires.** The group is killed and the result retains partial stdout/stderr, measured elapsed time, and which limit fired. It starts with `Tool timed out after` and is recorded as timed out, not successful. The host enforces the execution limit; the runtime allows a short cleanup/reporting grace period afterward, not extra command time.
- **User stop.** Esc or `/stop` ends the turn ([Stopping a Running Turn](tui.md#stopping-a-running-turn)). The group is killed, partial output is retained, and the result is recorded as cancelled. No later tool in that batch or model request runs.

A kill's exit status is left out because it reflects the kill, not the command. A command that finishes keeps the normal format, including `[exit code N]`. A signal-terminated command reports 128 plus the signal number, as shells do.

Nothing resumes or automatically retries a stopped command. It may already have changed files or remote state; inspect those effects before explicitly running it again. A descendant that leaves the process group on purpose (for example with `setsid`) is not tracked. Its open pipes are abandoned after a short drain, and the result reports what had arrived. If a host cannot finish reporting within the runtime's grace period, the fallback result may lack partial output.

### Walkthrough: requested and capped deadlines

1. With the default shell policy, the model calls `shell` with `{"command": "sleep 65; printf 'finished\\n'", "timeout": 600}`. After approval it can run past both 30 and 60 seconds:

   ```text
   finished
   ```

   Omitting the call's `timeout` removes that per-call deadline too.

2. The operator adds `timeout: 2` under `security.tool_policies.shell` in the configuration above and starts Chaz with that config. A call `{"command": "echo started; sleep 30", "timeout": 600}` now starts and runs for up to two seconds, then returns approximately:

   ```text
   Tool timed out after 2.0 seconds: the command reached the shell tool's policy timeout of 2s. Its process group was killed. Output before the stop:
   started
   ```

   The larger requested timeout is capped, not rejected. Ask the operator to change the ceiling only if the command needs more time.

3. Call `{"command": "echo partial; sleep 30", "timeout": 0.5}`. It starts and then returns approximately:

   ```text
   Tool timed out after 0.5 seconds: the command reached its requested timeout of 0.5s. Its process group was killed. Output before the stop:
   partial
   ```

   With no call timeout, the same command instead stops at the two-second policy ceiling and reports that limit. Neither case automatically repeats the command.

4. Start it again and press Esc before the timeout. The transcript records cancellation, with output received so far:

   ```text
   Tool execution cancelled by user. Its process group was killed. Output before the stop:
   partial
   ```

   Inspect any prior effects before deciding whether to retry.

## External Tools (MCP)

Chaz supports external tools via the Model Context Protocol. MCP servers run as subprocesses (or are reached over Streamable HTTP) and their tools are registered alongside built-ins, subject to the same policy layer. See [MCP External Tools](mcp.md) for configuration and a worked example.

## Tool Profiles

Tool profiles control **how** each tool's definition is presented to the LLM — useful when the full set is large and you want to keep token cost down or hide everything but the names from cheap models. A profile maps tool name (exact or glob) to one of:

- **Full** (default) — name, description, full JSON Schema.
- **Brief** — name + first sentence of the description, parameter names only (no per-param descriptions).
- **Summary** — name only, parameters trimmed to an empty schema. The LLM has to call `describe_tool` to learn more.
- **Hidden** — not sent to the LLM at all. The tool stays callable if the agent already knows about it.

Profiles live under top-level `tool_profiles:` in config and are referenced by name from an agent or preset. The resolution order for a tool is **exact name → glob prefix (`namespace__*`) → profile default**.

```yaml
tool_profiles:
  compact:
    default: full
    tools:
      "filesystem__*": brief
      "github__*": summary
      shell: hidden
```

An agent opts in from its settings, for example `/agent set skim tool_profile compact`.

The `compact` profile here shows full schemas for built-ins, brief schemas for the filesystem MCP namespace, name-only for github, and drops `shell` entirely.

## Security Controls

### Capability boundary

Tools access system resources through a **ToolHost** — a sandboxed capability boundary. The tool declares what it wants to do (e.g. `Capability::Shell { command: "ls -la", … }`), and the host decides whether to allow it based on configured grants. The tool itself never reads file paths or hits the network directly; only the host does. The default `NativeToolHost` enforces grants in-process; future hosts will add OS-level (bwrap) or VM-level (WASM) sandboxing.

Today there are three grant kinds, declared per-tool under `security.tool_policies.<tool>.grants`:

| Grant     | Field                        | What it does                                                                                  |
| --------- | ---------------------------- | --------------------------------------------------------------------------------------------- |
| `shell`   | `allow` / `deny`             | Command-prefix allowlist + denylist. `deny` always wins.                                      |
| `network` | `endpoints`                  | List of `{ host, path_prefix?, methods? }` patterns.                                          |
| `network` | `allow_private`              | If `false` (default), private IPs and internal hostnames are blocked even when allowed.       |
| `fs`      | `allow_read` / `allow_write` | Path-prefix allowlists; paths must resolve at/under a root. Advisory (symlinks not followed). |

Every allowlist field (`shell.allow`, `network.endpoints`, `fs.allow_read`/`allow_write`) is three-state: **omitted** = permissive (allow-all), a **populated list** = only matching entries, an **explicit empty `[]`** = deny-all.

Resolution composes **four tiers** by attenuation (most-restrictive-wins, never widening): the tool policy grant ∩ the session ceiling (`SessionMeta.capabilities`) ∩ the agent-wide cap (`agents[].capabilities`) ∩ the per-tool agent override (`agents[].grants.<tool>`). See [`Grants::attenuate`](https://github.com/arcuru/chaz/blob/main/crates/lib/src/grants.rs) and the [Capability tiers](security.md#capability-tiers-and-attenuation) section: allowlists intersect (a permissive/omitted side narrows to the other), denylists union, booleans AND. An inner tier can only subtract authority.

#### Worked example: lock `shell` down to `git` and `ls`, deny everything else

```yaml
security:
  tool_policies:
    shell:
      approval: unless_auto_approved # let agents run allowed commands without prompting
      grants:
        shell:
          allow: ["git", "ls", "cat"]
          deny: ["rm", "sudo"]
    web_fetch:
      grants:
        network:
          endpoints:
            - host: "api.github.com"
              methods: ["GET"]
            - host: "*.example.com"
              path_prefix: "/v1"
          allow_private: false
```

What this gets you:

- `shell` accepts `git status`, `ls -la`, `cat /etc/hosts`, but the host **denies** `git push && rm foo` because the denylist matches `rm` in the second segment of the pipeline. Empty grant or missing `grants.shell` = permissive (the host enforces nothing).
- `web_fetch` can GET `https://api.github.com/...` and any path under `https://*.example.com/v1/...`, but is denied other hosts entirely; private IPs (`127.0.0.1`, `10.0.0.0/8`, internal hostnames) are blocked regardless.
- Want a specific agent to be tighter still? Declare the same `grants:` block in that agent's managed `agent.yaml` and `/agent reload` it — that overlay replaces the resolved policy's grants per-kind for that agent only.

The legacy `security.shell_allowlist` / `security.shell_denylist` / `security.allowed_endpoints` fields still work but are deprecated; they're synthesised into the new grant shape at startup with a one-time `warn!`.

### Leak detection

All tool outputs are scanned for secret patterns (API keys, tokens, etc.) before entering the LLM context. The leak detector supports 12 patterns and can either redact or block the output.

### Tool history on later turns

Completed tool calls and their results can appear as paired native tool messages in later model context. The call ID and tool-result boundary remain intact, and the latest user message and assistant replies take priority over older tool output. Results are leak-scanned and capped at 100 KB before storage, including custom tools. A large previous result may appear only as a marked preview or be omitted when the context is tight. An interrupted turn, a missing result, or a call covered by `/compact` is not replayed.

For example, in one session:

1. Ask: `Search for the release notes.` The assistant calls `kagi__search` and replies: `I found the release notes.`
2. Ask: `What did that search return?` The next model request includes the earlier assistant call and matching result, alongside the prior reply. It can refer to the search instead of claiming no search happened.
3. If the tool turn was interrupted before completion, the next request has no fabricated result. Use `/interrupted` and explicitly retry with `/retry <request_id>` if appropriate; a completed retry becomes the single replay source. After `/compact`, covered calls are replaced by the summary.

### Output safety

Tool results fed back to the LLM are wrapped in XML delimiters (`<tool_output tool="name">...</tool_output>`). Angle-bracket escaping keeps the payload from closing the wrapper. Only validated artifact results delivered unchanged by `job_status`, `job_wait`, `spawn_worker`, or `worker_wait` use JSON angle escapes to preserve keys and values. Other results use legacy XML entity escaping. The payload remains untrusted.

### Timeouts and rate limits

Tool execution has an optional configurable timeout. Defaults vary by tool; shell has no implicit deadline. A `security.tool_policies.<tool>` entry overrides only supplied fields, preserving all others; see [Long-running shell commands](#long-running-shell-commands). Tools can also have a `rate_limit` (max calls per minute) configured in their policy.

See [Security](security.md) for details on network policies, shell sandboxing, rate limiting, and approval configuration.
