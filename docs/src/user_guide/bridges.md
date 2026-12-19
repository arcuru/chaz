# Transport Bridges

A **bridge** connects chaz to a chat transport — Matrix or Discord — translating
messages between a transport's rooms/channels and chaz session databases.

Each bridge is a **standalone binary**: `chaz-matrix` and `chaz-discord` are
separate processes from the `chaz` daemon. They are transport I/O — they carry
messages in and replies out — and the configured executor runs the agents.
Like every Chaz process, a bridge connects to Eidetica through explicit
settings (see [Connection settings](#connection-settings)): as a **direct
owner** it is its own Eidetica peer with its own key and database, reaching the
executor's agent over eidetica sync; as a **service client** it shares the
Eidetica daemon's login with the executor and needs no sync setup of its own.

This page covers the architecture and the one-time setup/approval flow common to
both bridges. For transport-specific configuration see [Matrix Bot](matrix.md)
and [Discord Bot](discord.md).

## Which messages reach a session?

|                        | Matrix                                                                                                   | Discord                                                                                                |
| ---------------------- | -------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| Who can send live text | An MXID matching the login or top-level `allow_list` regex. If both settings are absent, nobody matches. | Non-bot members of `allowed_users` (numeric IDs); an empty list allows any non-bot sender.             |
| First ordinary text    | Send plain text in a direct chat, or use your client's mention picker in a group.                        | Send plain text in a DM **or a server channel**. No mention or prefix is required.                     |
| Other conversation     | With participation off, eligible unaddressed group text is context only in an attached session.          | An allowed user's channel text goes to the agent even when addressed to someone else.                  |
| Session selection      | The login and room ID select the session. Ordinary rooms support `!chaz detach` and `!chaz attach`.      | The login and channel ID select the session. A session switch in a client does not rebind the channel. |

`!chaz help` asks the bridge for commands; it does not test whether an agent can answer.
See [Matrix message handling](matrix.md#message-handling) and [Discord message
handling](discord.md#message-handling) to try a conversation.

## What an attached session publishes

The table describes Matrix's addressed-reply path. Discord still delivers ordinary
agent messages from the bound session, including replies to turns started elsewhere.
Matrix doesn't automatically post a TUI reply, but `!chaz print` can show that
conversation in the room. Use a separate, unattached session for private work on
either transport.

| Event                                                      | Shared-session behavior                                                                                  |
| ---------------------------------------------------------- | -------------------------------------------------------------------------------------------------------- |
| Addressed external message                                 | The attached adapter supplies source facts; core checks the binding and lets a `Message` wake the agent. |
| Unaddressed observation                                    | Recorded for later context; it does not start a turn.                                                    |
| Normal final for an external turn                          | If the adapter declares conversational replies, saved locally and queued to that same source.            |
| Normal final for a TUI, CLI, schedule, or local-agent turn | Saved in the session; not automatically posted to the Matrix room.                                       |
| `no_reply({})`                                             | Completes without a final or external post on a reply-capable attached session.                          |
| Explicit `matrix__send`                                    | Queues a deliberate addressed message; its later final does not post twice.                              |

One session has at most one external publishable `(transport, login, channel)`
attachment; local clients can still use it.
New bindings reject a second external channel instead of guessing where a reply
belongs, and ambiguous older sessions need an explicit detach or migration.
The shared session stores a versioned, transport-neutral `BridgeEvent` for
observations, outbound requests, and receipts.
A reader preserves unsupported future kinds with a warning but does not act
on them; existing Matrix-specific rows remain readable without a history
rewrite.
The bridge and the daemon must be upgraded together: an old binary cannot
safely reopen sessions containing the new kind.

Example: attach a Matrix room and ask a question there; the final posts to
that room, and the TUI shows both the local final and the delivery receipt.
Ask a second question from the TUI in the same session; its final is not automatically posted.
If the room is detached before a queued reply is sent, the bridge leaves it
pending rather than publishing it to a different room; reattach deliberately
and inspect the interrupted or undelivered work before retrying.

## Why bridges are separate processes

Earlier versions ran the Matrix bridge inside the `chaz` process and read its
credentials (`homeserver_url`, `username`, `password`) from the central config.
That coupling is gone. Now:

- **A login belongs to exactly one agent.** A bridge's job is to route one
  transport account's traffic to one owning agent's sessions.
- **Transport secrets stay out of the agent's config and DB.** Each bridge
  stores credentials in an encrypted settings database (`PasswordStore`),
  unlocked by a password held by that bridge process. A service-client bridge
  stores this encrypted DB on the shared Eidetica backend; a direct owner uses
  its own backend. The agent DB holds only a non-secret `LoginRef` pointer.
- **The daemon runs no transport.** It runs agents, the TUI, and the CLI.
  Bridges have their own restart lifecycle. Direct-owner bridges can run on a
  different host; service clients need access to the same Unix service.

The following diagram shows **direct-owner** bridges. Service clients instead
share the Eidetica daemon login and use its Unix socket, without tickets or
peer-to-peer sync. Both layouts keep transport processes separate from the
agent executor.

```mermaid
graph LR
    subgraph daemon["chaz daemon (own backend)"]
        A[agents + routines]
        AG[(agent DBs)]
    end
    subgraph mx["chaz-matrix (own backend)"]
        MB[Matrix client]
        MD[(bridge DB:<br/>encrypted creds)]
    end
    subgraph dc["chaz-discord (own backend)"]
        DB2[Discord client]
        DD[(bridge DB:<br/>encrypted creds)]
    end
    MB <-->|"eidetica sync (iroh)"| A
    DB2 <-->|"eidetica sync (iroh)"| A
    MB -.->|Matrix| Room[Matrix rooms]
    DB2 -.->|Discord| Chan[Discord channels]
```

In this direct-owner layout, three peers have separate backend files and sync
over iroh. Access to an agent DB is granted with a ticket (see below), as in
[Sharing & Sync](session_sharing.md). Service clients connect to one daemon
backend through Eidetica instead; they do not use this ticket flow.

## Connection settings

A bridge's config file carries the same `execution:` and `eidetica:` keys as
every other entry point ([Configuration](configuration.md#eidetica-connection-and-execution-role)).
The execution role is explicit: a bridge deployment is normally `client`, and
nothing about the binary forces or assumes that.

As its own Eidetica peer (the layout the setup below describes):

```yaml
execution: client
eidetica:
  connection: "sqlite:///var/lib/chaz-matrix/eidetica.db"
  login: { username: chaz-matrix, password: your-eidetica-password }
  sync:
    iroh: true # and/or http_listen for the loopback transport
```

An existing bridge store from an earlier release lives at
`<state_dir>/eidetica.db` under the login `chaz-matrix` / `chaz-discord`, so the
example above opens it unchanged. A direct owner must configure `sync:` — ticket
bootstrap and the executor's replies both travel over it. Nothing is created
implicitly: a new store is provisioned with the Eidetica CLI first, and a
missing `eidetica:` or `execution:` block stops the bridge with this exact
example for its own state directory.

Sharing the Eidetica daemon's login with the executor:

```yaml
execution: client
eidetica:
  connection: "unix:///run/eidetica/service.sock"
  login: { username: chaz, password: your-eidetica-password }
```

A service client holds the agent databases already, so the `ticket:` field on
its logins is an owner-only control and must be omitted; the bridge refuses to
start otherwise and names the owner-side command. It publishes a login pointer
without sync addresses, needs no approval, and monitors the connection the way
the daemon does: a transient Eidetica daemon restart tears the bridge's runtime
and transport connections down completely, then reconnects with bounded
backoff, re-logs in, reopens the databases, reinstalls its hooks, and
reconciles delivery progress. Matrix drains its room typing and approval
watchers, startup attachment work, and pending auto-joins before releasing the
SDK client's store lease; the replacement client never bypasses that lock.
Bad credentials or invalid configuration fail immediately.

For Matrix, an existing room is looked up only among the sessions exposed by
its owning Agent DB for that login. A session can use the same key as its owner,
but it cannot act as the owner. If startup reports `multiple hosted agent databases`
or missing owner metadata, check `/agent hosted` and the owning Agent DB ID
before retrying. Restarting does not move or merge sessions that were previously
created under the wrong database.

## Matrix service settings: initialize once, restart by ID

These commands apply only to Matrix bridges with a Unix Eidetica service
connection. Direct Matrix owners and Discord keep their existing setup flow.

| Command (after `chaz-matrix -c FILE`) | What it does                                                                                                                                                                           |
| ------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `settings init`                       | Adopt the unique existing settings DB for this label, or create one if none exists, and seed configured logins. Run before first start or after changing credentials or login filters. |
| `settings repair FULL_ID`             | Bind the verified original settings DB by its full Eidetica root ID. Does not create a DB or change keys or credentials.                                                               |
| No subcommand                         | Open the recorded settings DB and read credentials for the configured logins. Never searches by name or seeds credentials.                                                             |

The Eidetica account records one exact settings root per Matrix `label`.
The reference does not grant access: the account still needs its settings DB
key, and the target must have the right database name and bridge marker. The
settings DB's owner key is separate from the Matrix bridge identity key.
Normal startup also checks that the decrypted credentials match the config,
including the login identity and message filters, before starting any login.
It does not print credential differences.

Use **one designated initializer per service account and label**. Stop every
bridge using that pair before running init or repair. Don't overlap setup
commands on the same account, even across labels: the bridge identity key is
shared. Use different settings labels for Matrix and Discord on the same
account. If multiple Matrix runtime configs share a label, use one
initializer config with all their logins and the same unlock password. Don't put
`settings init` in `ExecStartPre`; ordinary restarts don't need it and may
overlap other ordinary restarts.

### Adopt or recover existing service settings

1. Stop the bridges for that account and label. Keep the same Eidetica
   service login, `label`, unlock password, and login credentials. A bridge
   upgraded from an older service-client version may report:

   ```text
   Matrix service settings for label "matrix" are not initialized; run `settings init` with the bridge stopped
   ```

2. Run `chaz-matrix -c /etc/chaz/matrix-bridge.yaml settings init`. If there
   is one valid legacy settings DB, init keeps its ID. On fresh storage it
   creates one only after checking all tracked databases. It prints
   `Matrix service settings initialized:` followed by the full ID and exits
   without logging into Matrix. Record that ID with the settings backup.
3. Start the bridges normally. If a reference is stale, invalid, or points
   at an inaccessible DB, neither startup nor init falls back to creating a
   replacement. Check the selected service account, restore access and keys
   from the original account backup if necessary, and retry after transient
   service errors. If the reference itself is wrong or discovery finds more
   than one match, verify the original ID from backup or administrative
   records and run `chaz-matrix -c /etc/chaz/matrix-bridge.yaml settings repair FULL_ID`
   before restarting. Don't pick a root by name alone. If credentials are
   missing or changed, rerun exclusive `settings init` with the original
   unlock password and the intended login config before starting the bridges.

## Fresh-state service rehearsal (no automatic migration)

1. Back up the old Chaz config and Eidetica/bridge state together; keep an
   untouched, **compatible** copy for rollback. An older binary may not safely
   reopen state written by the new version.
2. On disposable storage, stop all old direct owners. Provision the Eidetica
   daemon's store and login explicitly using Eidetica's CLI; start the service.
   Configure exactly one Chaz `execution: executor` process against its
   `unix://` endpoint, with the same login as the clients. Check its startup
   log and ensure no second executor is running for those sessions. Start it
   before the clients: it initializes the login's
   [bookkeeping roots](configuration.md#bookkeeping-roots), which clients only open.
3. Configure CLI/TUI and each Matrix/Discord bridge with `execution: client`,
   the same service endpoint and login, and **no** `eidetica.sync` or login
   `ticket`. Provision Matrix service settings with `settings init` before
   starting the bridge, as described above. Old direct-owner
   bridge databases, identities, delivery progress and channel bindings are
   **not** imported into this layout. Reattach channels and verify an inbound
   ordinary final, terminal `no_reply({})`, and one explicit `matrix__send` on a disposable Matrix room before any live cutover.
4. Test a client and bridge restart while the executor stays up, then an
   executor restart. Check committed replies arrive and already acknowledged
   chunks do not resend. Roll back by stopping the new processes and restoring
   the preserved compatible copy with its old config and binaries, not by
   pointing an old binary at the newly written store.

This is a rehearsal, not a data move or production cutover. Service selection
never searches for or silently shadows old direct-owner state. Delivery remains
at-least-once across the transport-acknowledgement window (see
[Delivery guarantees](#delivery-guarantees)).

## The bridge config file

A bridge reads its own YAML file — `chaz-matrix` defaults to
`$XDG_CONFIG_HOME/chaz/matrix-bridge.yaml`, `chaz-discord` to
`discord-bridge.yaml` — or pass `--config <path>`. The same file carries two
kinds of keys, parsed independently:

- **chaz runtime keys** the bridge's embedded server needs: `execution:`,
  `eidetica:`, and optional settings such as `backends:`, `security:` and
  `state_dir:` (see [Configuration](configuration.md)). Do not define agents
  here: `logins[].agent` names an existing hosted agent.
- **bridge-only keys**: `unlock_password:`, an optional `label:`, and a
  `logins:` list.

Each entry in `logins:` ties one transport account to one agent. For example:

```yaml
# bridge-only keys
unlock_password: ${CHAZ_BRIDGE_UNLOCK} # unlocks the encrypted credential store
label: matrix # names the bridge's settings DB (default per transport)

logins:
  - agent: chaz # the owning agent (its DB receives the LoginRef pointer)
    ticket: "eidetica:?db=...&pr=..." # direct owners only: access ticket for that agent's DB (see Setup)
    type: matrix
    homeserver_url: https://matrix.example
    username: "@chaz:example"
    password: ${MATRIX_PASSWORD}
    allow_list: "^@you:example$"

# chaz runtime keys the embedded server needs
state_dir: /var/lib/chaz-matrix
execution: client
eidetica:
  connection: "sqlite:///var/lib/chaz-matrix/eidetica.db"
  login: { username: chaz-matrix, password: your-eidetica-password }
  sync: { iroh: true }
```

Secret fields (`unlock_password`, the Matrix `password`, the Discord
`bot_token`) accept `${ENV}` references and are resolved at startup, so the file
itself never has to hold a plaintext secret. The resolved credentials are sealed
into the bridge's encrypted settings DB on first run and re-sealed (idempotently)
on every boot, so editing the config and restarting is how you rotate them.

## Literal secrets and file permissions

| Config diagnostic                                                    | Behavior                                                                                                 |
| -------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------- |
| Literal `unlock_password`, Matrix `password`, or Discord `bot_token` | On Unix, warn once at bridge startup if the source file has any group/other read, write, or execute bit. |
| `${ENV}` or `$ENV` reference; absent/empty credential                | Does not trigger the literal-secret warning.                                                             |
| Symlink config                                                       | Check the target file's mode; log the supplied config path and octal mode.                               |

The encrypted credential database does not protect secrets written literally
in the YAML beside it.
This warning is a reminder, not an access gate: the bridge never changes the
file's permissions or refuses startup because of its mode.
It logs no secret values or resolved environment contents, and credential
resolution/reseeding does not repeat the warning.
There is no Unix-mode check on other platforms or when metadata is unavailable.
The diagnostic covers bridge-only secret fields, not every runtime key in the
same file; a silent startup is not a complete security audit.

For example, recover from a broadly accessible config:

1. Start `chaz-matrix --config /etc/chaz/matrix-bridge.yaml` with a literal
   password in a file of mode `0644`.
   Startup emits one diagnostic even if several bridge fields are literal
   (timestamp and log target omitted here):

   ```text
   WARN Bridge config contains literal secrets and permits group/other access config=/etc/chaz/matrix-bridge.yaml mode=0644
   ```

   Startup continues normally; ordinary connection or credential errors can
   still fail it.

2. Stop the bridge and either restrict the source file yourself
   (`chmod 600 /etc/chaz/matrix-bridge.yaml`) or replace the literals with
   `${ENV}` references and supply those variables in the bridge's environment.
   For a symlink, restrict the target file, not the link's mode.
3. Restart with the same command.
   A `0600` literal config or `0644` config containing only env references
   emits no literal-secret permission warning.
   Keep the environment's secret source protected too.

## Setup

This is the flow for a bridge running as its own Eidetica peer. A service
client sharing the daemon's login skips it entirely: it holds the agent DB
through that login, so there is no ticket, no key to invite, and no approval.

A direct-owner bridge needs **Write** access to each agent DB it serves, and the
daemon must approve that access once. It uses that access sparingly: its login pointer still
travels as metadata on the access request and is registered by the daemon at
approval, so you see the claim in `/sharing requests` before granting it. The
write authority is for **session exposure** — every new channel adds an entry to
the agent DB's session registry, and that happens per channel, long after the
one-time login handshake. (Write on the _session_ DBs, where it proxies messages,
is separate and granted by attachment.) The flow mirrors [`/agent import`](session_sharing.md#request-flow-default):

1. **On the daemon**, share the agent the bridge will serve and copy the ticket:

   ```text
   /agent share chaz
   # eidetica:?db=<agent_db_id>&pr=iroh:<addr>
   ```

2. **Write the bridge config** (see above and the per-transport pages). Put the
   ticket from step 1 in the login's `ticket:` field, and set the credential and
   `unlock_password` env vars.

3. **Start the executor** (`chaz daemon`) and leave it running — the bridge can only
   bootstrap access against a reachable daemon.

4. **Start the bridge:**

   ```bash
   chaz-matrix --config /etc/chaz/matrix-bridge.yaml     # or chaz-discord
   ```

   On first run the bridge generates its own key, seeds its encrypted credential
   store, and requests Write on each agent DB via the ticket, attaching the
   login's pointer to the request. If the daemon hasn't yet authorized the
   bridge's key, the request is **queued** and that login is skipped with a log
   line like:

   ```text
   WARN login="@chaz:example" Access pending owner approval (...); skipping.
        Approve with /sharing approve on the daemon, then restart.
   ```

5. **Approve on the daemon:**

   ```text
   /sharing requests
   #   [1] SHA256:<fingerprint of the bridge's key>
   #        wants write(10) on agent 'chaz'
   #        request <id>, claimed time <ts>
   #        claimed by the requester — unverified:
   #          kind:        matrix
   #          identifier:  @chaz:example
   #          bridge DB:   <bridge settings DB id>
   /sharing approve <id>
   ```

   **Read the fingerprint, not the claim.** The `SHA256:` fingerprint is a digest
   of the key that signed the request, and it is the only part the requester
   cannot choose — compare it against the key the bridge logs on startup (or the
   one you preseeded). Everything under `claimed` comes from the requester: it is
   escaped, length-capped and stripped of control and bidi characters before it is
   printed, so what you read cannot repaint the prompt, but it is still only a
   claim. If approving would replace a login pointer already registered under that
   identifier, the entry says so and shows `old:` and `new:` side by side —
   approving is what performs the replacement.

6. **Restart the bridge.** Now the request resolves immediately: the bridge
   registers its `LoginRef` pointer in the agent DB, reads its credentials, and
   connects to the transport.

> **Skip the approval step:** if you preseed the bridge's key on the daemon ahead
> of time with `/agent invite chaz <bridge_pubkey> write`, the bridge's first run
> is approved instantly — no queue, no restart. The bridge logs its key on
> startup. See [the preseed flow](session_sharing.md#preseed-flow-still-supported).

## Login claim formats and upgrade order

The login pointer a bridge attaches to its access request (the `claimed` block
in step 5) is stored under one metadata key, `chaz_login_ref`, in one of two
formats:

| Format           | Written by           | Read by                           |
| ---------------- | -------------------- | --------------------------------- |
| Legacy JSON text | Every current bridge | Every Chaz release                |
| Native v1 claim  | No bridge yet        | This release onward (dual reader) |

Bridges still write the legacy format. The native claim is a versioned Eidetica
document; this release only teaches approvers to read it, so a later release can
switch bridges to it without leaving any approver behind.

The order matters because the claim is display-only. It never decides whether a
request is granted, and an approver that cannot read it still approves or rejects
the request normally. What it loses is the information: an older daemon shown a
native-only request prints no `claimed` block, gives no replacement warning, and
registers no login pointer on approval. Nothing fails, so nothing warns you.

**Before any bridge writes native claims**, every peer that runs `/sharing
requests` or `/sharing approve` for an agent a bridge serves must run a release
with the dual reader — including whichever binary you would roll back to. Rolling
back further than that is safe only while bridges still write legacy claims.

Upgrading changes no stored data. A request already pending keeps the claim it
was filed with; it is not rewritten, and you approve or reject it exactly as
before. A claim that is malformed, or carries a version this release does not
know, is shown as no claim and logged as `Ignoring unreadable bridge login claim`;
it is never read as a different format.

**Recovering a request approved without its claim**: the access grant stands, but
no login pointer was registered. Check the fingerprint you approved against the
bridge's startup log as usual, then restart the bridge: holding Write, it
registers its own pointer on the next run. If you did not mean to grant the key,
revoke it with `/agent revoke-peer <agent> <pubkey>` as for any other grant.

Once approved and connected, operation is transparent: inbound messages are
written into the per-channel session DBs (which sync to the daemon), the daemon's
agents respond, and the replies sync back for the bridge to deliver. Day-to-day
commands (`!chaz …`) are documented on the per-transport pages.

## Delivery guarantees

Replies are delivered **at least once**, never exactly once. The bridge keeps
delivery progress for every channel it serves — per transport, login, channel,
and session — in its peer-local state, and records a chunk as delivered only
after the transport acknowledged it. A bridge that restarts, or reconnects to
the Eidetica daemon, resumes from that record: a reply the executor committed
while the bridge was down goes out on startup, a long reply interrupted between
chunks resumes at the failed chunk, and nothing already acknowledged is sent
again. Two bridges sharing one Eidetica login keep separate progress. A failed
send is retried with bounded backoff (one second doubling to a minute) without
waiting for new activity in the session.

On the first start after upgrading a channel that has no delivery-progress
record yet, existing agent messages can be repeated. The bridge treats them as
unacknowledged rather than risk dropping a reply committed during the upgrade.

The one window that can repeat a message is a crash between the transport
accepting a chunk and the bridge recording it. Each chunk carries a stable
idempotency key — a Matrix transaction ID, an enforced Discord nonce — so the
transport collapses a repeat it still remembers; a repeat outside that window
appears twice in the room. Delivery to the room is not tied to the TUI's own
history view, which reads the session directly.

The bridge runs no agent of its own — it only carries messages. The daemon
discovers each channel's session (the bridge marks it _exposed_ in the agent DB's
synced session registry), runs the agent, and writes the reply back. Each hosted
Agent DB has its own watch. If one bridge peer is unreachable, the daemon retries
its missing sessions in the background without holding up registration of
sessions that are already local. For the discovery, delivery, and approval
protocols, see
[Dumb Transport Bridges](../design/transport_bridges.md).

## Approving tools from a room

When an agent wants to run a tool that requires approval (see
[Security → Tool Approval](security.md#tool-approval)), the daemon posts a prompt
into the room/channel the turn came from:

```text
🔒 Tool approval required
Tool: shell
Risk: High
Args: rm -rf ./build
React: ✅ approve · ❌ deny · ⏭ approve all
Or reply: !chaz approve / !chaz deny
```

**React** ✅ / ❌ / ⏭ on the prompt (Discord seeds the reactions for you; on
Matrix add them yourself), or reply `!chaz approve` / `!chaz deny` to resolve the
oldest pending prompt in that room. The decision travels back to the daemon over
the synced session DB and the turn continues.

This is **fail-closed**: if no decision reaches the executor before
`approvals.timeout` (default 300 seconds), the request times out without approval — a
bridge-exposed session
never runs an approval-required tool unsupervised. Which tools ask in the first
place is set by `auto_approved_tools` / `tool_policies.*.approval` on the daemon.

## Running as a service

Bridges are long-lived and operator-supervised — run them under `systemd` (or
your supervisor of choice), not from the daemon. A minimal unit:

```ini
[Service]
ExecStart=/usr/local/bin/chaz-matrix --config /etc/chaz/matrix-bridge.yaml
Environment=CHAZ_BRIDGE_UNLOCK=...
Environment=MATRIX_PASSWORD=...
Restart=on-failure
```

Prefer `systemd` credentials / an `EnvironmentFile` over inline `Environment=`
for the secrets. Matrix service clients read their provisioned settings on
restart. Direct owners and Discord still reseed from config on startup.

## How credentials are stored

The bridge's settings database is an eidetica `PasswordStore<DocStore>` —
encrypted at rest and on the wire. Only ciphertext ever syncs; the
`unlock_password` comes from the bridge's config or environment and never enters
any synced database. A wrong password makes the store refuse to open (reads error rather
than leaking plaintext), and losing it makes the stored credentials
unrecoverable. The daemon never holds the unlock password
and never reads this database; it only ever sees the non-secret `LoginRef`
pointer.

## Troubleshooting

**The bridge logs "Access pending owner approval" and exits / skips a login.**
Expected on first run before approval. Run `/sharing requests` then
`/sharing approve <id>` on the daemon, then restart the bridge. See Setup step 5.
To avoid the round-trip entirely, preseed with `/agent invite`.

**`/sharing requests` shows a bridge request with no `claimed` block.** The
request carries no login claim this daemon can read: an older bridge sent none,
or the claim is malformed or in a format this release does not know (the daemon
logs `Ignoring unreadable bridge login claim`). Approval still works from the
fingerprint alone; see [Login claim formats](#login-claim-formats-and-upgrade-order)
for the upgrade order and recovery.

**"no Matrix/Discord logins are ready."** Every configured login is still
pending approval (or none are configured). Approve them on the daemon and
restart.

**The bridge can't reach the daemon.** Bootstrap and sync need network
reachability between the two peers. With the iroh transport this works across
NATs, but both must be online; check the daemon's startup log for its sync
address. The `eidetica.sync.http_listen` bind is for environments where iroh
can't connect.

**The bridge exits naming `execution` and `eidetica`.** The connector settings
are required; the message carries the exact block for this bridge's existing
store. See [Connection settings](#connection-settings).

**A service-client bridge exits over `ticket`.** Tickets are owner-only. Remove
the field from that login; the shared login already holds the agent DB.

**Credential reads fail after a restart.** The `unlock_password` changed or isn't
set in the environment. It must match what the store was first sealed with.
For a Matrix service client, recover the original password or a compatible
settings backup; init and repair do not reset encryption. Don't delete the
referenced DB to try to force reseeding. For a direct owner or Discord, if the
password is truly lost, recreate the settings DB from config.

**A new room's session hasn't reached the daemon yet.** Look for `Retrying
exposed-session acquisition later` in daemon debug logs. If the peer comes back,
the next retry can adopt the session without another message or a daemon restart.
`Session acquisition denied` is different: check agent access rather than waiting
for another retry.

**Replies don't appear in the room/channel even though the agent ran.** The
session DB has to sync from the daemon back to the bridge. Confirm both peers are
syncing (see [Sharing & Sync → Troubleshooting](session_sharing.md#troubleshooting)).

**Sync is refused with "key … is not authorized to read …".** A bridge reaches
its agent DB with its own named key, but eidetica's background sync engine signs
every request with the _instance device key_ instead — which the owner never
authorized. chaz works around this with a reconciler that re-syncs each tracked
database under the key actually recorded for it, so the round-trip completes on
the next tick rather than immediately. The interval defaults to 5 seconds;
`CHAZ_KEYED_SYNC_INTERVAL_SECS` overrides it, and `0` turns the reconciler off.
Seeing this message in the log is therefore expected and harmless as long as
messages do arrive a few seconds later. If they never arrive, the reconciler is
not running or the peer relationship is missing — check for the
`Keyed sync reconciler started` line at startup.

## See also

- [Dumb Transport Bridges](../design/transport_bridges.md) — the internal
  architecture: how the daemon runs exposed sessions and the approval protocol
- [Matrix Bot](matrix.md) — Matrix-specific config, commands, behavior
- [Discord Bot](discord.md) — Discord-specific config and portal setup
- [Sharing & Sync](session_sharing.md) — tickets, `/agent share`, the
  `/sharing` approval queue
- [Agents](agents.md) — agents, hosting, and the home-peer execution gate
