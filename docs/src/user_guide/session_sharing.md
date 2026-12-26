# Sharing & Sync

Chaz instances can share sessions, agents, and memory banks over the network using [eidetica's sync protocol](https://github.com/arcuru/eidetica). Use cases include viewing a remote agent's conversation from a local TUI, multiple instances collaborating on the same session, sharing a curated knowledge base across deployments, and inviting a co-owner to an agent.

## How It Works

Each chaz instance starts an HTTP sync server automatically at startup. The server address is logged:

```text
INFO Eidetica sync listening on 127.0.0.1:12345
```

Shared databases are advertised via **database tickets** -- URLs that encode the database ID and the source peer's network address. Eidetica handles the sync protocol, entry replication, conflict resolution, and (for sessions) bidirectional propagation. A `/share` command flips eidetica's per-DB `sync_enabled` flag for the current peer so it actually serves the DB to ticket holders, then prints the ticket; an `/import` or `/sync` command on the receiver does the inverse.

```mermaid
graph LR
    A[Instance A<br/>Source peer] -->|"/share, /agent share, /memory share"| T["eidetica:?db=...&pr=http:..."]
    T -->|"/sync, /agent import, /memory import"| B[Instance B<br/>Receiver peer]
    A <-->|eidetica sync| B
```

Three things sync as separate database kinds, each with its own commands:

| Kind         | Source command        | Receiver command       | What syncs                              |
| ------------ | --------------------- | ---------------------- | --------------------------------------- |
| Session      | `/share`              | `/sync <ticket>`       | Conversation entries + session metadata |
| Living Agent | `/agent share <ref>`  | `/agent import <tkt>`  | Agent config + per-agent memory         |
| Memory Bank  | `/memory share <ref>` | `/memory import <tkt>` | Bank contents + grants                  |

Tickets and the on-the-wire protocol are identical across kinds; the source and receiver commands diverge because each kind has different post-import bookkeeping (registering with the local hosted index, etc.).

## Sharing a Session

On the instance that has the session:

```text
/share
```

Output:

```text
Share this ticket to sync the current session:

eidetica:?db=<database_id>&pr=http:192.168.1.10:12345
```

Paste the ticket on the receiving instance:

```text
/sync eidetica:?db=<database_id>&pr=http:192.168.1.10:12345
```

After syncing, the session appears in the session list. Use `/sessions` to find and open it.

An addressed Matrix input can include [counts of reactions on a prior reply](matrix.md#reply-reactions-on-the-next-turn).
Anyone who can read the session database can read those accepted counts and reply references,
even without Matrix membership. The bridge does not share reactor identities,
and a later Matrix redaction cannot remove an already accepted snapshot.

## Sharing an Agent or Memory Bank

There are two paths to give another peer access to an agent or memory bank: a **request flow** (the receiver asks; the owner approves) and a **preseed flow** (the owner authorizes the receiver's pubkey out-of-band first). The request flow is the new default — fewer steps and read-only sharing works.

### Request flow (default)

```text
# On Source (peer A): generate the share ticket
/agent share my-agent
# Output: eidetica:?db=<agent_db_id>&pr=http:...

# On Receiver (peer B): request access using the ticket
/agent import eidetica:?db=<agent_db_id>&pr=http:... write
# Output: Bootstrap request <id> pending the owner's approval.
#         Re-run `/agent import <ticket>` after they run `/sharing approve <id>`.

# On Source (peer A): see and approve the request
/sharing requests
# Output: Pending bootstrap requests (1):
#         Each entry opens with the SHA256 fingerprint of the requesting key; everything
#         under 'claimed' is supplied by the requester.
#           [1] SHA256:<fingerprint of the requesting key>
#                wants write(10) on agent 'my-agent'
#                request <id>, claimed time <ts>
/sharing approve <id>

# On Receiver: re-run the import — now it succeeds
/agent import eidetica:?db=<agent_db_id>&pr=http:... write
# Output: Imported agent 'my-agent' (DB ...). Attach with /agent add my-agent.
```

The trailing `[admin|write|read]` token on `/agent import` (and `/memory import`) controls the permission the requester asks for. Default: `write`. `read` works for spectators; `admin` for co-owners.

### Preseed flow (still supported)

If the source peer authorizes the receiver's pubkey ahead of time via `/agent invite`, the receiver's `/agent import` succeeds immediately — eidetica's handler returns the existing-key fast path without queueing a request.

```text
# On Receiver: copy your default pubkey
/pubkey
# Output: ed25519:abc123...

# On Source: preseed
/agent invite my-agent ed25519:abc123... write
/agent share my-agent

# On Receiver: import — no approval needed
/agent import <ticket>
```

This is the right shape when the two peers can communicate out-of-band before the import (e.g. you control both, or you've exchanged pubkeys via Matrix). When they can't, use the request flow.

### Memory banks and sessions

Memory banks use the same `/memory share` + `/memory import [perm]` shape. Sessions use `/share` + `/sync <ticket>` — sessions don't have a permission flag because session sharing today implies write access.

The `/sharing` command surface is unified across kinds. Bare `/sharing` (or `/sharing status`) lists every database this peer is currently sharing, grouped by kind with DB root IDs. `/sharing requests`, `/sharing approve <id>`, `/sharing reject <id>` operate on the single eidetica request queue regardless of whether the request is for an agent, bank, or session DB. The list output names the resource when the target DB is hosted on this peer.

To stop sharing a database — without revoking keys already held by peers who imported it — use `/unshare` for the current session, `/agent unshare <ref>` for an agent, `/memory unshare <bank>` for a memory bank, or `/skills unshare <bank>` for a skill bank.

### Service clients and sharing preferences

All four `unshare` commands work through a service connection (`unix://`). They commit the logged-in user's persisted sync preference on the connected Eidetica instance; the daemon reconciles that preference into its effective sync state. If another user on that instance still enables sharing for the same database, the daemon continues sharing it. Unsharing does not delete the database, detach it, or revoke keys.

Ticket creation (`share`), ticket import (including `attach <ticket>`), bootstrap approval queues, and `/sharing status` still require the Eidetica owner. Attaching an already-hosted bank by name or DB ID does not import a ticket and works from a client.

For example, from a client connected to the daemon hosting memory bank `facts` and skill bank `ops`, with the memory and skills extensions active in the session:

1. Disable the preferences from the client:

   ```text
   > /memory unshare facts
   Sync disabled for memory bank 'facts' — it is no longer shared.
   > /skills unshare ops
   Sync disabled for skill bank 'ops' — it is no longer shared.
   ```

   Repeating either command is safe. The success confirms the preference write; it does not override other users' preferences.

2. Trying to share again from the client fails before changing the preference:

   ```text
   > /memory share facts
   This command controls daemon-owned Eidetica sync. Run it on the Eidetica owner to create the memory bank ticket; this service client made no changes.
   ```

3. To resume sharing, run `/memory share facts` or `/skills share ops` on the Eidetica owner with a listening sync transport, then use the returned ticket on the receiving peer.

### After approval

Eidetica doesn't push approved requests back to the requester — the request_id lives on the **source** peer's `_sync` DB only. So after `/sharing approve <id>` the receiver has to re-run their original import command. Re-runs are cheap: tickets just carry the DB id and the source peer's sync addresses.

## Example: Co-owning an Agent Across Two Peers

A walkthrough of the full co-ownership lifecycle — invite, share, attach, observe the home-peer gate firing, hand off execution, recover from an offline home. Two TUIs against separate state dirs. The home-peer reference is in [Agents → Execution ownership](./agents.md#execution-ownership-home-peer).

### Setup

Two state dirs, two configs:

```bash
# Peer A
chaz --config ~/peer-a.yaml

# Peer B (separate terminal, separate state_dir in its config)
chaz --config ~/peer-b.yaml
```

### 1. Create and share the agent (Peer A)

```text
> /agent new alpha model=opus
Created agent 'alpha' …

> /agent home-status alpha
agent: alpha (db_id: sha256:abc…)
  agent-level home: ed25519:PK_A_alpha… ← (me)
  sessions (0):
```

`alpha` is solo. The agent-level home is Peer A automatically (the creator).

### 2. Invite Peer B

```text
# On Peer B:
> /pubkey
ed25519:PK_B_default…

# On Peer A:
> /agent invite alpha ed25519:PK_B_default… admin
Invited ed25519:PK_B_default… as Admin on agent 'alpha' …

> /agent share alpha
eidetica:?db=sha256:abc…&pr=…

# On Peer B:
> /agent import <ticket>
Imported agent 'alpha' (DB sha256:abc…). Attach with /agent add alpha.
```

Now `alpha` is co-owned: both peers hold an authorized key.

### 3. Attach to a shared session

Create a session, share it, attach `alpha` on both sides:

```text
# On Peer A:
> /new          # or just send a message in the current session
> /agent add alpha
Attached agent 'alpha' to this session.

> /share
eidetica:?db=sha256:def…&pr=…

# On Peer B:
> /sync eidetica:?db=sha256:def…&pr=…
> /sessions             # select the synced session
> /agent add alpha
```

Verify state from either side:

```text
> /agent home-status alpha
agent: alpha (db_id: sha256:abc…)
  agent-level home: ed25519:PK_A_alpha… ← (me)        # on Peer A — Peer B sees no ← (me) here
  sessions (1):
    sha256:def…  this room      ed25519:PK_A_alpha…   # ← (me) on A, plain on B
```

`alpha`'s per-session home is **Peer A** — the peer that attached first wins. Peer B is a keyholder but not the home.

### 4. Watch the gate work

Send a human message in the shared session.

- **Peer A** runs `alpha`'s turn and writes the response.
- **Peer B**'s log shows `Not home peer for this session/agent; skipping turn` and writes nothing.

Single agent response. No fork. This is the whole point.

### 5. Hand off execution to Peer B

```text
# On Peer B:
> /agent rehost alpha
Set session-level home_pubkey for agent 'alpha' to ed25519:PK_B_alpha…
```

After eidetica syncs the meta write back to A, the next human message is run by Peer B. Confirm with `/agent home-status alpha` from either side — the session row now shows `PK_B_alpha`.

### 6. Recover from an offline home

Stop Peer B. From Peer A, send three messages in the shared session. After the third, the chaz log on Peer A shows (structured fields `session_db_id`, `agent`, `skipped_wakes` accompany the message):

```text
WARN session_db_id="sha256:def…" agent="alpha" skipped_wakes=3
     Home peer has missed 3 consecutive wakes for this session/agent.
     If this is a stuck home, run `/agent rehost alpha` from a surviving peer to take over.
```

Take over:

```text
# On Peer A:
> /agent home-status alpha    # confirm what's silent
> /agent rehost alpha
```

The next message wakes Peer A. When Peer B comes back online, its gate sees `home_pubkey = PK_A_alpha` and silently skips that session until you hand it back.

### 7. Revoke with awareness

If you ever revoke a co-owner whose key is still the home for one or more sessions, the success message names what needs rehosting:

```text
> /agent revoke-peer alpha ed25519:PK_B_alpha…
Revoked ed25519:PK_B_alpha… from agent 'alpha'. They retain read access to history but cannot write.

WARNING: revoked key was the home peer for 1 session(s): sha256:def…. Their next turn will be silent until you run `/agent rehost alpha` from a surviving peer.
```

Revoke doesn't block on this — but the warning surfaces what's about to go silent so you can act before users notice.

## Example: Watching a Matrix Bot's Session

1. Start with an existing [shared-service deployment](bridges.md#connection-settings)
   and a Matrix room (or thread) already bound to the session you want to watch.
   Have the full session DB ID from that binding. If you need to confirm it,
   use `!chaz info` only in the known bound room or thread and compare the
   `Session:` line. Don't probe an unknown room with `!chaz info`: in an
   ordinary unbound room it can create a session.
2. If the processes aren't already running, start them separately, daemon
   first. The Chaz daemon runs the agent (`execution: executor`); the bridge
   handles Matrix I/O (`execution: client`). Both use the same Eidetica service
   login. See [Matrix setup](matrix.md#setup) for the bridge config.

   ```bash
   chaz --config /etc/chaz/config.yaml daemon
   ```

   ```bash
   chaz-matrix --config /etc/chaz/matrix-bridge.yaml
   ```

3. On the same host, start the TUI with `execution: client` and the same
   `unix://` endpoint and Eidetica login as the daemon. Use a [service client
   config](configuration.md#eidetica-connection-and-execution-role), not a
   second direct connection to the store.

   ```bash
   chaz --config ~/chaz-watch.yaml
   ```

4. In the [session hub](tui.md#session-hub), select the existing session and
   press `Enter`. If you already have a conversation open, you can also type
   `/join <session-db-id>` there. Use the full value after `Session:`, not the
   Matrix room ID (`!…:example.org`). In the opened tab, run `/info` and confirm
   its `Session:` line matches. You can now watch the transcript without
   sending a message.
5. If the session is missing, opening it reports `Failed to switch session: …`,
   or `/info` shows a different ID, return to the hub and check the service
   endpoint, Eidetica login, and original binding. Retry only with a verified
   ID. Don't use **New session**, launch with `--session`, rebind the room, or
   send a test message to find the target.

The TUI above reads the same account's existing session; it needs no ticket.
A separate Eidetica peer instead follows [Sharing a Session](#sharing-a-session):
create the ticket on the Eidetica owner and, if bootstrap is pending, have the
owner [approve the request](#after-approval) before the receiving peer retries.
A service client cannot create or import tickets or approve bootstrap requests.

## Requirements

- The peers must be able to reach each other over a configured sync transport. See [listener troubleshooting](#troubleshooting) for where to configure it.
- For HTTP, the listening address must be reachable from the other peer (check the owner's bind address and firewall).
- The peers use separate Eidetica stores.
- Sharing a database flips its `sync_enabled` flag on the source peer; this persists across restarts. To stop sharing a DB, use `/unshare` (session), `/agent unshare <ref>`, or `/memory unshare <bank>`.

## Ticket Format

Tickets use a magnet-style URI format:

```text
eidetica:?db=<database_id>&pr=<transport>:<address>
```

Multiple peer addresses can be included (the receiver tries them concurrently and succeeds on the first):

```text
eidetica:?db=<id>&pr=http:192.168.1.10:8080&pr=http:10.0.0.1:8080
```

See the [eidetica documentation](https://github.com/arcuru/eidetica) for details on the sync protocol, transport types, and ticket format.

## Troubleshooting

**No sync listener is available.**
For a direct owner, use the [nested `eidetica.sync` example](configuration.md#eidetica-connection-and-execution-role).
With a `unix://` service connection, omit `eidetica.sync` in Chaz and configure
transports on the Eidetica daemon instead. See
[bridge connection settings](bridges.md#connection-settings) for both layouts.

**The receiver synced but new messages from the source don't appear.**
This was a real bug fixed in 2026-04 — `/share`/`/agent share`/`/memory share` were generating valid-looking tickets but the source peer wasn't actually advertising the DB. If you see this on a build older than the Database Layout Refactor Stage 1 fix, upgrade. On current builds, also check that:

- Both peers are on the same eidetica protocol version (chaz pins eidetica to a specific revision; mismatched peers won't handshake).
- The source peer's sync server log shows incoming connections from the receiver's address.

**A co-owner's edits to a synced session don't trigger an agent run on the host.**
A synced message that changes the verified snapshot wakes the host's agent just like a local message. If it doesn't, check the two sync items above and confirm the host has the session registered (`!chaz attach <name-or-id>` in the target room, or a TUI tab open on it). A session that synced into the peer but was never attached has no callback installed on it.

Note that only `Verified` writes fire callbacks. Entries arrive from sync as `Unverified` and fire on promotion — so if the host holds no key that can validate the co-owner's entries, they land in the database without ever waking anything.

**`/agent import` reports `Bootstrap request <id> pending` instead of importing.**
Expected when the receiver's pubkey isn't preseeded. The owner needs to run `/sharing requests` to see the queue, then `/sharing approve <id>` to grant the requested permission. After approval, the receiver re-runs `/agent import <ticket>` and the import completes. See "Request flow" above.

**`/sharing approve` errors with "this peer holds no key for DB ... — only an admin on that DB can approve".**
You ran `/sharing approve` on a peer that doesn't own the target DB. Only the original creator (Admin(0)) or a co-admin (Admin(1)) can approve. Run it on the peer that hosts the agent/bank/session.

**Tickets stop working after a restart.**
HTTP tickets carry the listener address. If that address changed, create a new
ticket on the owner. Use a stable address to avoid this on future restarts.
When Iroh is enabled, its persisted peer identity is stable across restarts.

## Limitations

- No authentication on the sync connection beyond the ticket capability and per-DB auth keys (any peer with the ticket can reach the source's sync server; whether they can read/write a specific DB is gated by eidetica's `AuthSettings`).
- Registry index entries (Matrix channel bindings, name index) are local to each peer — only the database contents (entries + meta) sync.
- To make a synced session reachable from a specific Matrix room on the receiver, run `!chaz attach <name-or-id>` in that room after syncing.
