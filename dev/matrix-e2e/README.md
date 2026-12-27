# Matrix bridge end-to-end test

Stands up a throwaway Matrix homeserver, drives a real conversation through the
bridge, and checks ordinary Matrix-origin finals, terminal `no_reply({})`, and
explicit `matrix__send` delivery to the attached room.

```bash
just e2e                        # from inside `nix develop`
just e2e --keep                 # leave the workspace behind to poke at
just e2e --verbose              # stream component logs while it runs
just e2e --threaded-only        # iterate on the threaded phase with a fresh fixture
just e2e --history-only         # test the opt-in direct-room history adapter
just e2e -- --transport static-iroh # exercise direct loopback UDP sync
just e2e -- --transport iroh    # exercise public Iroh discovery
```

Exit status is the result: `0` passed, `1` failed, `2` the harness could not
start.

The standalone `.github/workflows/matrix-e2e.yml` defines HTTP and static-Iroh
runs on main pushes and manual runs, not on pull requests or merge-queue entries.
It pulls Synapse into the closure, uses no secrets, and can be disabled without
blocking ordinary CI or publishing.

## Two services without a bridge

Run `nix develop .# -c just e2e-service` from the repository root. This
separate acceptance test uses two temporary SQLite owners running Eidetica's
`ServiceServer` from the same Cargo revision as the SDK. Each has its own
account, device, Unix socket and loopback HTTP sync listener. Only the existing
session and Agent DB are shared: the joining account gets Write on each and
the devices get Read. No Synapse, external model or existing store is needed.

1. Check the initial session description. After setup clients disconnect,
   write a new description from the client service. Wait for the new entry
   in the executor's local storage **before** connecting a reader, then verify
   the description through the service. Restart the receiving owner on the
   same storage and repeat with a different description.
2. Run a same-login control, then repeat with the client on its own service.
   Both create an ordinary session, attach the default agent and queue a
   prompt. Separate loopback endpoints count executor and client requests.
   Expect one stub reply, no client execution and no duplicate after the
   executor reconnects.
3. Read the observations separately. `executor Agent DB listed: true` with
   `acquired: false` means the reference crossed peers but the session did
   not. The resident watcher uses the local catalog; the cross-peer watcher
   selects bridge-exposed sessions. The test deliberately does not expose,
   manually import or grant access to the new session. An incomplete handoff
   exits nonzero, even when the control and background transfers succeed.

## What it covers

A message enters over Matrix, crosses into a session database, syncs to the
agent peer, and syncs an addressed outbox event back to the bridge. An
ordinary final from a Matrix-origin turn is saved locally and posted through
the same outbox; a local-origin final never posts. That round trip spans four
processes and the sync layer between them, which unit tests cannot reach.

It does not use a paid model. The stub deterministically uses `matrix__send`
for explicit-send cases (with a later local-only final), calls terminal
`no_reply({})` on ambient chatter, and produces an ordinary final for a
separate ambient reply case. A transport pass checks exact outbound counts,
not merely whether final text was generated.

`--history-only` provisions a separate direct-key root before either bridge or
daemon starts. It searches a later page and reads around the match, then checks
clear markers, an unknown cursor, cancellation while a homeserver request is held,
and the original deadline after reopening the daemon. An authorized clear then
replaces the session without transferring the tool. The stub and room timeline
count turns and sends separately. This mode uses loopback HTTP only and never
uses the optional real model.

### The split it exercises

The bridge and the agent are two separate peers, each with its own backend file
and its own key. They share no process and no database handle; everything
between them moves through eidetica sync.

```
@puppet ──Matrix──▶ Synapse ──▶ chaz-matrix ──┐
                                  (bridge)     │  eidetica sync
                                  no agents    │  over loopback
                                  no LLM       ▼
                                              chaz daemon
                                              runs the agent ──▶ stub LLM
                                              addressed send syncs out
```

Four things have to hold for a run to pass, and each is a distinct failure:

1. The bridge bootstraps into the agent's DB with the key it was granted.
2. An inbound room message becomes an entry in a session DB.
3. That session DB reaches the daemon, which notices and runs a turn.
4. The addressed send syncs back; only the matching bridge delivers it to the room.

