# Logging

Chaz uses the [tracing](https://docs.rs/tracing) crate for structured logging. Default verbosity is `info`.

## Where Logs Go

| Mode             | Trace destination                             | Stdout            |
| ---------------- | --------------------------------------------- | ----------------- |
| TUI (default)    | `<state_dir>/chaz-tui.YYYY-MM-DD.log`         | Terminal UI       |
| `-p` / `--print` | `<state_dir>/chaz-cli.YYYY-MM-DD.log`         | Agent reply       |
| `cmd`            | `<state_dir>/chaz-cmd.YYYY-MM-DD.log`         | Command result    |
| `daemon`         | stdout (usually collected by your supervisor) | Traces            |
| `usage`, `roots` | stderr                                        | Subcommand output |

Transport bridges are separate processes and log on their own stderr.

The files rotate daily using the UTC date and Chaz keeps up to seven files
per mode. In file-logging modes, the stderr banner (for example,
`chaz logs: /path/to/state/chaz-tui.log (daily, keeps 7 days)`) gives the
directory and log name **without the date**. It does not name a file to open.

`state_dir:` in the config overrides the default log directory. On Linux that
default is `$XDG_STATE_HOME/chaz` when `XDG_STATE_HOME` is an absolute path,
otherwise `~/.local/state/chaz`. This is separate from the Eidetica connection
target, even if your SQLite file happens to be in the same directory.

## Find the log after a failed launch

If you can reproduce the failure, start Chaz from a terminal with debug
tracing enabled. Redirect only stderr so the TUI can still draw:

```bash
RUST_LOG=debug chaz --config config.yaml 2> chaz-startup.stderr
```

Check `chaz-startup.stderr` first. Errors before tracing starts, such as a
missing config file, can appear there without a banner or a new log file.
After tracing starts, stderr can still contain the banner and a reported
error, but it does not capture the rolling traces.

List the dated files in the resolved state directory. Pick the file for the
launch's UTC date and check for its `Starting chaz` record to distinguish it
from earlier starts in the same file:

```bash
# Set this to the directory in the banner or resolve state_dir as above.
state_dir=/path/to/state
ls -1 "$state_dir"/chaz-tui.*.log

# Replace the example date with the date on the file you selected.
log="$state_dir/chaz-tui.2026-12-27.log"
tail -n 50 "$log"
```

For print or command mode, use `chaz-cli` or `chaz-cmd` in place of
`chaz-tui`. If no file matches, recheck that you have the directory and mode
for that invocation, then check stderr for an error before the log opened.

## Startup phase timings

At `info` level, `Startup:` records separate `elapsed_ms` values for selected
agent references, peer defaults, hosted indices, stored secrets, backend
credentials, web search, embedding, security policies, extension dependencies
and server settings. Extension installation and tool registration have their
own timings. Session-registry logs further separate group/peer database setup
and callback installation. `critical_path_ms` measures the whole server build;
`time_to_gateway_ms` also includes connection setup.

For a slow client launch:

1. Find that launch's `Session registry initialized` and `Startup:` records
   in the TUI log. Compare phases from the same launch, not different loads.
2. Check `executor_components=false` on web search, embedding and extension
   installation. These execution phases are skipped for clients, while
   backend credentials and command-provider installation still run.
3. Identify the slow phase before changing configuration. A slow registry
   lookup is not extension installation; rendering readiness also does not
   establish that the separate executor is ready to answer.

A client launch might show these fields (timestamps omitted; timings vary):

```text
Startup: web search configured elapsed_ms=0 executor_components=false
Startup: embedding configured elapsed_ms=0 executor_components=false
Extensions installed elapsed_ms=3 executor_components=false mcp_servers=0
```

The zero execution-phase timings do not mean the whole launch is instant.
If the registry phase dominates, inspect its group/peer database timings
rather than disabling command providers or changing executor credentials.

## Service shutdown phases

At `info` level, compare these events from the same process invocation:

| Event                              | Fields                                                                          |
| ---------------------------------- | ------------------------------------------------------------------------------- |
| `Service shutdown signal accepted` | `signal`: `sigterm` or `ctrl_c`; `phase`: `steady_state` or `reconnect_backoff` |
| `Registered-session cleanup begin` | `cause`                                                                         |
| `Registered-session cleanup end`   | `cause`, `elapsed_ms`                                                           |

`cause` is `terminal_shutdown` when the supervisor selects a signal during
steady state, `shutdown_listener_ended` when that wait ends without a signal,
`generation_replacement` before reconnect, `generation_finished` when the
generation exits on its own, or `service_probe_failed` after a non-retryable
probe failure. Cleanup requested outside the service supervisor uses `explicit`.

1. For a normal steady-state stop, expect the signal event followed by both
   cleanup events, for example (timestamps and log targets omitted):

   ```text
   Service shutdown signal accepted signal="sigterm" phase="steady_state"
   Registered-session cleanup begin cause="terminal_shutdown"
   Registered-session cleanup end cause="terminal_shutdown" elapsed_ms=3
   ```

2. If the begin event appears but the end does not, check for the end later in
   the same invocation. The begin event shows that session cleanup started;
   the end event covers only that phase, not process exit. Retries can repeat
   the pair.
3. When a signal is accepted during reconnect backoff, the old generation's
   cleanup has already run with `cause="generation_replacement"`. No new
   terminal cleanup pair is expected. A missing signal event alone does not
   establish whether the process received the signal.

## Controlling Verbosity

Set the `RUST_LOG` environment variable:

```bash
# Default: info level and above
chaz --config config.yaml

# Debug: detailed operational info (tool results, LLM traffic)
RUST_LOG=debug chaz --config config.yaml

# Errors only
RUST_LOG=error chaz --config config.yaml

# Per-module filtering
RUST_LOG=chaz_core::runtime=debug,chaz_core::security=warn chaz --config config.yaml
```

## What Gets Logged

### info (default)

At the default level you'll see:

- **Startup**: config loaded, agent count, tool registry ready, bridge mode, eidetica sync address
- **Sessions**: new session creation, bridge callback registration
- **Agent lifecycle**: ReAct loop completion and tool-iteration count
- **Tool execution**: shell commands run, files written, web fetches initiated
- **Security**: approval decisions (approve/deny/approve-all), MCP server restarts
- **Scheduling**: schedule fires, manual triggers

### TUI readiness milestones

Use these separate `info` events to distinguish startup, historical loading and
an explicit creation request:

| Event                                 | Meaning                                                                                     |
| ------------------------------------- | ------------------------------------------------------------------------------------------- |
| `Session registry callback installed` | Registry initialization is complete; `total_elapsed_ms` covers registry setup only          |
| `TUI first frame drawn`               | The loading view is painted before connection/build; includes `first_frame_ms`              |
| `TUI launch ready`                    | Connection/build and any selected-session hydration succeeded; includes `usable_session_ms` |
| `TUI ready frame drawn`               | The ready loop has painted the hub or loaded conversation                                   |
| `TUI session catalog completed`       | A historical catalog attempt finished; includes its generation, elapsed time and success    |
| `TUI new session requested`           | A creation was accepted; includes the action ticket                                         |
| `TUI session composer ready`          | The observed session tab is ready for input; includes ticket, session ID and agent          |

Compare request and composer timestamps for the same ticket. The interval from
startup or gateway readiness to a later user request includes user think time,
so it is not creation latency. A completed catalog attempt may be obsolete;
its generation must still match the hub before its rows can be applied.
The first-frame event does not claim that the backend is ready or that a named
session has finished loading.

### warn

Warnings indicate degraded or blocked operations:

- **Secret leaks**: detected patterns and action taken (redact or block)
- **Network policy**: SSRF blocks (private IPs, internal hostnames), endpoint denials
- **Shell policy**: commands denied by allowlist/denylist
- **Tool issues**: execution errors, timeouts, unknown tools, rate limiting
- **Injection**: prompt injection patterns detected in tool output
- **Approval**: channel failures (auto-deny)

### error

Errors indicate failures needing attention:

- Matrix login or sync failures
- Session database errors (load, persist, commit)
- Agent execution failures
- Bridge crashes

### debug

Verbose output useful for development and troubleshooting:

- LLM request/response details (model, message count, finish reason)
- Individual tool results with content preview
- Model resolution (requested vs resolved, backend selected)
- File read operations with byte counts
- Memory store/recall operations
- HTTP response status and body size
- Shell command exit codes
- MCP JSON-RPC message traffic

## Redirecting to a File

For `daemon` (logs default to stdout), redirect to capture them:

```bash
# Background with log file
RUST_LOG=info nohup chaz --config config.yaml daemon > chaz.log 2>&1 &

# Follow logs
tail -f chaz.log
```

TUI, `-p` / `--print`, and `cmd` traces are already written to disk. To follow
them live in another terminal, [select the dated file](#find-the-log-after-a-failed-launch)
and run `tail -f "$log"`. Switch to the new dated file after rotation at midnight UTC.

## Security Audit Trail

For security auditing, `warn` level captures all enforcement actions. The exact pipeline depends on where the logs land for your bridge:

```bash
# Daemon mode — capture stdout traces and stderr diagnostics, then filter
RUST_LOG=chaz_core::security=info,chaz_core::runtime=warn chaz --config config.yaml daemon 2>&1 | \
  grep -E "WARN|denied|blocked|SSRF|leak|Approval"

# TUI / CLI mode — use the dated file selected above
tail -f "$log" | \
  grep -E "WARN|denied|blocked|SSRF|leak|Approval"
```

Key events to monitor:

- `Secret detected in output` — a tool returned content matching a secret pattern
- `Network request blocked` — SSRF or endpoint policy denial
- `Shell command denied` — command not in allowlist or on denylist
- `Approval decision` — tool approval granted or denied, with tool name
