# Security

Chaz includes multiple security layers that compose into a defense-in-depth model. This page walks through the model first, then documents each layer with the config keys you'd touch, and ends with a worked example.

## The Layered Model

Five separately-configurable layers sit between an LLM tool call and any real-world effect. They're enforced in this order; an earlier layer can short-circuit the rest:

```mermaid
flowchart TD
    LLM([LLM emits tool call]) --> RL[Rate limit<br/>per-tool sliding window]
    RL -->|over budget| Reject1([Rejected — ToolError])
    RL --> AP[Approval policy<br/>Never / UnlessAutoApproved / Always]
    AP -->|user declines| Reject2([Denied])
    AP --> CG[Capability grants<br/>shell allow/deny, network endpoints, fs paths]
    CG -->|grant violation| Reject3([Tool error])
    CG --> EXEC[Execute via ToolHost<br/>NativeToolHost today; WASM/bwrap planned]
    EXEC --> LD[Leak detector<br/>scans output for secret patterns]
    LD -->|policy = block| Reject4([Output rejected])
    LD --> SAN[Sanitizer + XML wrap<br/>scans for prompt-injection markers, escapes &lt;&gt;]
    SAN --> CTX([Result enters LLM context])
```

The layers in plain words:

| Layer                    | What it guards against                                         | Where it's configured                                                                                                  |
| ------------------------ | -------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------- |
| **Rate limiting**        | Runaway loops, denial-of-wallet on paid tools                  | `tool_policies.<tool>.rate_limit`                                                                                      |
| **Approval**             | A misbehaving model invoking dangerous tools without oversight | `auto_approved_tools` + `tool_policies.*.approval`                                                                     |
| **Capability grants**    | A correctly-invoked tool reaching resources it shouldn't       | `tool_policies.<tool>.grants`, plus session/agent ceilings (see [Capability tiers](#capability-tiers-and-attenuation)) |
| **Leak detector**        | Tool output exfiltrating secrets back into the LLM context     | `leak_policy: redact \| block`                                                                                         |
| **Sanitizer + XML wrap** | Tool output performing prompt-injection against the LLM        | Always-on; logged at `warn`                                                                                            |

Two more orthogonal layers wrap everything:

- **Secret store** keeps API keys out of LLM context entirely — they're resolved at the HTTP client boundary, never quoted to the model.
- **Agent-level controls** (`allowed_tools`, per-Agent `workers:` list, depth caps) shrink which layers even get a chance to run for a given Agent.

