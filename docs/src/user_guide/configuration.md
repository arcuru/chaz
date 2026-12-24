# Configuration

Chaz is configured via a YAML file passed with `--config`.

## Eidetica connection and execution role

Every local entry point (`chaz`, `daemon`, `--print`, `cmd`, and `usage`)
requires an explicit Eidetica connection, existing login, and execution role.
`executor` may call models and tools and runs routines/scheduled agents;
`client` can observe, submit messages, approve requests, and use ordinary data
commands without executing agent work.

Chaz logs into the configured Eidetica account with `Instance::login_account`
and keeps the returned `AccountSession`. Set `login.username` and a non-empty
`login.password` matching an existing account. The password is literal, unlike the backend API key. Restrict permissions on this file. The retired `login.passwordless` setting is rejected. See [Getting Started](getting_started.md#provision-a-local-store) to provision a password-protected account.

Database operations still use that account's selected per-database key and native identity, not a host-admin fallback. Connecting does not convert historical Eidetica credential records. Back up existing stores before upgrading.

Debug output masks password-bearing connection URL userinfo and the values of
`user`, `password`, and `sslpassword` query parameters. Other query parameters
and fragments stay visible; the connection string used by Eidetica is unchanged.

Direct ownership keeps Eidetica in this process:

```yaml
execution: executor
eidetica:
  connection: "sqlite:///var/lib/chaz/eidetica.db"
  login: { username: chaz, password: your-eidetica-password }
  sync:
    iroh: true
    http_listen: 127.0.0.1:8765
```

Direct owners can also set these fields under `eidetica.sync`:

| Field        | Purpose                                                                                                                                                |
| ------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `tickets`    | Reconcile these trusted database tickets at startup. Requires the issuing peer to be reachable.                                                        |
| `http_peers` | Register a remote `device_key`, `database` ID and HTTP `address` for ongoing sync, even if the remote peer is offline. Does not grant database access. |

See [HTTP peer registration](bridges.md#http-peer-registration) for first setup and upgrades.

A service client uses the daemon-owned instance. It must not include `sync:`;
the Eidetica daemon owns transports, peers, tickets, and bootstrap:

```yaml
execution: client
eidetica:
  connection: "unix:///run/eidetica/service.sock"
  login: { username: chaz, password: your-eidetica-password }
```

The connector never creates a store or user and never falls back from a failed
service connection to SQLite. To keep using an existing direct-owner configuration with its
old data, set `connection` to its resolved `<state_dir>/eidetica.db` and retain
the existing `chaz` login. Switching to a service connection does not import
that data; see the [fresh-state rehearsal](bridges.md#fresh-state-service-rehearsal-no-automatic-migration). Provisioning a new Eidetica store/user is a separate,
explicit operation.

CLI and TUI clients may create sessions and queue turns through that service
connection. The resident executor adopts those sessions from the durable local
index and runs them; the client process remains an observer and never calls the
model or tools. This local handoff does not mark the session as exposed on a
Matrix or Discord login.

Client startup loads the session registry, selected agent references, backend
credentials and command providers. It does not initialize web-search or
embedding credentials, tool handlers, MCP processes or the routine engine.
Backend credentials are still needed for the model picker's catalog requests;
cached model-window metadata warms in the background. `/memory`, `/skills`
and `/schedule` commands remain available, with their usual permissions and
per-session activation. The executor runs the resulting agent work.

Long-running service-mode daemons monitor the connection. A transient daemon
restart tears down the old Chaz runtime before bounded-backoff reconnect,
re-login, database reopen, hook installation, and persisted-state
reconciliation. Bad credentials or invalid configuration fail immediately.
Interrupted turns are displayed by `/interrupted` and run only after an
explicit `/retry <request_id>`; Chaz never automatically replays a possibly
completed model/tool effect.

### When the Eidetica service stops answering

| Condition                                           | What the daemon does                                       |
| --------------------------------------------------- | ---------------------------------------------------------- |
| Socket closes                                       | Tear down, reconnect with bounded backoff, reconcile       |
| Pre-login service open takes more than 120 seconds  | Generation fault: close the socket; do not log in or retry |
| A liveness read gets no answer within 120 seconds   | Generation fault: retire the connection, stop, stay down   |
| The socket fails again before recovery is confirmed | Generation fault: no further automatic rebuild             |
| A probe started after reconciliation succeeds       | Recovery re-armed; a later disconnect reconnects again     |

At daemon startup or during reconnect, the socket open, handshake and first
instance metadata read share one 120-second deadline. Shutdown can cancel this
phase immediately because login and data writes have not started. If shutdown
interrupts service open or runtime construction, the daemon may exit with a
nonzero status.

After opening the socket, the daemon checks its service connection about once a second with a cheap
read-only request. All requests share one ordered connection, so one stuck
response can hold up later reads even while the daemon looks like it is still
running. The 120-second deadline turns that into a visible fault. It is an
operational failure threshold, not a latency target, and it never applies to
writes.

A fault is logged at `ERROR` before any cleanup. The daemon then cancels its
runtime work and retires the connection, so queued requests fail immediately.
A write that was already sent may or may not have committed; Chaz does not
replay it. Cleanup is local only: per-session shutdown
hooks, which need the database, are skipped. The process keeps running but
stops serving until it is restarted, instead of rebuilding into the same stuck
work in a loop.

A rebuilt runtime counts as recovered only after its processing gate opens
and each eligible session in its initial catalog has had a first adoption
attempt, followed by a successful liveness check. New sessions can still be
picked up during that scan. A check that started during the scan does not
count: a disconnect can itself end the last adoption attempt. Until a fresh
check succeeds, one more failure is terminal.

Recovering from a fault:

1. Find the fault in the daemon log:

   ```text
   ERROR chaz_core::instance: Eidetica service generation faulted; retiring connection. Queued requests fail; started writes may or may not have committed and are not replayed. Runtime stays stopped until restart error="Eidetica service unresponsive: instance metadata probe did not answer within 120s"
   WARN chaz_core::server::build: Faulted runtime cleaned up locally; session shutdown hooks skipped
   ERROR chaz_core::instance: Faulted generation cleaned up; degraded until restart
   ```

   If the fault happened before login, the error instead identifies the service
   open. There is no runtime from that attempt to clean up:

   ```text
   error="Eidetica service unresponsive: service open (handshake and instance metadata) did not answer within 120s"
   ```

   A connection that keeps dropping while the rebuilt runtime starts reports
   this cause instead:

   ```text
   error="Eidetica service failed again before a successful post-reconciliation probe; not rebuilding: ..."
   ```

2. Check the Eidetica service logs for the cause. Once resolved, restart the
   Chaz daemon (for example `systemctl --user restart chaz-daemon`).
3. Check `/interrupted` in affected sessions and `/retry <request_id>` only
   the turns you want to run again.

Ticket/bootstrap and daemon sync administration commands fail on a service
client before mutation and direct the operator to run them on the Eidetica
owner. Ordinary session, agent, approval, and user-level sync-preference data
operations continue through the service API.

## Bookkeeping roots

Every Chaz login has two peer-local bookkeeping databases: `chaz_group` (the session index and session names) and `chaz_peer` (credentials, peer defaults, schedule state, delivery progress and cached model metadata).
Chaz opens them by ID from references stored in the login's Eidetica Account, under the `chaz` namespace:

| Reference           | Opens        | Notes                                                                       |
| ------------------- | ------------ | --------------------------------------------------------------------------- |
| `chaz.group`        | `chaz_group` | One per Account.                                                            |
| `chaz.peer-<login>` | `chaz_peer`  | Keyed by the instance-local login record, so each installation has its own. |

Display names play no part in finding them: renaming either database does not change what opens, and another database that happens to be called `chaz_group` is never selected.
Startup reads the two references and opens two databases, however many other databases the login tracks.

**Who creates them.** Only the designated writer creates an absent root: a direct owner (it holds its storage exclusively) or the executor of a service login (there must be exactly one).
Service clients and `chaz usage` never create roots; on a login whose roots do not exist yet they stop with `Chaz bookkeeping roots are not initialized for this login`, so start the executor or direct owner first.
Initializers in one process take turns; Chaz does not claim uniqueness across processes beyond that designated-writer rule.

**What is never replaced.** A reference that exists but cannot be read, or whose database cannot be opened or is not authorized for this login, is an error.
Chaz reports it and does not create a substitute.
Repair the database or its access rather than deleting the reference.

**Upgrades and interrupted setup.** Before creating a root, the writer checks whether the login already tracks a database with that root's name but no reference: state from a Chaz version that found its roots by name, or a root whose reference write failed.
If it finds one, it creates nothing and prints the IDs to record.
If a tracked database cannot be inspected, setup stops with its ID; repair its data or access before retrying.
Record them with `chaz roots`, with no other Chaz process using the login:

| Command                   | Effect                                                                                   |
| ------------------------- | ---------------------------------------------------------------------------------------- |
| `chaz roots`              | Print both reference IDs, or `not initialized`.                                          |
| `chaz roots --group <ID>` | Record an existing `chaz_group` for an absent reference. No-op if it already names `ID`. |
| `chaz roots --peer <ID>`  | Same for this login's `chaz_peer`.                                                       |

`chaz roots` never changes a present reference to a different ID, and refuses an ID this login cannot open.

### Walkthrough: upgrading state written by an older Chaz

This store was created by a Chaz that found `chaz_group` and `chaz_peer` by name, and holds a session named `upgrade-demo`.

1. Check the references. An older store has none:

   ```console
   $ chaz roots
   chaz_group  not initialized  (chaz.group)
   chaz_peer  not initialized  (chaz.peer-1baac76e-c998-4b42-a5e0-ce90954477a8)
   ```

2. Starting Chaz finds the old roots and refuses to create replacements that would hide them:

   ```console
   $ chaz cmd --session upgrade-demo /info
   Error: found unreferenced Chaz root database(s): chaz_group bafyr4iatnvs2qwp7jfq7q53gihoio36zu7zsmjnjrypmyjnzyu27xofnwa; chaz_peer bafyr4ic3awr6un4osopyudzsb4aklvzidid2vfexgbi7siu7h46sow7rha; nothing was created. With no other Chaz process running for this login, record the intended IDs with `chaz roots --group bafyr4iatnvs2qwp7jfq7q53gihoio36zu7zsmjnjrypmyjnzyu27xofnwa --peer bafyr4ic3awr6un4osopyudzsb4aklvzidid2vfexgbi7siu7h46sow7rha`
   ```

3. Record the IDs it printed:

   ```console
   $ chaz roots --group bafyr4iatnvs2qwp7jfq7q53gihoio36zu7zsmjnjrypmyjnzyu27xofnwa --peer bafyr4ic3awr6un4osopyudzsb4aklvzidid2vfexgbi7siu7h46sow7rha
   chaz_group  bafyr4iatnvs2qwp7jfq7q53gihoio36zu7zsmjnjrypmyjnzyu27xofnwa  (chaz.group)
   chaz_peer  bafyr4ic3awr6un4osopyudzsb4aklvzidid2vfexgbi7siu7h46sow7rha  (chaz.peer-1baac76e-c998-4b42-a5e0-ce90954477a8)
   ```

4. The existing session is back, under the same ID:

   ```console
   $ chaz cmd --session upgrade-demo /info
   Session: bafyr4iev3nsu2p4c64bxgngyzomv63ro5ydsdq4xab4eikydnhudc2uyuu
   Name: upgrade-demo
   Agent: chaz
   Total entries: 0
   Messages: 0 | Directives: 0 | Tool calls: 0 | Errors: 0
   ```

5. A mistaken second record is refused rather than redirecting the peer:

   ```console
   $ chaz roots --peer bafyr4iatnvs2qwp7jfq7q53gihoio36zu7zsmjnjrypmyjnzyu27xofnwa
   Error: Chaz chaz_peer reference already names bafyr4ic3awr6un4osopyudzsb4aklvzidid2vfexgbi7siu7h46sow7rha; it was not changed to bafyr4iatnvs2qwp7jfq7q53gihoio36zu7zsmjnjrypmyjnzyu27xofnwa
   ```

On a newly provisioned store there is nothing to adopt. A read-only command stops, and the first direct-owner or executor start creates both roots:

```console
$ chaz usage
Error: Chaz bookkeeping roots are not initialized for this login (missing: chaz_group, chaz_peer). Start the direct owner or the login's executor first; it initializes them
$ chaz cmd /pubkey
ed25519:rTCqCb+ERmum5teiL+cUM+jELScTuOzW2mqbxRxXd/s=
$ chaz roots
chaz_group  bafyr4ibn7hmxax34hryz7kh6bbytmnfy5mnmc5y25kt2ri2457exfkvxtu  (chaz.group)
chaz_peer  bafyr4igkwcaocqreuco7hxe36my4r42io26onkhqlfvkqh2g5ovn6fspjm  (chaz.peer-fb49b7b3-5c51-4303-8f5c-0217c18c7fd1)
```

## Full Example

```yaml
# Transport logins belong in the standalone bridge configs, not here.

# Process authority and Eidetica connection (required by chaz/TUI/CLI/daemon)
execution: executor # or client
eidetica:
  connection: "sqlite:///path/to/state/eidetica.db"
  login:
    username: chaz
    password: your-eidetica-password

# Logs and other Chaz-local files (does not select the Eidetica database)
state_dir: "/path/to/state" # Default: $XDG_STATE_HOME/chaz
agent_config_dir: "/path/to/writable/agents" # Default: $XDG_CONFIG_HOME/chaz/agents

# LLM backends (OpenAI-compatible)
backends:
  - name: openrouter
    type: openaicompatible
    api_key: "${OPENROUTER_API_KEY}" # Env var reference
    api_base: https://openrouter.ai/api/v1
    models:
      - name: anthropic/claude-sonnet-4
        # How hard this model should think. Omit to use the
        # backend or provider default.
        # reasoning: { effort: none }
      - name: google/gemini-2.5-pro
  - name: local
    type: openaicompatible
    api_key: "not-needed"
    api_base: http://localhost:11434/v1
    request_timeout: 30 # LLM request timeout in seconds (default: 120)
    max_retries: 5 # Retry attempts for transient errors (default: 3)
    models:
      - name: llama3

# Agents are not defined here: they live in their own Agent DBs and are
# created with `/agent new` or `/agent import` (see `user_guide/agents.md`).
# A legacy `agents:` block refuses startup with migration steps.
# Runner preferences name hosted agents:
default_agents: [chaz]

# Security
security:
  auto_approved_tools:
    - get_time
    - calculate
    - read_file
    - remember
    - recall
  shell_allowlist: ["ls", "cat", "grep", "find", "wc", "head", "tail"]
  shell_denylist: ["rm", "sudo", "chmod", "chown"]
  allowed_endpoints:
    - host: "api.example.com"
      path_prefix: "/v1"
      methods: ["GET"]
  leak_policy: "redact" # "redact" (default) or "block"
  tool_policies:
    shell:
      approval: always # never | unless_auto_approved | always
      rate_limit: 5 # max 5 calls per minute (omit = unlimited)
    web_fetch:
      approval: unless_auto_approved
      timeout: 30 # seconds; omitted inherits, null means no deadline

# MCP external tools. Stdio subprocess transport when `command` is set;
# Streamable HTTP transport when `url` is set. See `user_guide/mcp.md`.
mcp_servers:
  - name: filesystem
    command: npx
    args: ["-y", "@modelcontextprotocol/server-filesystem", "/home/user"]
    env:
      NODE_ENV: production
    default_policy:
      risk: medium
      approval: unless_auto_approved
      timeout: 30
  # - name: remote-mcp
  #   url: "http://localhost:8080/mcp"

# Optional: scan a directory for additional MCP server manifest files
# (.yaml/.json), one server per file. Merged with `mcp_servers` above.
# mcp_server_dir: "/etc/chaz/mcp.d"

# Optional: named tool profiles control how the LLM sees tool definitions.
# Reference one from an agent definition with `tool_profile: brief`.
# tool_profiles:
#   brief:
#     default: full      # full | brief | summary | hidden
#     tools:
#       "filesystem__*": summary
#       shell: full

# Context window management
context:
  max_context_tokens: 128000
  reserved_output_tokens: 4096

# Web search tool (ordered failover chain)
web_search:
  backends:
    - type: tavily
      api_key: "${TAVILY_API_KEY}"
    - type: brave
      api_key: "${BRAVE_API_KEY}"
    - type: duckduckgo

# Optional: expose eidetica sync on an HTTP port alongside the default iroh P2P transport.
# Useful for debugging or when the remote peer doesn't have iroh connectivity.
# Omit this field to use iroh P2P only (stable peer identity, no address needed).
# sync_listen: "0.0.0.0:8765"

# Extension capabilities — operator-level scoping.
#
# agent_state_allowlist: per-extension agent allowlists for the
# AgentStateAdmin cap. Maps extension name → agent display names.
# An absent entry means unrestricted; an empty list means deny-all
# (logged at WARN on startup — to a tool a scoped-out agent is
# reported identically to a non-existent one).
# agent_state_allowlist:
#   schedule: [chaz, bash]
#   memory: [chaz]             # memory tools can only touch chaz agent
#
# context_projection: extensions allowed to reshape each model request.
# Empty (the default) sends every request unchanged.
# context_projection:
#   - extension: pruner
#     authority: conversation  # or full_context (may edit instructions/tools)
#     required: false          # true: refuse the call if it cannot run

# Multi-agent chat-room tuning. Omit for built-in defaults.
# multi_agent:
#   burst_budget: 6            # max consecutive agent→agent turns before
#                              # the chain is suppressed (until a human or
#                              # schedule speaks). Inspect at runtime with
#                              # /agent room.

# Optional: embedding backend for semantic memory recall.
# Without this section, recall uses BM25 lexical ranking only.
embedding:
  backend: openai
  model: text-embedding-3-small
  api_key: "${OPENAI_API_KEY}"
# Single-shot print mode (-p / --print) cannot prompt for tool approval
# interactively, so a curated allowlist of tools is auto-approved instead.
# Defaults to [shell, write_file]. Override or extend with your own list.
# cli:
#   auto_approved_tools: [shell, write_file, web_fetch]
```

## Web search

The `web_search` tool is always registered. Backends are an **ordered preference list**: the tool tries each entry in turn and falls through on any error, returning the first success. Empty results are a legitimate answer and do **not** trigger failover.

Omit the `web_search:` section entirely to use DuckDuckGo alone (keyless).

| Backend      | Endpoint                                      | Auth                   | Notes                                                             |
| ------------ | --------------------------------------------- | ---------------------- | ----------------------------------------------------------------- |
| `kagi`       | `https://kagi.com/api/v0/search`              | `Authorization: Bot …` | Invite-only beta; separate API billing from Search                |
| `tavily`     | `https://api.tavily.com/search`               | API key in JSON body   | Results tuned for LLM consumption                                 |
| `brave`      | `https://api.search.brave.com/res/v1/web/...` | `X-Subscription-Token` | Brave Search API                                                  |
| `serper`     | `https://google.serper.dev/search`            | `X-API-KEY`            | Google SERP as JSON                                               |
| `searxng`    | `<url>/search?format=json`                    | none                   | Requires `url:` on the entry; JSON output enabled on the instance |
| `duckduckgo` | `https://html.duckduckgo.com/html/`           | none                   | HTML scrape; keyless fallback                                     |

### SearxNG

`searxng` entries take a `url:` instead of an `api_key:`. The URL is the instance root — `/search?q=<query>&format=json` is appended.

```yaml
web_search:
  backends:
    - type: searxng
      url: "http://localhost:8888" # self-hosted docker container
    - type: duckduckgo # safety net if the instance is down

security:
  tool_policies:
    web_search:
      grants:
        network:
          allow_private: true # required for a localhost / LAN / .local instance
```

Every backend request goes through the tool host under `web_search`'s network grant, so listing a backend here does not authorize it. A SearxNG instance on `localhost`, a private address (RFC 1918, loopback, link-local) or an internal hostname (`.local`, `.internal`) is refused unless the effective `web_search` grant has `allow_private: true`. Without it, startup logs `web_search: SearxNG backend will be denied: …` and each search fails over past the instance. Session and agent ceilings can still remove the permission; see [Private SearxNG and network grants](security.md#private-searxng-and-network-grants).

Self-hosting is ~5 minutes with the official docker-compose stack at https://docs.searxng.org/admin/installation-docker.html and doesn't require opening any ports externally.

Public instances at https://searx.space work but come and go, and many rate-limit aggressively or disable the JSON output format. If you see `searxng returned HTTP 403` / `HTTP 429` in the logs, either self-host or pick a different instance. JSON must be enabled server-side in the instance's `settings.yml` (`search.formats: [html, json]`).

API keys accept the same `${VAR}` / `$VAR` environment substitution as LLM backend keys and are stored in the SecretStore at startup. Entries with a missing or unresolvable `api_key` on a keyed backend are skipped at startup with a warning; if the resulting list is empty, a single DuckDuckGo entry is added so the tool always has a fallback.

**Recommended pattern**: put your highest-quality paid backend first, a cheaper or alternative backend second for rate-limit resilience, and `duckduckgo` last as a keyless safety net.

## Embeddings

The `embedding:` block configures semantic recall for the [memory tools](memory.md). Omit it to keep recall lexical-only (BM25); add it to enable hybrid lexical + semantic ranking via Reciprocal Rank Fusion. See [Searching memory](memory.md#searching-memory) for ranking details.

```yaml
embedding:
  backend: openai
  model: text-embedding-3-small
  api_key: "${OPENAI_API_KEY}"
```

| Field      | Required | Default                           | Notes                                                                                                                                                                                             |
| ---------- | -------- | --------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `backend`  | no       | `openai`                          | Provider kind. Currently only `openai` (any OpenAI-compatible `/v1/embeddings` endpoint).                                                                                                         |
| `model`    | yes      | —                                 | Model name as the API expects (e.g. `text-embedding-3-small`, `nomic-embed-text`).                                                                                                                |
| `provider` | no       | matches `backend` (e.g. `openai`) | Tag used to namespace the model in the storage subtree name (`embeddings:<provider>/<model>`). Override when pointing at a self-hosted endpoint so the subtree distinguishes it from real OpenAI. |
| `api_base` | no       | `https://api.openai.com/v1`       | Override for OpenAI-compatible endpoints (Ollama, LM Studio, Together, etc.).                                                                                                                     |
| `api_key`  | yes      | —                                 | API key. Same `${VAR}` / `$VAR` env substitution as LLM backend keys; stored in the SecretStore at startup.                                                                                       |

### Self-hosted (e.g. Ollama)

```yaml
embedding:
  backend: openai
  provider: ollama # so the subtree is "embeddings:ollama/nomic-embed-text", not "openai/..."
  model: nomic-embed-text
  api_base: http://localhost:11434/v1
  api_key: "ignored" # Ollama doesn't check the key but reqwest needs something
```

### Switching models

Each model writes to its own subtree (`embeddings:<provider>/<model>`); subtrees coexist on the same DB and sync together. Switching models leaves the old subtree dormant — entries written under the old model stop contributing to recall until they're reindexed (planned: `/memory reindex`). Until then, recall against the new model uses semantic only on the entries written since the switch, plus BM25 on everything.

### Failure handling

The embedder is best-effort:

- API down on **write** → memory is still stored, the vector is skipped, a `warn` is logged.
- API down on **recall** → query falls back to BM25 only.
- DB has no rows under the active model's subtree → BM25 only.

Configuring an embedder never makes recall worse than the lexical baseline.

## Backends

Each backend requires a `name`, `type`, `api_base`, and optionally `api_key` and `models`.

The `api_key` field supports environment variable references: `"${VAR_NAME}"` or `"$VAR_NAME"`. Keys are resolved at startup and stored in eidetica's SecretStore. They are never included in LLM context.

When multiple backends are defined, model names are prefixed with the backend name (e.g., `openrouter:anthropic/claude-sonnet-4`). With a single backend, no prefix is needed.

### Resilience

All LLM HTTP requests are wrapped in a configurable timeout and retried on transient failures:

| Field             | Default | Description                                                       |
| ----------------- | ------- | ----------------------------------------------------------------- |
| `request_timeout` | `120`   | Seconds before an LLM request times out                           |
| `max_retries`     | `3`     | Retry attempts for transient errors (429, 5xx, timeouts, network) |

Retries use exponential backoff (1s, 2s, 4s, … capped at 30s). Rate-limit responses (HTTP 429) with a `Retry-After` header are honored as the minimum delay. Non-retryable errors (401, 403, 400) fail immediately.

### Per-model cache metadata

| `backends[].models[]` field | Default | Meaning                                                             |
| --------------------------- | ------- | ------------------------------------------------------------------- |
| `price_cache_read`          | Unknown | USD per million cached input tokens.                                |
| `price_cache_write`         | Unknown | USD per million input tokens written to the cache.                  |
| `cache_lifetime_seconds`    | Unknown | Positive lifetime of the effective cache on this route, in seconds. |

These fields describe the route; they do not enable caching, request a provider TTL, or keep a cache warm.
Explicit values take precedence over discovered values for the same model. OpenRouter-style catalogs may report prices but do not supply the lifetime here.
The [fenced cache-aware preparation experiment](extensions.md#durable-citations-and-cache-timing-in-the-fenced-fixture) also needs `price_input` and `price_output`; do not enter placeholder prices to make the gate run.

### Per-model reasoning

Some models think before they answer, spending extra tokens working through the question. That helps on hard problems but slows down simple ones. You can set how much effort each model puts in:

```yaml
backends:
  - name: proxy
    type: openaicompatible
    api_base: http://127.0.0.1:18081/v1
    models:
      - name: example/model
        reasoning: { effort: none }
```

| Field                                  | Default                     | Meaning                                                                                                                                         |
| -------------------------------------- | --------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `backends[].models[].reasoning.effort` | Omitted: no control sent    | `none`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max`, forwarded unchanged. Which values a model accepts is up to its provider.          |
| `backends[].models[].reasoning.format` | Omitted: `reasoning` object | Chat Completions only. `openrouter` sends `reasoning: {"effort": …}`; `openai` sends top-level `reasoning_effort`. Unknown values fail parsing. |

What reaches the wire depends on the model's effective API (see [Choosing an API](#choosing-an-api-without-renaming-models)):

| Effective API        | `format` omitted                                     | `format: openrouter`         | `format: openai`        |
| -------------------- | ---------------------------------------------------- | ---------------------------- | ----------------------- |
| `chat-completions`   | `"reasoning": {"effort": …}` (unchanged legacy body) | `"reasoning": {"effort": …}` | `"reasoning_effort": …` |
| `responses`          | `"reasoning": {"effort": …}`; `max` refused          | Refused at startup           | Refused at startup      |
| `anthropic-messages` | Nothing; startup warning                             | Refused at startup           | Refused at startup      |

The setting applies only to the named model; models on the same backend may use different levels and formats.
Live-discovered or unlisted models send no reasoning control.
See [Reasoning controls are requests, not guarantees](#reasoning-controls-are-requests-not-guarantees) for what a provider does with them.

## Auxiliary output limits use an explicit Chat dialect

| Field                         | Default                 | Meaning                                                                                              |
| ----------------------------- | ----------------------- | ---------------------------------------------------------------------------------------------------- |
| `backends[].chat_token_limit` | `max_completion_tokens` | Output-limit wire field for bounded Chat Completions calls: `max_completion_tokens` or `max_tokens`. |

Bounded auxiliary calls (including session naming and summaries) send exactly one output-limit field.
The existing default is retained for OpenAI, whose reasoning models do not support the legacy `max_tokens` field.
For servers that require `max_tokens`, select `chat_token_limit: max_tokens` on that backend.
DeepSeek documents this legacy field; OpenRouter documents it alongside a `max_completion_tokens` alias.
This chooses the spelling, not the budget: the auxiliary caller's ceiling is still bounded by `backends[].max_tokens` when configured.
Normal Chat Completions turns still send neither output-limit field; Responses and Anthropic Messages keep their native fields unchanged.
The setting is backend-wide; use separate named backend routes if a gateway's models need different spellings.
Chaz does not guess from URLs or model names, send both fields, change reasoning effort, or retry with another spelling after rejection.
A provider that ignores its documented field cannot be forced to enforce the ceiling by Chaz.

### Walkthrough: a legacy-compatible naming backend

1. Select the documented field in the executor's YAML and restart the executor:

   ```yaml
   backends:
     - name: compatible
       type: openaicompatible
       api_base: http://127.0.0.1:8080/v1
       api_key: "${COMPATIBLE_API_KEY}"
       chat_token_limit: max_tokens
   ```

2. In an unnamed session, select that route for naming and enable it:

   ```text
   /extensions set session_naming model compatible:example-model
   Set session_naming.model = "compatible:example-model"
   /extensions set session_naming enabled true
   Set session_naming.enabled = true
   ```

   After a successful reply, naming sends one tool-free request with `max_tokens: 192` (or a smaller configured backend ceiling), not `max_completion_tokens`.

3. If the provider rejects the field, naming records `status: failed` without failing the main reply or retrying the request.
   Check that backend/model's documented dialect, correct `chat_token_limit`, restart the executor, then explicitly allow another naming attempt:

   ```text
   /extensions set session_naming attempted false
   Set session_naming.attempted = false
   ```

   The next eligible reply can try once with the corrected dialect.

## Reasoning controls are requests, not guarantees

`reasoning.effort` tells Chaz which field to send. The provider decides what it means.
Supported levels depend on the model, the API and the provider, and change over time:

- `none` is not a universal off switch. Some models reject it (OpenRouter marks them `mandatory`), some cannot stop thinking at all, and native Anthropic effort has no `none`.
- A provider may map an unsupported level to the nearest supported one (OpenRouter documents this), return HTTP 400, or ignore a field it does not know.
- Chaz never translates a level, guesses a format from a URL, host or model name, or retries a rejected request without the control. Any of those would silently change cost and behavior.

**Format is explicit.** OpenRouter's Chat dialect is a `reasoning` object; OpenAI Chat Completions and several OpenAI-compatible servers document a top-level `reasoning_effort` string instead.
Omitting `format` keeps the `reasoning` object Chaz has always sent, byte for byte.
Format is per model because one gateway can front providers that speak different dialects.
It is separate from `api`: the native Responses API always uses its own `reasoning.effort`, so any explicit `format` on a Responses or Anthropic Messages model refuses to start, even though the OpenRouter object looks similar.

**Native Anthropic does not send effort.** Chaz has no mapping to Anthropic's `output_config.effort` yet.
A model on `type: anthropic` with a configured `reasoning.effort` starts with a warning and keeps the provider default; its requests are unchanged.

**Proxies can override you.** When Chaz talks to a gateway, Chaz's explicit value replaces a gateway _default_ that applies only to requests without one.
A gateway that _forces_ a field overwrites whatever Chaz sent, and Chaz cannot see that.
Chaz reports what it sent, not what reached the model.

**What you see.** For a configured effort, the executor logs the field and value it sends, or a warning for Anthropic. It refuses an explicit Chat format on a native API.
When a provider rejects a request that carried an effort, the error keeps the provider's message and adds the effort field and value, without claiming that field was the cause.
A provider body that is not OpenAI-shaped (for example a bare 422) is kept as a single-line excerpt of at most 500 characters, with the backend's credential redacted, rather than replaced by a parser error.
Rejections stay non-retryable.
Reasoning token counts appear in usage only when the provider reports them; a missing count is unknown, not zero.

These settings live in the executor's YAML and take effect after restart.

### Walkthrough: one gateway, two reasoning dialects

1. Configure one gateway with a model that takes OpenRouter's object, one that documents `reasoning_effort`, and a native Anthropic model:

   ```yaml
   backends:
     - name: proxy
       type: openaicompatible
       api_base: http://127.0.0.1:18081/v1
       models:
         - name: example/router-model
           reasoning: { effort: low }
         - name: example/openai-model
           reasoning: { effort: low, format: openai }
     - name: claude
       type: anthropic
       models:
         - name: example/claude-model
           reasoning: { effort: low }
   ```

2. Start the executor. Its log states what each model will send:

   ```text
   INFO chaz: Reasoning: backend 'proxy' model 'example/router-model' (chat-completions) sends reasoning.effort=low; provider support is not verified
   INFO chaz: Reasoning: backend 'proxy' model 'example/openai-model' (chat-completions) sends reasoning_effort=low; provider support is not verified
   WARN chaz: Reasoning: backend 'claude' model 'example/claude-model': reasoning.effort=low is not sent; Chaz has no reasoning control for the anthropic-messages API, so the provider default applies
   ```

   Remove `reasoning` from the Anthropic model if you do not want the warning; its requests are the same either way.

3. Change `example/openai-model` to `effort: none` on a model that requires reasoning. The turn fails once, with no retry:

   ```text
   Invalid request: Unsupported value: 'reasoning_effort' does not support 'none' with this model. (request to backend 'proxy' model 'example/openai-model' included reasoning_effort=none; the provider did not say whether that field caused the rejection)
   ```

   Choose a level the model's provider documents, or remove `reasoning`, restart, and resend.

4. Move `example/openai-model` to `api: responses` but leave `format: openai`. The executor refuses to start:

   ```text
   Error: invalid reasoning config: backend 'proxy' model 'example/openai-model': reasoning.format 'openai' selects a Chat Completions field, but the model's API is 'responses'. Remove reasoning.format; Responses uses reasoning.effort
   ```

   Delete the `format` line. Responses then sends `reasoning: {"effort": "low", "summary": "auto"}` natively.

## Choosing an API without renaming models

A backend is one provider connection: its URL, credentials, timeout and retries.
The request API can differ by model on that connection without adding a second backend.
`type: openaicompatible` still defaults to Chat Completions; `type: anthropic` still defaults to native Anthropic Messages.

| Field                     | Default              | Meaning                                                                                   |
| ------------------------- | -------------------- | ----------------------------------------------------------------------------------------- |
| `backends[].api`          | Determined by `type` | Request API for models without an override, including live-discovered and unknown IDs.    |
| `backends[].models[].api` | Backend's API        | Override for this exact `name`, written as the raw provider model ID (no backend prefix). |

API values are `chat-completions`, `responses`, and `anthropic-messages`.
Unknown values fail YAML parsing.
OpenAI-compatible backends accept Chat Completions and Responses selection; Anthropic backends accept only Anthropic Messages.
An incompatible selection fails with a configuration error before sending a request.
Responses uses a native stateless client; see [Native Responses conversations](#native-responses-conversations) for replay, reasoning and cache identity.
Endpoint rejection is an error, never an automatic fallback to Chat Completions.

Resolution is model override, then backend `api`, then the default for `type`.
Chaz does not guess from names such as `gpt-*`, and `/models` metadata does not select or override the protocol.
The live catalog supplies picker entries and model information, not an allowlist: you can still request IDs absent from it.
A model override works whether its ID appears in the live catalog or only in YAML.
Models discovered without an override, or supplied manually, use the backend default.

These settings live in the executor's YAML and take effect after restart.
Changing only `api` on an existing model row does not change agent defaults stored in AgentDb, the model selected for a session, or model naming: one backend uses raw IDs, multiple backends still use `backend:model`.
Discovery continues through the backend type's catalog endpoint using the same credentials, even when its request API is set to Responses.

### Favorites are also the default list

`models` is the configured favorites/default list, not a separate API override map.
The first model of the first backend remains the implicit default for unpinned
calls, including `/compact`, which does not inherit the session's selected model.
Discovery supplies neither a default nor a durable offline catalog; when catalog
loading fails, the picker retains the YAML favorites and shows the fetch error.
Edit matching model rows in place, preserve the first/default row and other
favorites, and do not append duplicate rows to override earlier ones: the first
exact match wins.
Replacing the list with only a Responses row, or reordering it, can therefore
change the effective fallback model and protocol even with pinned agents.

### Walkthrough: one connection, two API choices

1. Keep a single provider connection and edit the desired existing model row in place.
   Retain its default row, other favorites and their ordering; this fragment is
   not a replacement catalog:

   ```yaml
   backends:
     - name: proxy
       type: openaicompatible
       api_base: http://127.0.0.1:18081/v1
       api_key: "${PROXY_API_KEY}"
       # api: chat-completions   # already the default
       models:
         - name: example/chat-model
         - name: example/response-model
           api: responses
   ```

2. Restart the executor and select `example/chat-model` as usual.
   Its requests use `/v1/chat/completions`.
   The IDs remain `example/chat-model` and `example/response-model`, not `proxy:example/chat-model`.
   Any additional IDs discovered from `/v1/models` also use Chat Completions unless explicitly overridden.
   With this order, unpinned calls and `/compact` still use `example/chat-model`,
   even after selecting the Responses model for the session.
   If `/v1/models` is unavailable, the picker shows its fetch error and both
   configured favorites remain selectable; restore discovery and reopen the
   picker to add live catalog entries without changing the default.

3. Select `example/response-model` to send requests to `/v1/responses`.
   Its model ID and credentials remain unchanged.
   For a failure/recovery example, see the [native transport walkthrough](#example-one-connection-two-protocols).

4. For a provider where most IDs require Responses, set `backends[].api: responses` instead and give Chat-compatible models an explicit `api: chat-completions` override.
   This also covers newly discovered and unknown IDs, without maintaining a complete YAML model list.

## Agents

There are three distinct locations, not three competing configurations:

| Location                         | What belongs there                                          | How changes take effect                                                          |
| -------------------------------- | ----------------------------------------------------------- | -------------------------------------------------------------------------------- |
| Global YAML passed to `--config` | Peer/provider/bridge setup; `default_agents`/`agent_groups` | Local runner settings only; defines no agents (a legacy `agents:` block refuses) |
| Synchronized Agent DB            | Accepted per-agent settings and parent/worker source texts  | Trusted command/TUI edits or explicit folder reload; runtime reads this state    |
| Peer-local managed agent folder  | Editable `agent.yaml` and individual prompt copies          | Files are drafts until `/agent reload`; DB changes project outward automatically |

### `agent_config_dir`

The top-level `agent_config_dir` selects the writable root for managed agent folders on this peer. It is separate from `state_dir` and from the path passed to `--config`, and it is not synchronized. Omit it to use `$XDG_CONFIG_HOME/chaz/agents` (normally `~/.config/chaz/agents`). Chaz adds an identity-bound subdirectory for each hosted agent; `/agent hosted` shows the exact paths. Use ordinary directories, not symlinks in the managed path.

```yaml
# Peer-local config.yaml, not a managed agent.yaml
agent_config_dir: "/home/operator/.config/chaz/agents"
```

```bash
chaz --config config.yaml cmd '/agent new helper system_prompt_files=/home/operator/prompts/system.md'
```

This external prompt is a one-shot imported copy for the new agent, not a live include. Subsequent edits to the original file do not update the agent. Edit its managed copy and reload, or explicitly reimport the source list with `/agent set helper system_prompt_files /home/operator/prompts/system.md`. Originals, including read-only/Nix files, are never projection targets.

Startup migrates existing agents' saved prompts when recoverable and projects accepted DB state outward; it never imports local folder drafts. `agent.yaml` is a scoped replacement document with required `version` and full `agent_id`, not another global configuration file: it has no `agents:` wrapper, provider credentials or `agent_config_dir`. See the [folder reference and defaults](agents.md#folder-reference-and-omission-defaults), [editing walkthrough](agents.md#walkthrough-edit-a-prompt-and-a-worker) and [migration/old-writer limits](agents.md#migration-and-writer-compatibility).

### Legacy root `agents:` blocks

Root config no longer defines agents. A non-empty `agents:` block stops every entry point (TUI, daemon, `cmd`, `--print`, `usage` and the transport bridges) before any state is opened, naming the listed agents and the migration steps; see the [migration walkthrough](agents.md#walkthrough-first-agent-and-legacy-agents-migration). Delete the block. Agents that `/agent hosted` already lists keep everything from their Agent DB. Create any others with `/agent new`, move their settings into the managed folder and `/agent reload`; replace `default_memory_banks` with `/memory grant <bank> <agent> write`.

### Per-agent settings

These settings live in each agent's Agent DB. Scalar fields can be given to `/agent new <name> key=value` and changed with `/agent set`; edit the rest in the managed `agent.yaml` and `/agent reload`.

| Field                  | Type                   | Notes                                                                                                                                             |
| ---------------------- | ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------- |
| `name`                 | string                 | The `/agent new` name. Display name; also the lookup key for `default_agents`, `/agent add`, schedules.                                           |
| `system_prompt`        | string                 | Inline system prompt. Appended after `system_prompt_files` content when both are set.                                                             |
| `system_prompt_files`  | list of paths          | Seed/import sources copied into the Agent DB; ordered before inline text. External paths support `~`; managed-folder references must be relative. |
| `model`                | string                 | Default model (e.g. `openrouter:anthropic/claude-sonnet-4`). Backend prefix required when ambiguous.                                              |
| `tools`                | list of tool names     | Whitelist. `null` (omitted) means "all tools". Supports `namespace__*` globs for MCP tools.                                                       |
| `workers`              | list of WorkerConfig   | Per-Agent Worker templates invocable via `spawn_worker`. See "Worker fields" below.                                                               |
| `max_spawn_depth`      | int                    | Maximum nested spawn depth. Default 10. Does not cap tool calls; see [How a turn ends](agents.md#how-a-turn-ends).                                |
| `autonomous`           | bool                   | Allow firing without an inbound human message (scheduler wakes). Default `false`.                                                                 |
| `max_context_tokens`   | int                    | Per-agent override of `context.max_context_tokens`.                                                                                               |
| `tool_profile`         | string                 | References a key in top-level `tool_profiles`.                                                                                                    |
| `grants`               | map<tool, Grants>      | Per-tool grant overrides (shell allow/deny, network endpoints, fs paths). Merged per-kind over policy.                                            |
| `default_memory_banks` | list of bank names     | Retained legacy data; startup no longer attaches banks. Grant with `/memory grant <bank> <agent> write`; stored attachments survive restarts.     |
| `default_skill_banks`  | list of bank names     | Retained legacy data; not applied at startup.                                                                                                     |
| `presets`              | map<name, AgentPreset> | Named Worker bundles; spawn depth and tools apply. Model/role suffix propagation is unsupported. Not a `spawn_agent` argument.                    |

### Worker fields

A Worker is a configured one-shot LLM call declared under an Agent's
`workers:` list. Workers have no identity, no keys, and no persistent
state of their own — entries written during a Worker invocation are
signed by the parent Agent's key. Lookup is per-Agent; Chaz's
`researcher` is distinct from Scout's `researcher`.

| Field                 | Type                   | Notes                                                                                                                                       |
| --------------------- | ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------- |
| `name`                | string                 | Required. Unique within the parent Agent's `workers:` list. Used as `spawn_worker(name=…)`.                                                 |
| `system_prompt`       | string                 | Worker's inline system prompt; defaults to empty. With no prompt files or inline text, sends no system prompt; never inherits the parent's. |
| `system_prompt_files` | list of paths          | Ordered Worker prompt sources, copied on seed/import. In managed `agent.yaml`, use relative paths within the folder.                        |
| `model`               | string                 | Accepted but not yet propagated to the child runtime; the parent Agent's model is used.                                                     |
| `tools`               | list of tool names     | Narrows the parent Agent's tool list. May include other Worker names; recursion bounded by depth.                                           |
| `max_spawn_depth`     | int                    | Maximum nested spawn depth of this Worker's child session. Falls back to the parent Agent's value. Does not cap the Worker's tool calls.    |
| `presets`             | map<name, AgentPreset> | Selectable via `spawn_worker`'s `preset` arg. Spawn depth, tools, `model` and `role_suffix` apply to the child session.                     |

### `default_agents`

Names of agents auto-attached to every freshly-created session, in
order. The first entry effectively becomes the routing host — when an
incoming message has no `@mention` and no explicit `/agent host`, the
resolution chain picks the first authorized agent on the session.

```yaml
default_agents: [chaz, researcher]
```

Each name refers to an agent hosted on this peer (created with
`/agent new` or `/agent import`). A name with no hosted Agent DB logs
one warning at startup and is skipped — the rest still attach. Per-agent
attach failures are logged but don't unwind the rest, so session
creation never fails because of `default_agents`. The first hosted
entry is also the fallback routing agent.

Absent or empty `default_agents:` attaches the first hosted agent by
name; a peer hosting no agents attaches nothing. Existing
sessions are unaffected — auto-attach is a creation-time mechanism, so
sessions created before this field was set keep their current
participant list. Bring them up to date by re-running `/agent add
<name>` manually.

An override saved in TUI **Peer Settings → Defaults** applies to clients using
that peer's backend and takes precedence over this YAML setting. An empty saved
list still overrides YAML and uses the single-agent fallback. When no override
is stored, YAML applies again. A read error logs `Unreadable peer default agents;
using config fallback`; it does not erase the override, and saving or clearing
the unreadable value is refused.

### `agent_groups`

Named alternatives to `default_agents`, chosen when a session is
created: `/new <group>`. Each value is an ordered agent list with the
same semantics as `default_agents` — names refer to hosted agents (an
unhosted member logs a startup warning and never attaches), and the
first entry effectively becomes the routing host.

```yaml
default_agents: [chaz]

agent_groups:
  research: [researcher, critic]
  pair: [chaz, critic]
```

`/new` with no argument uses `default_agents`. `/new research` attaches
`researcher` then `critic` instead — a group **replaces** the default
list rather than adding to it. `/groups` lists what is configured, and
`/new <unknown>` reports the known group names without creating a
session. A group configured as an empty list (`[]`) creates a session
with no agents attached; it does not fall back to `default_agents`.

Groups are read from yaml only. Unlike `default_agents` — which the TUI
edits live under Settings → Peer → Defaults and persists to the peer DB
— there is no runtime editor for groups, so there is no peer-DB
override to shadow the yaml. Settings → Peer → About lists the
configured group names read-only. Editing the yaml and restarting the
peer is the whole update path.

## Security

Security settings control tool approval, network access, shell sandboxing, secret leak detection, and tool rate limiting. See [Security](security.md) for details.

## Approvals

How long a tool-approval prompt may wait for an answer, in seconds. Defaults to 300 (5 minutes) when the block is absent.

```yaml
approvals:
  timeout: 300
```

The daemon reads this block; bridges do not. Each approval request carries the ceiling with it so a bridge can show you how long the prompt has, but no bridge enforces it — the daemon does. On a split deployment that means only the daemon's config file matters here. See [Security → Tool Approval](security.md#tool-approval).

## MCP Servers

External tools via the Model Context Protocol. See [MCP External Tools](mcp.md) for details.

## Schedules

Schedules are managed in the owning Agent's database, not in YAML. Use [Agents — Schedules](agents.md#schedules) to list, add, edit, or remove them. A legacy `schedules` key is ignored and reported as unrecognized. Removing it from your config does not remove any saved schedules.

## Context

Token budgeting for the LLM context window. Uses tiktoken (cl100k_base) for accurate token counting. `max_context_tokens` sets the total budget, `reserved_output_tokens` is subtracted for the LLM's response. Per-agent overrides via `max_context_tokens` on agent definitions.

### Dates follow the conversation

The default context strategy adds date markers to the model's conversation log
from existing stored entry timestamps. This is automatic for local, bridge and
scheduled inputs. There is no new setting or stored date-reminder entry.

| Marker field   | Meaning                                           |
| -------------- | ------------------------------------------------- |
| `current_date` | UTC date of the following retained session entry. |
| `timezone`     | `UTC`, the timezone of stored entry timestamps.   |

One marker precedes the first retained entry. Another is added when a later
entry's date differs; same-day entries do not repeat it. New days extend the
log rather than replacing a date in the earlier system prompt. Replaying the
same history produces the same date markers, even on a different day or peer.
Entries stay in their stored order; historical or delayed inputs retain their
own dates. These markers date the conversation, not the wall clock at execution.
Use `get_time` for the actual current time.

For example, continuing an old conversation:

1. On October 6, the model sees this marker followed by the conversation:

   ```text
   current_date: 2026-10-06
   timezone: UTC
   ```

2. A message stored on October 13 appends a new marker before that message:

   ```text
   …October 6 conversation remains unchanged…
   current_date: 2026-10-13
   timezone: UTC
   …October 13 message…
   ```

3. Reopen the session: the same stored history produces the same sequence.
   After compaction or budget truncation removes older entries, the retained
   log starts with the first retained entry's date instead. A summary can still
   mention earlier dates without changing its stored timestamp or the markers.
   If a historical date is mistaken for now, ask the agent to use `get_time`;
   rebuilding context does not silently redate historical messages. With no
   retained entries there is no date to infer, so no marker is invented.

## Multi-agent rooms

Tuning for chat-room sessions where multiple agents are active. Currently a single knob:

| Field          | Default | Notes                                                                                                                                                                                                                                                                                                                   |
| -------------- | ------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `burst_budget` | `6`     | Maximum length of an agent→agent message chain since the last human or `Directive`. Once exceeded, further mention-chained agent wakes are suppressed until a human (or schedule) speaks. Runaway backstop. Inspect at runtime with `/agent room`. See [`design/autonomous_agents.md`](../design/autonomous_agents.md). |

```yaml
multi_agent:
  burst_budget: 6
```

## Extensions

Operator-level scoping for the extension framework. See [Extensions](extensions.md) for the per-extension reference.

`agent_state_allowlist:` maps each extension name to the list of agent display names whose runtime state that extension is allowed to read/mutate via the `AgentStateAdmin` capability. An absent entry is unrestricted (all hosted agents visible); an empty list (`[]`) denies the cap entirely (logged at WARN at startup — to a tool a scoped-out agent looks identical to a non-existent one).

```yaml
agent_state_allowlist:
  schedule: [chaz, bash]
  memory: [chaz]
```

`context_strategy:` selects one required installed context provider. The default
is the built-in `baseline_context`; missing, inactive or failed selection stops
dispatch, with no old core fallback. See [One required context strategy](extensions.md#one-required-context-strategy).

| Setting                      | Default            | Description                                              |
| ---------------------------- | ------------------ | -------------------------------------------------------- |
| `context_strategy.extension` | `baseline_context` | Manifest name of the required active selection provider. |

```yaml
context_strategy:
  extension: baseline_context
```

`durable_context:` grants intentional session-backed text/state contributions.
It defaults to `[]`; installation does not grant writes. Names must be distinct.
See [Durable context](extensions.md#durable-context-is-an-explicit-write) for
scope, retry, failure and privacy rules. It is independent of projection grants.

| Key                           | Default | Meaning                                                                                                    |
| ----------------------------- | ------- | ---------------------------------------------------------------------------------------------------------- |
| `durable_context[].extension` | —       | Installed contributor's manifest name.                                                                     |
| `durable_context[].required`  | `false` | Refuse dispatch if the contributor cannot commit; optional failures require a coherent committed fallback. |

`context_projection:` lists the extensions allowed to reshape the request sent on each model call, in order. Installing or activating an extension never grants this; only this list does. See [Context projection grants](extensions.md#context-projection-grants).

| Key                              | Default        | Meaning                                                                                                                                           |
| -------------------------------- | -------------- | ------------------------------------------------------------------------------------------------------------------------------------------------- |
| `context_projection[].extension` | —              | Extension (manifest) name. Each name may appear once.                                                                                             |
| `context_projection[].authority` | `conversation` | `conversation`: conversation messages only. `full_context`: may also rewrite instructions and hide or re-describe tools the turn already exposes. |
| `context_projection[].required`  | `false`        | `true`: if the extension is missing, inactive, fails, or returns an invalid request, the model call is refused. `false`: it is skipped.           |

```yaml
context_projection:
  - extension: redactor
    authority: conversation
    required: true
  - extension: pruner
    authority: full_context
```

Conversation entries run before full-context entries; list order holds within each group. A blank or repeated name stops startup.

## Print mode

`chaz -p "<prompt>"` (alias `--print`) runs a single ReAct turn and exits. There is no interactive approval surface, so a small set of tools must be pre-approved to make the mode useful. Defaults to `[shell, write_file]`. Override per-deployment:

```yaml
cli:
  auto_approved_tools: [shell, write_file, web_fetch]
```

`-p --session NAME` reuses a named session across invocations (find-or-create). Without `--session` each invocation creates a fresh ephemeral session. Without `-p`, `--session NAME` opens that session in the TUI instead of the session hub.

## State Directory

`state_dir` is for logs and other Chaz-local files. It does not select the Eidetica backend; `eidetica.connection` determines where session, agent, bank and peer-local databases live. The peer-local `chaz_group` and `chaz_peer` databases are opened by Account reference (see [Bookkeeping roots](#bookkeeping-roots)). `agent_config_dir` is separate and holds managed projections of accepted agent configurations. Transport-local state such as Matrix device keys belongs to the bridge process.

The state directory defaults to `$XDG_STATE_HOME/chaz`. Override with `state_dir` in config.

### Local catalog and defaults upgrade

Chaz reads old JSON catalog rows and peer defaults as well as the native v1
format. Normal writes use v1; startup does not run a bulk migration. For
example, editing the default list in Peer Settings replaces that override with
v1, and a client reconnecting to the same backend reads the updated list.
Catalog entries that predate the format remain visible in `/sessions`. A
routing entry without a catalog row shows no creation time.

1. Before the first v1 write, stop processes using the affected backend, take a
   consistent backup, and upgrade all Chaz readers and writers that share it.
   Include the executor, bridges, and local clients connected through the
   Eidetica service. Older Chaz versions expect text at these keys and cannot
   use v1 values. Other peers syncing only the session DBs do not share this
   cutover requirement for the local stores.
2. With the upgraded clients, check `/sessions` for an existing session and
   check Peer Settings → Defaults. On a disposable copy, update the list and
   reconnect a client to confirm it keeps the same order. Saving an empty list
   should suppress the YAML list, not restore it.
3. If a row logs `Malformed catalog entry` or the defaults log the warning
   above, do not infer from a visible fallback that the record can be safely
   rewritten. Preserve the affected state and recover the row or override
   from a verified backup with the backend offline. Binary-only rollback does
   not undo v1 writes; to return to pre-v1 binaries, restore a consistent
   pre-cutover backup after accounting for any writes since that backup. Do not
   delete or recreate session DBs to repair local catalog values.

## Native Responses conversations

Select `api: responses` only for models whose configured endpoint supports the
OpenAI Responses protocol.
Chaz posts to `<api_base>/responses`; a rejected request never falls back to
Chat Completions.
Other models on the same connection keep their configured API or the backend
family's default.

| Setting or behavior                     | Responses transport                                                                                                                                                                   |
| --------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `backends[].models[].api: responses`    | Select the native Responses client for this exact model ID.                                                                                                                           |
| `backends[].models[].reasoning.effort`  | Send `none`, `minimal`, `low`, `medium`, `high` or `xhigh`; `max` is rejected before sending. Provider/model support may be narrower; an explicit `reasoning.format` refuses startup. |
| `backends[].models[].reasoning.summary` | Defaults to `auto` even without `effort`. Set `none` to omit the summary field for this Responses model.                                                                              |
| `backends[].max_tokens`                 | Send an optional `max_output_tokens` ceiling; omission leaves the provider default.                                                                                                   |
| Conversation storage                    | Use stateless requests (`store: false`); replay opaque output only for the same API, requested raw model and connection origin.                                                       |
| Cache identity                          | Send an opaque `prompt_cache_key` scoped to the caller, connection and persisted session.                                                                                             |
| Cache accounting                        | Record the returned `usage.input_tokens_details.cached_tokens`; zero is a reported miss, absence or malformed data is unknown.                                                        |
| Completed model switches                | Convert only retained visible text and complete real call/result pairs; unsupported history refuses before HTTP.                                                                      |
| Pending waits                           | Changed or unknown origin refuses before wait observation, approval or further effects.                                                                                               |

### What survives a restart

The session holds complete ordered native output in its durable transcript;
terminal text output also travels with the final entry's metadata.
On the same origin, Chaz replays those items in order, followed by each tool's
`function_call_output` using the original `call_id`.
Reasoning items are not flattened into text or reconstructed from a summary.
Chaz requests a readable summary (`reasoning.summary: auto`) by default on Responses, without setting `effort` unless you configure it.
Requests remain non-streaming, and requesting a summary does not guarantee the provider returns one.
If the endpoint rejects `reasoning.summary`, set `reasoning: { summary: none }` on that model and resend.
If you already set an effort, keep it alongside `summary: none`; Chaz omits only the summary field.
Chaz does not automatically retry with a different request body.
The summary setting does not change Chat Completions or Anthropic Messages requests.
See [Thinking summaries](tui.md#thinking-summaries) for how replies display them.
Existing context budgets and explicit compaction still determine which history
is retained in a request.
An interrupted tool batch stays held unless it meets the existing pending-wait
recovery contract; Chaz does not invent a missing tool result.
See [durable turn recovery](../architecture/sessions.md#durable-turn-recovery).

### Switching models is not transferring provider state

Host-owned replay origin records the effective API and requested raw model,
not the provider-returned alias, plus an opaque connection digest.
The digest binds the peer-local credential store, connection name, normalized
endpoint and credential namespace/value without exposing them in history or
requests.
Changing the endpoint, namespace or credential after reopening a session is
not a compatible origin, even if the model ID and connection display name match.
Missing legacy origin is unknown, never assumed compatible.
Context projectors cannot change this origin independently of the native output.

For completed foreign or legacy history, Chaz constructs a request-only view
from retained visible assistant text and complete, unambiguous real function
call/result pairs.
Foreign reasoning and native item IDs are not forwarded; the stored transcript
is never rewritten and earlier effects are not rerun.
Some relays send `status: null` for reasoning items and function calls.
Chaz treats that like an omitted status, but still requires each function call
to have its complete recorded result.
Unknown provider output, non-text content, explicitly incomplete items,
incomplete results or unsupported ordering produce a conversion error before HTTP.
A pending native wait is stricter: restore its original API/model/connection
before resuming, or explicitly interrupt it after inspecting the turn.
Changing targets cannot reinterpret or retire that checkpoint.

Runtime calls in the same persisted session reuse the cache key across turns
and restarts on the same caller and connection.
New sessions, other callers and other connections use different keys, even
with identical prompt text.
Raw database IDs, local paths and credentials are not sent as the key.
Standalone calls without a persisted-session scope omit it.
A stable key is not evidence of a cache hit: only returned usage reports that.
The existing usage ledger and TUI consume the normalized token counts.

### Example: one connection, two protocols

1. Use the two-model connection in [the API selection walkthrough](#walkthrough-one-connection-two-api-choices).
   Its gateway must support both endpoints.
   The Chat model keeps Chat Completions; `example/response-model` uses Responses
   with the same credentials and no added model-name prefix.
   Add `reasoning: { effort: high }` to that model if the endpoint supports it.

2. Select `example/response-model` in a persisted session and ask a question that uses
   a tool.
   Chaz sends the function schemas, then replays the returned reasoning and
   function calls together with their results on the next request.
   Reopen that session to continue with the same scoped key and retained
   native items.

3. If the model is configured with `reasoning: { effort: max }`, the turn fails
   before HTTP with:

   ```text
   Configuration error: Responses reasoning effort 'max' is unsupported; configure a supported effort such as 'xhigh'
   ```

   Choose an effort supported by that endpoint/model, restart the executor
   with the corrected configuration, and resend the question.
   If a process stop instead left the turn interrupted, inspect
   `/interrupted` before explicitly using `/retry <request_id>`.
   If the gateway rejects `/responses` itself, correct the endpoint or the
   model's explicit API setting; Chaz does not hide that rejection by sending
   a Chat request.

4. After a completed turn, select a different Responses model.
   Portable visible history and real tool results continue without the old
   model's encrypted reasoning or native item IDs.
   If history contains an unsupported provider action, a representative error is:

   ```text
   Invalid request: Cannot convert Responses history: unknown provider output item. Restore the original model/connection or start a new session; the transcript is unchanged
   ```

   Restore the original target to keep native replay, or start a new session.
   For a checkpointed native wait, switching models instead reports:

   ```text
   Invalid request: Pending Responses continuation has an incompatible or unknown origin; restore the original API, requested model and connection before resuming, or explicitly interrupt the turn. No wait or tool effect was run
   ```

   Restore the original configuration and inspect `/interrupted` before
   explicitly resuming/retrying; do not treat the refusal as permission to
   repeat effects from an interrupted tool batch.