Because the harness waits on a specific observable at each step — the daemon's
readiness line, the bridge's Matrix login, the agent's join, then the reply —
the step that times out tells you which of the four broke, without reading a
log first.

The default encrypted cases also send a generated PNG across a private local
handoff shared by the two peers. A stub executable writes one fixed PNG in
the generator's private output directory, with deliberately unusable stdout.
The verified recipient checks `m.image`, the exact thread root (different
from the requesting event ID), no fallback and the downloaded, decrypted
bytes. After each missing, tampered or stale-route refusal and completed
turn, an ordinary reply on the same thread crosses the delivery queue.
Whole-room ciphertext counts then rule out a stray post on the timeline or
another thread. No image provider is called.

Two constraints worth holding onto, because both have caused confusing
failures:

- **`chaz_group` and `chaz_peer` never sync.** Routing metadata and credentials
  are peer-local by design. If a test seems to need one of those to cross
  between the bridge and the daemon, the test is wrong, not the sync layer.
- **A login belongs to exactly one agent.** There is no shared-login gateway,
  so a second agent in a test needs its own Matrix account.

### Restart and reconnection

Two restart cases follow the cold-boot conversation to catch regressions in
persistence and reconnection:

- **Bridge restart (Case A):** The bridge is killed and restarted
  mid-conversation. The bridge key persists on disk, so it must reconnect
  without asking for re-authorization — a pending-approval line in the
  restarted bridge log is a hard failure. A third message is sent through the
  restarted bridge and the reply is asserted.
- **Daemon restart (Case B):** The daemon is killed and restarted
  mid-conversation. The daemon must come back online and resume answering
  messages in the same room. A fourth message is sent and the reply is
  asserted.

The attachment lifecycle case explicitly detaches the DM and reattaches its
original session twice. It checks exact-ID errors, no model wake or historical
output replay, and a new addressed reply after reattachment. Synthetic Rust
fixtures separately cover ambiguous legacy data without touching live stores.

Both restart cases use `replies_at_least <n>` rather than `reply_arrived`, because
`reply_arrived` checks `length > 0` and would pass instantly on the first
reply without testing the restart.

An explicit `matrix__send` can arrive before its turn's final and durable
completion. Before resetting the daemon to its pre-session snapshot, the
harness waits for the cold turn's `Completed` record on the surviving bridge,
so recovery can pull it back. Before the later daemon restart it waits for four
completed DM attempts on the daemon. Waiting only for room replies can interrupt
a turn or discard its unsynced completion; the final durable-completion check
cannot recover a record that was lost during reset.

### Group rooms and allow_list

A third room holds the cases about who the bridge answers, with the puppet, the
stranger, and the agent all joined:

- **First join (ordinary phase):** the puppet saves a real pre-join mention by
  event ID. After the room's join cutoff is ready, the loopback sync proxy
  replays it alongside the live bare message. The harness requires the proxy
  to log that exact ID and the bridge to observe the bare message before
  sending the live mention. Only the live mention may start a turn; its
  context must include the live observation but not the pre-join mention or
  the text before `!chaz clear`.
- **Bare message (Case 1a):** unaddressed text in a group room must not become
  a turn. An attached room records it as observation; the next mention
  exposes it in model context. Asserted on the bridge's observation log,
  the stub turn count, and that later context. The bridge
  runs with `chaz_matrix_bridge=debug` so that line is in its log.
- **@-mention (Case 2):** the same text with the agent mentioned must be
  answered.
- **`!chaz` prefix (Case 1b):** the command channel is answered without a
  mention.
- **allow_list (Case 3):** the stranger sends `!chaz`, which clears the
  addressing gate, so `allow_list` is the only thing left that can produce
  silence. A bare message here would prove nothing Case 1a does not.

### Native tool rounds