The capability boundary is the **`ToolHost`** trait. The default `NativeToolHost` runs in-process and enforces grants; future hosts (WASM, bubblewrap) will swap in stronger isolation without any tool-code changes. Session-time tool code never calls OS APIs directly — it requests a `Capability::Shell|FileRead|FileWrite|HttpRequest` from the host, and a source-scan test fails the build if tool or extension code reintroduces a direct client ([architecture](../architecture/tools.md#toolhost)). Grants bound what tools do; they do not bound the daemon's own connections to its model providers — see [Not an air-gap](#not-an-air-gap-what-tool-grants-do-not-cover).

## Agent configuration is operator-owned

Managed agent settings and prompt-source folders are an administration interface, not model memory. Trusted local clients and remote bridges retain their existing key/ownership checks and administration access. Models have read-only Chaz queries, not settings mutation or general slash-command dispatch. Reply text is never interpreted as an operator command.

The model file-tool host denies writes to the managed root, including traversal, symlink and hardlink aliases, while preserving ordinary granted workspace writes. Operator commits and folder projection bypass that model-only interface. This is a narrower check than the general advisory filesystem grants described below.

**Native same-user shell and trusted native extensions are not isolated.** They can bypass the direct file-tool boundary. This feature adds no OS sandbox, login-role system or separate host-owned grant registry. Removing `shell` from a model's tool list can reduce that escape route, but does not isolate other same-user code.

Restrictions remain in operator-controlled agent configuration and synchronize with it. Reload is a full scoped replacement: omitting `capabilities` removes the agent-wide ceiling, and omitting `grants` removes its per-tool overrides. This is an operator action, not an automatic grant to a model; other host/tool/session limits still apply. Trusted remote clients have the same existing administration path as local ones, not a new local-only privilege.

Prompt-source synchronization is also data disclosure to authorized agent peers. Only explicitly referenced files are copied, but their full text travels with the agent; do not put credentials in prompt sources. This interface does not export credentials, login configuration, keys or arbitrary neighboring files. See [Agent folders](agents.md#operator-owned-not-model-editable) for the editable scope and [writer compatibility](agents.md#migration-and-writer-compatibility) before upgrading or rolling back.

## Tool Approval

Each tool has a default approval requirement that can be overridden in config:

```yaml
security:
  # Tools that never need approval (even if their default requires it)
  auto_approved_tools:
    - get_time
    - calculate
    - read_file
    - remember
    - recall

  # Per-tool policy overrides
  tool_policies:
    shell:
      approval: Always # Always ask, even if auto-approved
      timeout: 60 # Seconds before execution times out
    web_fetch:
      approval: UnlessAutoApproved
      timeout: 30
```

### Tool policy overrides

`security.tool_policies.<tool>` merges field by field with that tool's defaults. Setting only approval does not change risk, timeout, sensitive parameters, rate limits, or grants. For MCP tools, the starting policy includes annotations and any server-level overrides; [MCP policy](mcp.md#policy) describes the order.

| Field              | Omitted               | Explicit value                                                                   |
| ------------------ | --------------------- | -------------------------------------------------------------------------------- |
| `risk`             | Inherit tool risk     | `low`, `medium`, `high`                                                          |
| `approval`         | Inherit tool approval | `never`, `unless_auto_approved`, `always`                                        |
| `timeout`          | Inherit tool deadline | Integer seconds; `null` explicitly removes the deadline                          |
| `sensitive_params` | Inherit redactions    | Replacement list; `[]` clears it                                                 |
| `rate_limit`       | Inherit rate limit    | Calls/minute; `0` disables calls; `null` explicitly removes the limit            |
| `grants`           | Inherit policy grants | Replace the grants object; `{}` clears policy grants, not session/agent ceilings |

Only supplied top-level policy fields are replaced; grants objects and lists are not recursively merged. Session and agent capability attenuation still applies afterward. Non-shell tools retain their existing finite defaults unless explicitly overridden. Shell's default is unbounded; configure a finite `timeout` to impose an administrator ceiling. In JSON as in YAML, `null` is explicit removal, not inheritance. Remove the field to restore inheritance.

Approval levels:

- **Never** -- runs without asking
- **UnlessAutoApproved** -- runs if in `auto_approved_tools`, asks otherwise
- **Always** -- always asks the user

How you're asked depends on the surface:

- **Local-execution TUI** — an [inline prompt](tui.md#tool-approval). Keyboard approvals require the displayed code; denial and mouse clicks act directly.
- **Client TUI (`execution: client`)** — no approval prompt for a headless session without an approval transport. The tool does not run; the [transcript shows why](tui.md#tool-approval).
- **Matrix / Discord** — the daemon posts a 🔒 approval prompt into the room/channel; **react** ✅ approve · ❌ deny · ⏭ approve-all, or reply `!chaz approve` / `!chaz deny`. The decision rides back to the daemon over the session DB. This is **fail-closed**: if no one answers in time, or the bridge is down, the tool is **denied**, never run unsupervised. See [Dumb Transport Bridges → Tool approvals over the session DB](../design/transport_bridges.md#tool-approvals-over-the-session-db) for the mechanism.

An unanswered prompt expires after `approvals.timeout` seconds (default 300). The tool does not run, and the room is told which one expired:

```yaml
approvals:
  timeout: 300
```

Only the daemon reads this block — it owns the waiting runtime, so it owns the clock, and no bridge keeps one. Every request the daemon posts carries the ceiling, so the prompt can tell you how long you have; on expiry the daemon records the outcome in the session and each bridge renders it to its channel. An expiry is recorded distinctly from a deliberate deny, so a transcript shows whether a call was refused or simply never answered.

An answer that arrives after the expiry does not revive the request. The daemon already told the agent the call was not approved, and the session resolves to that outcome no matter what lands afterwards.

## Capability Grants

Built-in tools request capabilities through the **ToolHost** trait. The default `NativeToolHost` checks grants in-process; it does not sandbox tools. See [ToolHost implementations](../architecture/tools.md#toolhost) for sandboxing status.

### Capability tiers and attenuation

The same grant shape (`shell` / `network` / `fs`) is set at **four tiers**. They are intersected at every tool call, and **each inner tier can only subtract authority — never widen it** ("most-restrictive-wins"):

```
effective = tool policy  ∩  session ceiling  ∩  agent capabilities  ∩  per-tool override
```

| Tier                   | Scope                                                  | Config key                                                  |
| ---------------------- | ------------------------------------------------------ | ----------------------------------------------------------- |
| **Tool policy**        | The baseline grant for a tool, across all agents       | `security.tool_policies.<tool>.grants`                      |
| **Session ceiling**    | Every tool call by every agent in one session          | `SessionMeta.capabilities` (per-session, on the session DB) |
| **Agent capabilities** | Every tool call this agent makes, across all its tools | `agents[].capabilities` (the agent-wide chokepoint)         |
| **Per-tool override**  | One tool, for one agent                                | `agents[].grants.<tool>`                                    |

The **session ceiling** and **agent capabilities** narrow the grants available to each tool call. They do not extend a grant to operations it doesn't cover: a network ceiling restricts HTTP requests made through `ToolHost`, not the network access of shell commands or MCP servers.

Within each grant, attenuation means: **allowlists intersect**, **denylists union**, and booleans like `allow_private` are AND-ed. A narrower tier clearing a `deny` entry cannot un-deny it — the union keeps it.

Allowlists (`shell.allow`, `network.endpoints`, `fs.allow_read`/`allow_write`) have three states, so "allow everything" and "allow nothing" are distinct:

| Config                       | Meaning                                   |
| ---------------------------- | ----------------------------------------- |
| field omitted                | **permissive** — no constraint, allow-all |
| `allow: ["git", "ls"]`       | only entries matching the list            |
| `allow: []` (explicit empty) | **deny-all** — nothing matches            |

A permissive (omitted) allowlist narrows to whatever the other tier specifies; an explicit `[]` denies all requests covered by that allowlist.

### Shell grants

The `shell` tool's commands are filtered by `allow`/`deny` lists in its grant:

```yaml
security:
  tool_policies:
    shell:
      grants:
        shell:
          allow:
            - ls
            - cat
            - grep
            - find
            - wc
          deny:
            - rm
            - sudo
            - chmod
            - chown
            - dd
```

If `allow` is non-empty, only commands starting with an allowed prefix are permitted. The `deny` list blocks commands regardless of the allowlist.

> **Deprecated**: `security.shell_allowlist` and `security.shell_denylist` are legacy fields. They still work but are converted to shell grants at startup with a deprecation warning. Use `tool_policies.shell.grants.shell` for new configs.

### Network grants

Tool HTTP requests — `web_fetch`, and every `web_search` backend request — are filtered by endpoint patterns in the calling tool's network grant:

```yaml
security:
  tool_policies:
    web_fetch:
      grants:
        network:
          endpoints:
            - host: "api.example.com"
              path_prefix: "/v1"
              methods: ["GET", "POST"]
            - host: "httpbin.org"
          allow_private: false
```

Use an explicit `network.endpoints` hostname allowlist to restrict which URLs `web_fetch` and `web_search` can request. You can also restrict path prefixes and HTTP methods. Wildcard hosts (`"*.example.com"`) are supported.

`allow_private: false` checks the host in the URL, not the destination IP after DNS resolution. It rejects literal private, loopback, and link-local addresses, among other reserved ranges, as well as `localhost` and names ending in `.internal` or `.local`. It does not catch a public hostname that resolves to a private address.

These grants do not prevent data exfiltration to allowed public hosts. Shell commands and MCP servers can still use whatever network access their environments permit. To isolate tools from internal services, enforce network restrictions at the host or sandbox boundary; see [ToolHost implementations](../architecture/tools.md#toolhost).

#### Redirects are never followed

The grant is checked against the URL the tool asked for, so the host does not follow HTTP redirects: a server answering `302 Location: /admin` could otherwise steer an allowed request to a path, host, or private address the grant never covered. A 3xx response comes back as-is, and `web_fetch` reports where it points:

```text
[302]
Location: https://api.example.com/admin
(redirect not followed; fetch the Location URL to continue)
```

The agent can fetch that `Location` with a new `web_fetch` call, which is checked against the grant like any other request. Above, `/admin` is outside the `/v1` prefix and is denied.

#### Private SearxNG and network grants

`web_search` sends its query through the host like any other tool request, so configuring a backend under `web_search.backends` is not permission to reach it. Public backends work under the default (absent) grant. A SearxNG URL whose host matches the private-host filter above is refused unless the effective `web_search` grant sets `allow_private: true`:

| Setting                                                       | Effect                                                                        |
| ------------------------------------------------------------- | ----------------------------------------------------------------------------- |
| `tool_policies.web_search.grants.network.allow_private: true` | Turns off the private-host filter for `web_search` if no ceiling disables it. |
| `tool_policies.web_search.grants.network.endpoints: [...]`    | Restricts which backends `web_search` may reach at all.                       |
| Session or agent ceiling with `allow_private: false`          | Applies the private-host filter for that session or agent (AND-ed).           |
| Any tier with `endpoints: []`                                 | Every backend is denied; no search request leaves the process.                |

Granting this permission to `web_search` does not change the `web_fetch` grant. Shell commands are not governed by either network grant. Configs that used a local SearxNG before backend requests went through the host need the `allow_private` line; without it chaz warns at startup and the instance fails over on every search.

A worked migration, for a self-hosted instance with no fallback:

1. The config names the instance but grants nothing:

   ```yaml
   web_search:
     backends:
       - type: searxng
         url: "http://127.0.0.1:8888"
   ```

2. Startup warns that the backend cannot be used:

   ```text
   WARN chaz_core::tools::search: web_search: SearxNG backend will be denied: private SearxNG needs `security.tool_policies.web_search.grants.network.allow_private: true`, and session and agent capability ceilings must also allow private networks url=http://127.0.0.1:8888
   ```

3. A search fails without sending anything, and the tool error names the fix:

   ```text
   searxng: SSRF protection: private IP 127.0.0.1 not allowed (private SearxNG needs `security.tool_policies.web_search.grants.network.allow_private: true`, and session and agent capability ceilings must also allow private networks)
   ```

   With a `duckduckgo` entry after it, the search would instead fail over and return DuckDuckGo results, with the same error in the `Search backend failed; trying next` log line.

4. Grant private access to `web_search` only, and optionally pin it to the instance:

   ```yaml
   security:
     tool_policies:
       web_search:
         grants:
           network:
             allow_private: true
             endpoints:
               - host: "127.0.0.1"
                 path_prefix: "/search"
   ```

5. After a restart the warning is gone and searches reach the instance. A session or agent whose ceiling sets `allow_private: false` still gets the step 3 error. A ceiling with `endpoints: []` instead reports `Network policy denied: … not in allowed endpoints`. Both deny the request before sending anything: a narrower tier can only remove authority.

> **Deprecated**: `security.allowed_endpoints` is a legacy field. It still works but is converted to a network grant at startup with a deprecation warning. Use `tool_policies.web_fetch.grants.network.endpoints` for new configs.

### Filesystem grants

File read/write paths are bounded to a set of allowed roots. An omitted list is permissive; a populated list confines paths to at/under one of the roots; an explicit empty list (`allow_write: []`) denies all writes:

```yaml
security:
  tool_policies:
    read_file:
      grants:
        fs:
          allow_read: ["/tmp", "/home/user/projects"]
    write_file:
      grants:
        fs:
          allow_write: ["/tmp", "/home/user/projects"]
```

Paths are normalized lexically before the check — `.`/`..` are resolved and the match is on path boundaries, so `/work` permits `/work/sub/x` but **not** `/workother/x` or `/work/../etc/passwd`.

Filesystem read limits also narrow `read_file`. Relative roots such as `project/../src` and `src/lib` can overlap when every `..` cancels a preceding directory in the same root. Different roots that cannot be compared safely (for example, a relative and an absolute root, or a root starting with `..`) contribute no common path. Use absolute roots without `..` to avoid ambiguity.

If `glob` or `grep` has no explicit `fs.allow_read` list, it inherits the `read_file` read restriction at that tier (configured tool policy or Agent per-tool grants). Only the read restriction carries over. Agent and session capability ceilings still apply. See [Find files and matching lines without shell](tools.md#find-files-and-matching-lines-without-shell).

> This is **advisory** confinement: symlinks are not followed, so a symlink under an allowed root can still point outside it. True confinement (a process that physically cannot see other paths) is the job of a sandboxed host — bubblewrap mounts or WASI preopens — which is planned. Until then, treat fs grants as a guardrail against accidental writes, not a boundary against a hostile tool.

### Agent and session ceilings

Set `capabilities` on an agent to narrow the grants available to its tools. For example, this profile denies HTTP requests through the network grant:

```yaml
# private's managed agent.yaml — apply with `/agent reload private`
tools: ["shell", "read_file", "remember", "recall"]
capabilities:
  network:
    endpoints: [] # deny HTTP requests through ToolHost
    allow_private: false
  fs:
    allow_write: ["/work"]
```

The session ceiling lives on the session itself (`SessionMeta.capabilities`) rather than in `config.yaml`, so it travels with the session and applies to whichever agents run in it.

> **Denying tool HTTP requests at the ceiling:** set `network.endpoints: []` on the session or agent ceiling to deny `ToolHost` HTTP requests from both `web_fetch` and `web_search`. This does not block shell or MCP network access. See [Network grants](#network-grants) for isolation guidance.

### Not an air-gap: what tool grants do not cover

Tool grants and ceilings are not an air-gap. In addition to the limits above, they do not cover:

- **Model and embedding providers.** The daemon sends the conversation to the configured model backend every turn, and `remember`/`recall` and memory recall send text to the configured embedding endpoint. Those connections carry model-chosen text, may be remote, and are not checked against any `network` grant. Choosing where a session's content goes means choosing its providers; a deny-all ceiling does not keep content local.
- **Operator skill catalog.** Disk skills under `.chaz/skills` and `~/.config/chaz/skills` are read once at startup, before any session exists, and become shared catalog content like prompt files and skill banks. A session `fs.allow_read` ceiling does not hide them, and `skill_list`/`skill_show` do no file reads at call time. Put only content every session may see in those directories.
- **Daemon infrastructure.** MCP server processes and connections, config and secret files, and bridge transports are operator configuration, not tool requests. MCP tool calls are not routed through the host's network check.

See [Network grants](#network-grants) and [Filesystem grants](#filesystem-grants) for the limits of the native host.

## Leak Detection

All tool outputs are scanned for secret patterns before entering the LLM context. The detector recognizes 12 patterns including:

- API keys (OpenAI, Anthropic, OpenRouter, GitHub, AWS, Google)
- SSH private keys
- PEM-encoded certificates
- Bearer tokens
- Generic high-entropy strings matching key formats

When a secret is detected:

- **Redact** (default): The secret is replaced with `[REDACTED]` and the output proceeds
- **Block**: The entire tool output is rejected

```yaml
security:
  leak_policy: "redact" # or "block"
```

## XML Tool Output Wrapping

Tool results fed back to the LLM are wrapped in XML delimiters:

```xml
<tool_output tool="shell">
file1.txt
file2.txt
</tool_output>
```

Angle brackets (`<`, `>`) in the tool output are escaped to `&lt;`/`&gt;`, preventing injection attacks where malicious content could break out of the delimiter and inject system-level instructions.

## Prompt Injection Detection

Tool outputs are scanned for prompt injection patterns (role markers, instruction overrides, chat template tokens). Currently warning-only -- detections are logged but not blocked.

## Tool Rate Limiting

Per-tool call frequency can be limited via the `rate_limit` field in tool policies:

```yaml
security:
  tool_policies:
    shell:
      rate_limit: 5 # max 5 calls per minute
    web_fetch:
      rate_limit: 20
```

A sliding-window rate limiter tracks call timestamps per tool within each agent turn. When a tool exceeds its limit, the call is rejected with an informative message including the retry-after time. The LLM receives this as a tool error and can adjust its behavior.

## Secret Management

API keys are stored in eidetica's SecretStore and resolved at the HTTP client boundary. Config supports environment variable references (`"${VAR_NAME}"`). Secrets are never included in LLM context or session entries.

## Agent-Level Controls

- **Tool narrowing**: Each Agent definition can restrict available tools via `tools:` (supports glob patterns like `"filesystem__*"`)
- **Capability ceiling**: `capabilities:` on an Agent attenuates _every_ tool call it makes (see [Agent and session ceilings](#agent-and-session-ceilings)) — the chokepoint for profiles like a no-network `private` agent or a write-confined `researcher`
- **Transitive narrowing**: Spawned children (peer Agents via `spawn_agent`, Workers via `spawn_worker`) can never have more tools than their parent
- **Worker scoping**: Workers are declared per-Agent under `workers:`. An Agent can only invoke a Worker that's declared under itself — no global Worker registry
- **Depth limiting**: Spawn depth is capped to prevent infinite recursion
- **Concurrency**: Global semaphore limits concurrent LLM calls to 10
- **Memory isolation**: New agents have no personal bank by default. Standalone banks require an explicit grant to the Agent's key, enforced by eidetica independently of Agent DB access. Legacy self memory stays on its existing Agent DB. There is no peer-wide "global" memory
- **Per-session serialization**: Only one agent task runs per session at a time, preventing duplicate responses from concurrent writes

## End-to-End Walkthrough

Scenario: harden an agent named `researcher` so it can shell out for read-only inspection and fetch from one upstream API, but nothing else.

### 1. Start from the agent settings

In the agent's settings (create it with `/agent new researcher`, then edit the folder `/agent hosted` lists):

```yaml
# researcher's managed agent.yaml — apply with `/agent reload researcher`
model: openrouter/openai/gpt-4o-mini
system_prompt_files: ["prompts/researcher.md"]
tools: ["shell", "read_file", "web_fetch", "remember", "recall"]
```

`tools:` is the outer envelope (the agent-level tool allow-list). Anything outside this list is invisible to the agent, no matter what `security:` says.

### 2. Layer in the security policy

```yaml
security:
  leak_policy: redact

  auto_approved_tools:
    - read_file
    - remember
    - recall

  tool_policies:
    shell:
      approval: Always # never auto-approve, even for trusted users
      rate_limit: 5 # max 5 calls / minute
      timeout: 30
      grants:
        shell:
          allow: ["ls", "cat", "grep", "find", "wc", "head", "tail"]
          deny: ["rm", "mv", "dd", "sudo", "chmod", "chown"]
    web_fetch:
      approval: UnlessAutoApproved
      rate_limit: 20
      grants:
        network:
          endpoints:
            - host: "api.example.com"
              path_prefix: "/v1"
              methods: ["GET"]
          allow_private: false
```

What just happened, layer by layer:

1. `shell` calls are throttled to 5/min before anything else fires.
2. Each `shell` call asks for human approval (`Always` overrides `auto_approved_tools`).
3. If approved, the `ShellGrant` allow/deny lists run; `rm -rf /` is denied even if the user said yes.
4. The grant accepts `GET` URLs with host `api.example.com` and paths beginning with `/v1`. The URL-host filter also applies; see [Network grants](#network-grants).
5. Any output is scanned for secret patterns; matches are redacted (set `leak_policy: block` to drop the entire result).

### 2b. Add an agent-wide ceiling

The `tool_policies` above bound each tool individually. To guarantee `researcher` can _only_ write under `/work` no matter which tool it reaches the filesystem with — `shell` (via `tee`, `>`) or `write_file` — add an agent-wide ceiling:

```yaml
# researcher's managed agent.yaml — apply with `/agent reload researcher`
# ...as above...
capabilities:
  fs:
    allow_write: ["/work"]
```

Now both the `shell` and `write_file` paths are attenuated by `allow_write: ["/work"]` at once. A per-tool `grants.write_file.fs.allow_write: ["/work/out"]` would narrow it _further_ (to `/work/out`), but nothing — not a per-tool grant, not a clever shell redirect — can widen it back beyond `/work`. That is the attenuation guarantee: inner tiers only subtract.

If the same agent runs in a session that carries its own `capabilities` ceiling, that intersects on top — the session can tighten `researcher`, never loosen it.

### 3. Watch it work

With logs at `info`, every enforcement decision is recorded. Tail the file and try a few requests in the TUI:

```text
INFO  Approval decision tool=shell decision=Approve
WARN  Shell command denied: deny pattern matched 'sudo'
WARN  Network request blocked by policy method=GET url=https://169.254.169.254/latest/meta-data
WARN  Tool output blocked by leak detector tool=read_file
WARN  Rate limited tool=shell
```

The "Approval decision" line is at `info`; everything else is `warn`. See [Logging — Security Audit Trail](logging.md#security-audit-trail) for a ready-made filter.

### 4. Adjust without restart

Most of `security:` is read at startup, so changes need a relaunch. The two exceptions:

- `/agent set <ref> tools=<comma,list>` adjusts an agent's allow-list at runtime (per-agent narrowing, persisted to the Agent DB).
- Adding or removing an MCP server reloads tool policies for the affected tools.

Everything else — grants, leak policy, rate limits — comes from `config.yaml` on next boot.