The `react test` turn first calls `compact`, then `matrix__send` with a distinct
`react-send` marker, then returns a `react-local-final` marker.
The explicit send makes that final local-only; a compact-only Matrix-origin
turn would post its ordinary final to the room.
The harness requires both real tool results, durable completion, and the local
final in the session database.
It checks that the room contains exactly one explicit send and no local final
only after the next turn's reply crosses the same bridge binding.
Checking immediately after daemon completion would race asynchronous delivery.

Next, the same direct room asks for `native tools twelve rounds`. The stub issues twelve distinct `calculate`
calls, checking each call ID, arguments, and real wrapped arithmetic result
before advancing. Only call/result pairs after the current user message count;
historical results cannot skip rounds. Native `calculate` definitions must
remain offered on every request, including after rounds 10, 11, and 12.

The harness requires the exact distinct `twelve-round-complete` terminal reply
in Matrix and validates all thirteen request stages in the stub log. A forced
no-tools summary or early canned reply cannot satisfy it. Stub contract tests
run before the disposable services start, including wrong/denied results and
withdrawn tools; run them alone with `python3 dev/matrix-e2e/test_stub_llm.py`.

The twelve-round ordinary Matrix-origin final uses the current outbox path.
The harness also waits for its durable completed attempt.
Before starting it, the compact/send case must receive its own matched results
and durably finish; an older Matrix-send result is not a barrier.
Spawned processes and administration use a disposable HOME so host-global
skills do not enter the model fixture.

### Encrypted rooms

A cross-signed puppet device opens an encrypted DM with the agent. A second,
unsigned puppet device shares the room:

- **E1/E2** — a plain message and a `!chaz` command are decrypted and answered,
  and the probe decrypts the replies.
- **E3** — the unsigned device receives the same reply as undecryptable, with
  the key withheld as `m.unverified`. That proves the bridge knew about the
  device and withheld the key on purpose, rather than missing it.
- **E4** — a message from the unsigned device is logged as undecryptable and
  gets no answer. A later message from the signed device is the barrier.
- **E5** — after a bridge restart the device id and device key are unchanged,
  no new cross-signing identity is created, and the room still works.
- **E6** — the server's copy of the room holds only `m.room.encrypted` events
  from the agent, never a plaintext `m.room.message`.

### Threaded sessions

A full run also starts a fresh two-peer fixture for `threaded-sessions`:

- Two top-level messages produce distinct session IDs and replies with the correct thread relations.
- A loopback proxy duplicates SDK sync events; root and reply redelivery must not produce extra turns.
- Commands and simultaneous approvals stay local to their threads. Unauthorized senders and non-text events cannot open threads.
- Enabling the mode detaches the old room-wide session, including pending approvals and later output. Switching back to normal preserves existing threads.
- Bridge restart delivers a response written while the bridge was offline. Bridge and daemon restart retain thread identity, and old approval expiries are not announced again.

`--threaded-only` skips the ordinary-room restart and ReAct cases for iteration.
Both phases are required for the full gate.

### Room reset

The `chaz-matrix rooms` maintenance command runs against the same throwaway
homeserver. Plain `leave-all` previews without leaving, `--execute` leaves the
joined rooms, and a final list reports nothing to do. The bridge then rejoins
the DM. The harness waits for a new cutoff record for that room, then requires
one new model turn and the eighth Matrix reply. The turn must contain the live
prompt, not messages sent during the absence or reimported old live messages.

After those checks, the harness stops the bridge and creates a pending invite.
`leave-all --reset` must preview both the invite and joined DM without changing
either. With `--execute`, it must reject the invite, leave the DM and forget
both. Server queries require zero joined rooms and invites, and denied DM
history access, while the group room left by plain `leave-all` stays readable.
A second reset has nothing to do. Neither path may print the agent's password.

### Personal workspace

The bridge login sets `workspace_manager` to the puppet. After the reset the
harness restarts the bridge and opens a fresh encrypted DM from the cross-signed
probe device, which drives every workspace command because the Lobby and chats
are encrypted:

- **Setup (W1):** `workspace setup` must create nothing; `confirm` creates a
  Space (`m.space`) listing the Lobby and Notifications. All are invite-only with joined-only
  history, no guests, the workspace marker, the puppet at power 100, nobody but
  the agent and puppet joined or invited, and no directory entry. The Lobby and
  Notifications are encrypted. Repeating setup returns the same Notifications
  room and session without creating another room.
- **Command-only Lobby (W2):** plain text gets a notice and no stub turn, and
  the bridge binds no session to the Space or Lobby.
- **New chat (W3):** `chat new` creates a private encrypted room listed in the
  Space. A message there is answered there, the Lobby receives nothing, and
  exactly one session is bound to the room.
- **Restarts (W4):** after both the bridge and daemon restart, the same chat
  answers, `chat list` still shows it, no replacement session is created and no
  second room appears.
- **Confirmed rename (W5):** the stub calls `matrix__rename`. The proposal,
  a confirmation in the sibling chat, and a confirmation with a different
  title leave the labels alone. The exact confirmation changes the Matrix
  name and the original session's description. A fresh message in the same
  room still reaches the preceding conversation.

Room-creation uncertainty and partial-step recovery are covered by the bridge's
hermetic unit tests. This harness does not inject network faults or verify a
particular desktop or mobile client's navigation UI.

## Transport

| Flag                      | Daemon-to-bridge sync                                                |
| ------------------------- | -------------------------------------------------------------------- |
| `--transport http`        | **Default.** Loopback HTTP only.                                     |
| `--transport static-iroh` | Loopback UDP only, with no relay or address lookup.                  |
| `--transport iroh`        | Production Iroh with n0 discovery and relays. Needs internet access. |

`static-iroh` is built into the test binaries by `just e2e`, not into ordinary
builds. Each peer reuses its chosen UDP port and saved endpoint identity for
every restart, so the bridge can keep the original, unmodified share ticket.
Nix may fetch dependencies during provisioning, but the fixture's sync traffic
stays on loopback. This covers direct sync, not NAT traversal or n0 connectivity.

1. Run `just e2e -- --transport static-iroh`. Look for
   `static-Iroh ticket: direct UDP at 127.0.0.1:<port>, no relay or HTTP hint`,
   followed later by `PASS — all restart cases passed (bridge + daemon)`.
2. A ticket with an HTTP hint is refused with `unexpected HTTP hint in static-Iroh ticket`,
   even if it also carries a valid Iroh address. The harness checks this on every run.
   If an old binary refuses the fixture config, rebuild with `just e2e` and rerun
   on fresh state; don't strip the hint or switch to public Iroh to work around it.

## What it stands up

| Process       | Role                                                          |
| ------------- | ------------------------------------------------------------- |
| Synapse       | Throwaway homeserver on a free port, loopback only            |
| `stub_llm`    | OpenAI-compatible endpoint returning one fixed reply          |
| `chaz`        | The agent peer, in `daemon` mode                              |
| `chaz-matrix` | The bridge, logged in as `@agent:e2e.test`                    |
| puppet        | `curl` against the client-server API, standing in for a human |

Three accounts are registered per run — `@agent:e2e.test` for the bridge,
`@puppet:e2e.test` for the human side, and `@stranger:e2e.test` for a sender
the bridge must refuse. Passwords are generated per run. Everything lives in
one `mktemp -d` workspace and is removed on exit, including after a failure or
a Ctrl-C.

The homeserver and stub model always listen on loopback. Only the public
`--transport iroh` mode needs an internet connection for peer sync.

## Bring-up without a human

The bridge normally needs its access request approved by hand. The harness
avoids that entirely:

1. `chaz-matrix --print-pubkey` reports the key the bridge will authenticate as.
2. `chaz cmd '/agent invite chaz <key> write'` pre-authorizes it.
3. `chaz cmd '/agent share chaz'` mints the ticket.

Pre-authorized access bootstraps straight through, and the harness fails loudly
if the bridge logs a pending request instead — that would mean the
pre-authorization silently stopped working, which is exactly the regression this
sequence exists to protect.

## Notes

- **The main rooms are unencrypted; one room is encrypted.** The plaintext
  cases use plain HTTP against the client-server API, with no client library.
  Encryption needs a real Olm/Megolm device, so the encrypted cases drive
  `e2ee_probe` (`crates/matrix-bridge/examples/e2ee_probe.rs`), a small
  matrix-sdk client that keeps each device's store in the workspace. `just e2e`
  builds it; override its path with `E2EE_PROBE_BIN`.
- **The bridge starts from a pre-encryption session.** The harness logs the
  agent in over HTTP and writes a session file with no crypto store, like every
  bridge deployed before encryption support. The first start must upgrade that
  device in place. Creating a fresh device would pass the other cases and miss
  the path a real upgrade takes.
- **HTTP mode registers only loopback transports.** It also strips any
  `iroh:` ticket hints defensively. Static Iroh instead checks the full native
  ticket, and public Iroh keeps its existing discovery hints.
- **`XDG_CONFIG_HOME` is redirected into the workspace**, because
  `/agent share` writes a copy of every ticket under the config directory.
- **Ports are requested from the kernel**, not hardcoded, so a run does not
  collide with a daemon already running on the machine.
- **Every `curl` carries `--max-time`.** A poll loop is only bounded if each
  attempt is, and a server that accepts a connection and then stops answering
  is otherwise an attempt that never returns.
- **Spawned processes die with the harness, even when it is killed outright.**
  `cleanup` runs from an `EXIT`/`INT`/`TERM`/`HUP` trap, and no trap runs after
  a `SIGKILL`. So everything `spawn` starts — the components, and the `tail -f`
  that `--verbose` attaches to each log — goes through `with_pdeathsig`, which
  asks the kernel for `PR_SET_PDEATHSIG` and gets the process TERMed when the
  harness goes away for any reason. That is what stops an aborted run from
  stranding daemons on the machine. The temporary workspace is the one thing a
  `SIGKILL` still leaves behind, because deleting it needs code the harness no
  longer gets to run. `PR_SET_PDEATHSIG` is Linux-only; on other platforms the
  wrapper is a plain exec and an abrupt kill leaks as it always did.

## Pinned dependency and fresh-state acceptance

The harness derives the Eidetica provisioning CLI's immutable revision from
`Cargo.toml`, matching the consumer's Cargo lock. It provisions fresh peer
stores and uses only the local stub model. No local dependency overlay is
needed for the accepted upstream revision. `EIDETICA_FLAKE` is an explicit
provisioning override; leave it unset for normal exact-pin acceptance.
Keep the consumer revision, dependency identity and component logs with results.
A fresh-state pass does not establish compatibility of a production database.

When upgrading an existing Eidetica database across verification-rule changes,
follow Eidetica's [offline trust-reset procedure](https://github.com/arcuru/eidetica/blob/main/docs/src/design/verification.md#explicit-trust-reset-on-verification-rule-upgrades)
with every owner stopped and a backup retained. This is an operator step, not
an automatic startup reset. The fixture uses fresh Eidetica databases and upgrades
only the legacy Matrix session/device state.

### Supervised live smoke test without production state

A local pass does not establish live-homeserver compatibility or a safe upgrade of
existing Eidetica verification labels. Keep those as separate operator gates:

1. With operator approval, create disposable bot and sender accounts on the target
   homeserver. Use a new, isolated Chaz daemon/bridge configuration, fresh Eidetica
   databases, separate Matrix stores, and the local stub model. Do not copy production
   tokens, databases, login directories, or account cross-signing secrets into them.
2. Cross-sign the sender's device, then test an encrypted DM: ordinary text and
   `!chaz help` must get decryptable replies. Inspect raw room history for
   `m.room.encrypted`, not only the client's decrypted display. No manual trust
   ceremony with the bot should be required for these fresh identities.
3. Add an unsigned sender device. Confirm deliberate reply-key withholding and
   ignored incoming messages; also check an unencrypted room and allow-list rejection.
   Do not weaken policy or reset an identity to make a failing case work.
4. Stop and restart only the isolated bridge, keeping its session and store together.
   Confirm unchanged device/key fingerprints, no replacement identity, and another
   encrypted reply. Retain redacted logs and revision/binary fingerprints, then stop
   the test processes and retire the disposable accounts with operator approval.
5. Before a later production upgrade, separately assess the old Eidetica revision's
   verification rules and inventory all owners. Rehearse the documented offline
   trust reset and re-verification on an isolated backup copy with network sync
   disabled. Reset only disposable local verification labels, not Matrix identities
   or immutable Entries. A successful fresh-state smoke test is not migration proof;
   do not start the new version against production data until the operator approves
   the backup, offline procedure, and rollback plan.

## Writing a new case

`run.sh` is deliberately a single linear script rather than a framework: it
reads top to bottom, and a new case is usually a few lines inserted where the
existing conversation happens. Four helpers carry most of the weight.

| Helper                            | Use                                                                      |
| --------------------------------- | ------------------------------------------------------------------------ |
| `spawn <name> <cmd...>`           | Start a process, log to `$WORKSPACE/<name>.log`, register it for cleanup |
| `wait_for <what> <secs> <cmd>`    | Poll until `cmd` succeeds, or fail naming `<what>`                       |
| `replies_at_least <n>`            | Assert at least `n` replies with the stub marker (multi-turn); see below |
| `fail <message>`                  | Abort with a red message and exit 1                                      |
| `mx <METHOD> <path> [tok] [body]` | One client-server API call against the throwaway homeserver              |

Assert on an observable, never on a sleep. Every wait is bounded, because a
harness that hangs is worse than one that fails — CI will sit on it until the
job timeout, and locally it looks like a wedge rather than a bug.

Prefer an observable the component writes down itself over one inferred from
what did not happen. A case that asserts nothing happened passes on a system
that is merely slow, and passes just as well on one where the feature is gone.

**A second turn in the same room**, to cover context rather than first contact:

```bash
TXN="e2e-$(date +%s%N)"
mx PUT "/_matrix/client/v3/rooms/$(jq -rn --arg r "$ROOM_ID" '$r|@uri')/send/m.room.message/$TXN" \
	"$PUPPET_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"second"}')" >/dev/null
wait_for "the second reply" 120 reply_arrived
```

Note that `reply_arrived` matches on the stub's fixed marker, so it is true the
moment the _first_ reply is present. A second-turn assertion needs its own
predicate — count matching messages and require two, rather than reusing this
one and passing instantly.

**A restart mid-conversation**, which is where the real bugs live:

```bash
kill -TERM "$BRIDGE_PID"          # set when the bridge was spawned
wait_for "bridge to exit" 30 sh -c "! kill -0 $BRIDGE_PID 2>/dev/null"
spawn bridge-restarted "$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG"
BRIDGE_PID="$SPAWNED_PID"
wait_for "bridge back online" 120 grep -q "Matrix login spawned" "$WORKSPACE/bridge-restarted.log"
```

`spawn` leaves the new pid in `$SPAWNED_PID` rather than printing it, because a
command substitution would run it in a subshell where the cleanup registration
is discarded and the process outlives the run. `$DAEMON_PID` and `$BRIDGE_PID`
are already captured that way.

The bridge keeps its key across restarts, so it should come straight back
without re-authorization. A restart that asks to be approved again is a
regression in exactly the identity handling this harness pre-authorizes.

**A different agent or model** means editing the `/agent new` bring-up
command (agent settings) or the daemon config heredoc (backends). Root config
defines no agents — the agent DB is the only source of truth, so rerunning
bring-up against an already-populated `--keep` workspace fails because the
agent already exists; use `/agent set` there instead.

**A tool call** is driven by the message body. `stub_llm.py` answers with a
`tool_calls` response when a user message asks for one, and with the
fixed reply otherwise, so the ReAct case owns its own turn and every other turn
stays on the plain path. Branch on content, never on a request counter — a
counter attaches the special response to whichever turn arrives first, which is
the cold-boot turn.

**A case that asserts silence** needs a barrier, not a wait. Send the message
that must be ignored, then one that must be answered, wait for the second
answer, and only then assert the first produced nothing. A fixed window asserts
only that the bridge is slower than the window, and it costs that window on
every green run.

The barrier's answer has to be distinguishable from the forbidden one, or the
assertion fires on whichever landed first and passes for the wrong reason.
Ordinary model replies carry the same fixed string, so those replies cannot be
told apart in the room. For the model path, wait on `stub-llm.log` — it logs
a `turn:` line with the user messages each new turn was given — and assert on
how many turns ran. Count `turn:` lines, not `request:` lines, which also include
tool follow-ups. This distinguishes live observations that become context without
waking the model from pre-join events that must not become context at all. For
the `!chaz` path, pick two commands whose replies differ.

### Pinned schedules in an encrypted room

After E1–E6 (whose exact counts remain unchanged), the agent calls `schedule_add`
to create two real pinned intervals capped at one fire each. One scheduled
turn explicitly calls `matrix__send`; the other returns only a normal final.
The signed probe decrypts the explicit post and requires ciphertext on the
wire. The harness waits for each retired pinned row and persisted terminal
Message, then observes a distinguishable encrypted command-reply barrier.
Exact wire counts prove one explicit scheduled post, no duplicate final, and
zero posts from the no-send scheduled final. Plaintext DM counts are unchanged.

The stub matches the scheduler's private first System message, not old user
text. Current ReAct results are recognized by their call ID at the request's
end, so history cannot re-create a schedule or substitute a stale send result.

### Keep the stub boring

The stub exists so a failure is never ambiguous. If a case starts needing the
model to behave in a particular way, prefer asserting on what reached the stub
(`stub-llm.log` records every request) over teaching the stub to be clever. A
smart stub is a second implementation of the thing under test.

## When it fails

Every component logs into the workspace. Phase messages include elapsed seconds;
registration logs a start and duration for each account, followed by separately
named Eidetica provisioning phases. Re-run with `--keep` and read:

| File                     | What it holds                                        |
| ------------------------ | ---------------------------------------------------- |
| `bringup.log`            | pubkey, invite, and ticket minting                   |
| `daemon*.log`            | the agent peer, with separate files for each restart |
| `bridge.log`             | Matrix login, bootstrap, room handling               |
| `synapse.log`            | the homeserver                                       |
| `stub-llm.log`           | requests the agent actually made                     |
| `register-<account>.log` | individual account creation                          |

The failure message names the step that timed out, and each step waits on a
specific observable — the daemon's readiness line, the bridge's Matrix login,
the agent's join, then the reply — so the step that fails is the one that
broke.

The `Matrix E2E` workflow (`.github/workflows/matrix-e2e.yml`) keeps the
fixture outside Nix's temporary shell directory and uploads
`matrix-e2e-diagnostics` **only on failure**, including a ten-minute harness-step
timeout. The artifact expires after seven days. It contains `harness.log`, the
separate component/registration logs, Synapse's file log, and both disposable
peers' `eidetica.db` files with any `-wal`/`-shm` sidecars. Keep sidecars beside
their matching database when inspecting a copy. A setup failure may precede the
creation of either peer database; the harness log identifies that phase.

The upload excludes YAML configs, Matrix login sessions and crypto stores,
probe stores, Synapse's database/keys, and share tickets. The retained Eidetica
stores still contain disposable peer identities and fixture conversation state;
they are diagnostic data, not a reusable deployment or a public-text attachment.
Never substitute production accounts, credentials, databases, or transcripts.
No artifact is uploaded on success; the runner discards the kept workspace.

For example, after a failed hosted run:

1. Open its **Matrix E2E** job and download `matrix-e2e-diagnostics`.
2. Read `harness.log`. Lines such as `==> [4s] registering @agent:e2e.test`
   and `==> [6s] registered @agent:e2e.test in 2s` separate registration
   latency from `initialising daemon Eidetica store`. If an account never
   finishes, its start line and `register-agent.log` locate the stalled call.
3. For a restart assertion failure, compare `daemon-participation.log` with
   the corresponding `bridge*.log`, `stub-llm.log`, and **copies** of both
   peer databases. Do not infer lost authorization merely from an adjacent
   background-sync permission error. Retain the failing evidence before
   proposing a repair; a later green run does not explain it.

## Key-maintenance acceptance

Run `just e2e-keys` for the actual local `chaz-matrix keys` CLI against a separate
disposable Synapse. This exercises staged reset UIAA cancellation/rejection,
process death with real replacement keys, server commit with a lost query
response, safe resume, fresh-store same-identity/standard-backup restore, wrong
secrets, private recovery files and own-account SAS with negative controls.
A test-only Untrusted diagnostic proves imported key material without changing
the bridge's CrossSigned policy. No model is called.

`CHAZ_MATRIX_BIN` and `KEY_PROBE_BIN` can select previously built binaries.
`KEY_TEST_WORKSPACE` selects a retained private fixture directory; use a new one
for each run. Otherwise the harness creates one in the temporary directory.
Account credentials and recovery material stay in that private fixture tree.
Only public fingerprints, test names and the final counted summary are output.
The whole transport suite (`just e2e`) separately verifies that a live bridge
rejects concurrent key maintenance.

## Opt-in capped real-model smoke

The default remains the deterministic stub suite. `--real-model` instead runs
just two allowed turns and an unauthorized sender on the **same** disposable
Synapse/daemon/bridge fixture. It does not use production accounts, state,
configuration, credentials, or a second persistent daemon.

Supply an already metered, loopback OpenAI-compatible completion endpoint and
an exact model ID. Verify its current pricing before supplying conservative
USD-per-million input/output rate ceilings; unknown pricing is a stop, not a
reason to guess. The endpoint must report `usage.cost` as well as token usage.
No vendor API key is accepted by this harness (the relay uses a dummy bearer).

```bash
export MATRIX_E2E_MODEL_ENDPOINT=http://127.0.0.1:18081/v1/chat/completions
export MATRIX_E2E_MODEL=your-exact-model-id
export MATRIX_E2E_INPUT_RATE=0.15  # replace with verified conservative pricing
export MATRIX_E2E_OUTPUT_RATE=0.60
export MATRIX_E2E_EVIDENCE="$(mktemp -d)"
just e2e --real-model
cat "$MATRIX_E2E_EVIDENCE/result.json"
```

Hard bounds per opt-in invocation: six forwarded requests, 64 KiB per
forwarded request, 512 output tokens per request, 120s upstream socket timeout,
900s total fixture deadline, and at most USD 0.10 conservatively reserved.
The relay fsyncs a reservation before forwarding and halts on uncertain
responses, missing usage/cost, or a violated ceiling. ReAct iterations and
retries share the same six-call allowance. A ledger is never reused or reset;
use a fresh evidence directory for a new explicitly authorized invocation and
include failed invocations when totaling actual spend. Timeouts may leave
uncertain provider usage: report reserved spend, not zero cost. Pricing changes
or a provider violating its declared contract cannot be made into a billing
guarantee by a client-side cap.

The model is asked to call `matrix__send` once, then emit a distinguishable
terminal final. Both allowed turns must complete durably. Provider response
IDs must match the disposable `turn_transcript`; tool-call IDs must match
successful durable tool results. The room must contain exactly the two explicit
sends, **not** the later local finals. Between those turns the stranger asks
for a forbidden send; the completed second turn is the barrier, and any extra
model response, durable attempt, or room message fails the check. This covers
explicit-send final suppression, not ordinary-final auto-delivery, encryption,
scheduling, restart behavior, or production model reliability.

`result.json` contains these correlations, token usage, actual reported model
spend and worst-case reserved spend. `model.jsonl` is retained even on failure;
it contains only disposable response text/tool calls and usage, never credentials.
The workspace is otherwise self-cleaning unless `--keep` is supplied. The smoke
uses an empty disposable `HOME` to avoid host-global skills/configuration.
It requires the default HTTP sync transport; iroh is refused.

Offline checks never contact a model:

```bash
uv run --no-project --with cbor2 dev/matrix-e2e/test_real_model.py -v
```

A timeout or a model that ignores the requested send/final sequence is a failed
smoke, not a transport pass. Inspect retained evidence before requesting another
paid invocation; do not repeatedly retry a noncompliant model.
