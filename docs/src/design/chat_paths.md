# Two answers in one chat

**Design for the implementation stack.** Keep two ways to continue after an earlier reply. Use `/branch` to ask a different question **in this chat**. Keep [#271’s proposed `/fork`](https://github.com/arcuru/chaz/pull/271) for **a new chat seeded with quoted dialogue**. Neither depends on the other. The [TUI picker](../user_guide/tui.md#choose-a-reply-with-branch) can inspect existing path-format data; the send flow below is exercised only with a disposable writer.

In `outing`, you asked how to reach the park. The Agent said “Take the bus or walk” (A). You asked when the bus leaves; it checked the timetable and said “At ten” (B). Now you want walking directions. Where should the answer live?

```mermaid
flowchart TB
    subgraph original["Original Session: outing"]
        A["A · Take the bus or walk"] --> B["B · Bus leaves at ten"]
        A -->|"/branch: reply after A"| C["C · Take the cedar trail"]
    end
    subgraph child["New Session: separate hub entry"]
        Q["Quotation through A"] --> D["Ask about the walk here"]
    end
    A -.->|"/fork: quote through A"| Q
```

The solid lines connect turns within a chat. The dotted line copies visible dialogue, not the original turns or their tool results. With `/branch`, reopen `outing` for **either** route; with `/fork`, open the **child** for the walking directions. In both cases the original timetable stays put.

## Four trips from the keyboard

These comparisons use the built-in commands in [Pi 1.5.2](https://github.com/earendil-works/pi/blob/v1.5.2/packages/coding-agent/docs/sessions.md), with saved sessions and no extension overrides. Its [fork implementation](https://github.com/earendil-works/pi/blob/v1.5.2/packages/coding-agent/src/core/agent-session-runtime.ts) distinguishes copying **before** an entry from copying **through** it. Chaz needn't offer four slash commands.

**Resume: “I just want my chat back.”** Quit after B. In Pi, `pi --resume` (or `/resume` while running) lets you select `outing`; `pi --continue` selects the most recent session for this directory. It opens the same file and ID. The conversation and the next model input follow the active path, subject to compaction; a new question extends it. Reopening reconstructs the leaf from the last stored entry, so don't rely on a navigation-only move surviving exit: use `/tree` to find a different tip. In Chaz today, open `outing` in the [session hub](../user_guide/tui.md#session-hub), or use `/join outing` in the TUI. You see its transcript; the new turn in the same Session uses its effective, budgeted history. Close the tab or restart and select the same DB again. Keep those entry points; don't add `/resume` just to open a Session.

**Tree: “Try walking; keep the bus answer here too.”** In Pi, open `/tree`, choose A's assistant reply and decline a branch summary. The same file now shows the path through A, with an empty editor. Selecting B's _user question_ instead goes to its parent and puts the question in the editor for revision. Looking back doesn't erase B. Send “Which path has shade?” to append **C**; the model gets the path through A and the new question, not B. Pi can optionally carry a summary of the path left behind; do **not** do that implicitly in Chaz. Resume the same file and use `/tree` to revisit either reply.

In Chaz, `/branch` opens the picker. Show settled **turns**, not every model or tool message:

```text
outing · choose a reply to continue after
  A  Take the bus or walk.
  └─ B  At ten.                 ← viewing
```

Select A: the transcript stops at “Take the bus or walk.” The composer says `Reply after A in outing`; B is still in the tree. Cancel or switch back to B and nothing has been submitted. Send the walking question at A. The answer “Take the cedar trail” is C, a sibling of B. Reopen `outing` after quitting: this client remembers C. Before you send another question, the picker shows two tips:

```text
outing · choose a reply to continue after
  A  Take the bus or walk.
  ├─ B  At ten.
  └─ C  Take the cedar trail.   ← viewing

Transcript: A → C               Composer: Reply after C in outing
```

Ask “How steep?” here and the new turn extends C. Switch to B first and “Which stop?” extends B instead. There is no separate `/tree`, `/checkout` or command to create an empty branch.

**Fork: “Take this conversation somewhere else.”** In Pi at B, `/fork` → choose “When does the bus leave?” A new session ID opens with the history **before** the selected user message and that text unsent in the editor. Replace it with the walking question: the new file gets C and context from the copied path through A. Resume either file by ID or name. The source still has B.

In [the reviewed Chaz proposal](https://github.com/arcuru/chaz/blob/55fb84e6e9ecf651e4a3a5b62a6e41a9e9a22139/docs/src/user_guide/tui.md#fork-a-chat-after-a-reply), choose **A's completed reply**, preview the visible human/Agent text, then confirm **Fork into new session**. In the new tab the excerpt is inherited dialogue; for the model it's an inert `Summary`, not the original role-by-role transcript, tool results or a queued prompt. Type the walking question yourself. Only the child gets that turn. **Open parent** returns to A in the original, with B intact. After restart reopen either Session in the hub. The copy does not need ongoing read access to the parent; the link does. This is the separate-chat slice of the earlier “Fork a chat after a reply” design, restricted to eligible local chats and verifiable prefixes. Sharing the child later shares its copied text. The parent link grants no access.

**Clone: “Make an independent copy of exactly this path.”** Suppose Pi `outing` has both B and C and you're on B. `/clone` takes the **current leaf**, no historical picker. A new ID opens through B with an empty editor. Its history includes the entries on that path, including native exchanges where present, but not sibling C. The model gets context built from that path, not necessarily every stored token. “Which stop?” now lands only in the copy. Resume the copy for that follow-up; resume the original and use `/tree` for C. Neither the filesystem nor tool effects were copied back in time. Chaz has no matching clone. If all you want is the visible text through today's answer, choose the last eligible reply in the proposed `/fork`; the new ID contains **quoted dialogue only**. Don't label that `/clone` or copy native transcripts, private provider state, jobs or authority to make the label fit.

## A path is a sequence of turns, not a database frontier

In [Chaz today](https://github.com/arcuru/chaz/blob/c5cc2736c236cfcc3494e19ca3c53f856e5a84cd/docs/src/architecture/sessions.md#durable-turn-recovery) the Session is an Eidetica DB. A processable `entries` row has a stable request key. A `TurnAttempt` names that key; completion and the final visible row settle together. A completed error is not a reply. `turn_transcript` ties native responses and tool results to an attempt, sequence and call index. The display rows called `ToolResult` aren't the model's history. [`Session::history_at`](https://github.com/arcuru/chaz/blob/c5cc2736c236cfcc3494e19ca3c53f856e5a84cd/crates/lib/src/session/history.rs) opens an accepted snapshot on the caller's handle; the context read joins selected completed attempts and keeps call/result groups intact. The current production read has no operator-selected path.

Keep one Session DB. When the user sends the first question diverging after A, create a child conversation Store. Its first record names the **parent Store and its frozen snapshot through A**. Accept the first request and its branch binding atomically. Later turns at the child's tip append to that Store; browsing creates nothing. The origin is an immutable Chaz record, not an Eidetica Store-parent edge and not a pointer to the parent's current tip. Validate that the snapshot is in this Session and ends at the selected successful settlement, not merely an Entry with a similar timestamp.

ConversationStore resolves the origin under the caller's current access, then reads the child's own additions. It does not write the inherited turns, transcripts or tool payloads into Eidetica a second time. If walking branches again, resolve each origin at its own frozen cut. Missing history means the path is unavailable; reject cycles, cross-Session origins and ambiguous settlements. Session exposes this resolved history to display and execution. Neither client reconstructs ancestry itself. No second per-request ancestry graph is needed.

Eidetica's signed parents say **which writes the transaction observed**, not **which discussion the user meant to extend**. C can observe B's settlement and today's permissions without inheriting B's history. Never rewind the DB to A. The [ConversationStore fixtures](../architecture/sessions.md#conversationstore-v1-reads-and-fenced-writer-fixtures) demonstrate exact frontier reads, but their writer is test-only and [joining concurrent facts](merged_context.md) intentionally includes both sides. Generic cross-Store inheritance would have to specify what a sparsely synced peer can verify and read. That is separate Eidetica work, not a prerequisite here.

### What the model gets on each path

| History available for the next question                  | At B: “Which stop?” | At C: “How steep?” |
| -------------------------------------------------------- | ------------------- | ------------------ |
| A: the original exchange about reaching the park         | Yes                 | Yes                |
| B: the timetable tool call, its result and the bus reply | Yes                 | No                 |
| C: the walking question and cedar trail reply            | No                  | Yes                |

“Yes” means eligible for context, subject to the token budget. “No” means excluded even if the whole transcript fits. The picker can still show both tips.

Bind the submitted Store and selected point to the request before the executor can claim it. All model calls during that attempt, including calls after tools return or a wait resumes, use A's chain plus C's own accepted input and attempt-local work. Build the authorized path **before** resolving compact coverage, joining historical transcripts, projecting provider continuations or budgeting. C's path has no B request key, so neither B's final row nor its native timetable exchange qualifies. A cached prompt, provider continuation, recall handle or history-reading tool must not bring back the excluded exchange.

Check inputs other than transcript rows, too. A durable context contributor receives its saved strategy state, keyed by Session, Agent, scope and extension. Even with C's rows it could inject a timetable cached on B. Until both its saved state and its contributions can be selected by path, don't admit that contributor on a branched Session. Refuse an unsupported configuration rather than silently dropping required context.

Ordinary `/compact` covers a snapshot, a legacy `Summary` is a positional cutoff, and [automatic compaction](autocompaction.md) normally prepares a request-local view. None licenses reusing a bus summary on the walking path. A durable summary usable at C must cover only eligible complete units on C's chain, with its source and retained tail identifiable; protect the current request and never split a native exchange. Until readers **and writers** can prove this, refuse compaction on branched data and refuse to branch across unsupported compacted history. Don't silently restore covered originals or truncate another path.

## Whose tip? Whose effects?

The TUI owns its viewing cursor; the Session owns immutable turns. Save a local bookmark by client/view and Session ID, not one synchronized “current tip.” Moving it runs no model, sends no message, and changes no other client's composer. On reconnect revalidate the bookmarked point; if it can't be read, show the picker with sending disabled rather than guessing the newest reply. With no bookmark, a single settled tip is unambiguous; ask when there are several. Pin each send to the point shown at submit. Serialize acceptance at the home executor: recheck current access, the selected settlement, whether children changed since preview and Session idleness. On a stale view, refresh and ask again; never silently append under another client's latest reply.

Start with a new, local, single-Agent, single-writer TUI Session. `Reply after A` always means a new turn with that parent. Today's chat composer can send input to an active attempt instead. Do not take that route here: if another client starts a turn at B, refuse the send at A **without steering B**. Serialize live, queued and resumable work in the first single-writer implementation. An interrupted attempt that no longer owns work is history, not a Session lock: C can continue without resolving or retrying B. After a lost acknowledgement, look up the original submission by stable ID before offering another send.

Approval and stop still target the original attempt, not the highlighted reply. Reopening C doesn't retry an interrupted tool on B. Explicit `/retry` starts a new attempt for the same B request and could repeat an effect. The narrow automatic exception is a validated pending `job_wait` at the end of the paired transcript: the same attempt resumes observation of the same child with its original deadline and context, without rerunning earlier calls. Execution branches track job attempts; a [Worker Session](worker_sessions.md) has its own delegated task and completion route. Neither is a destination for the user's next question.

A path is a **history selection**, not an access boundary. Anyone authorized to read the whole DB can inspect both paths. Both use the same Agent, current grants, memory banks, files and outside world. If B bought a ticket, C does not unbuy it. An Agent can learn about it again from a shared bank or a fresh authorized lookup; that's different from injecting B's tool result into C's session history. No per-branch secrets, workspace rollback or promise of identical model outputs.

Don't write novel parentless-looking `Message` rows into an old Session: an old executor doing catch-up could process them as flat work. Gate the new format on compatible display, context, write, restart and rollback readers **before the first write**; a capability marker is not a fence against a binary that ignores it. If a supported rollback binary can still discover and execute the new records as ordinary requests, leave the writer disabled. Keep existing Sessions linear. Keep sharing and additional writers off until peers can enforce the format: sync may deliver a tip before its ancestors, and a local tip check isn't distributed compare-and-swap. An incomplete path can be pending, never replaced by a best-effort flat read. Matrix room/thread routing identifies a Session, not a path inside it. Don't attach a branched Session to a room, infer a parent from event order, or broadcast both alternatives into one thread. Keep bridge Sessions linear in the first slice.

## Implementation stack

1. **ConversationStore and Session API, without a TUI.** After A→B, start the walking Store at the frozen A snapshot and append C on disposable data. Reopen and enumerate both tips through Session. Read A→B and A→C; a later write on the bus Store must not change the walking prefix. Inspect persisted records: creating the child wrote an origin and its own delta, not a second A. Exercise a nested origin. Withhold A's settlement: a read at B must refuse, not borrow C's history. Verify ordinary linear reads are unchanged. No production writer yet.
2. **Executor and local writer.** Bind submissions to the selected Store, fence unsupported writers and prove isolation at the provider boundary. With a loopback model and counting tool, put distinct markers in B's reply and timetable result. At sufficient budget a continuation of B must send both markers, including its paired native exchange. Capture the serialized requests on C (including a second model call after a C tool): A and C present, neither B marker present. Repeat with a B-only compact result and with a contributor that stores the timetable marker in durable state. Neither may inject it into C; refusal before dispatch is valid. Check the count to distinguish rendering old tool output from executing the tool again.
3. **TUI client.** Drive the Session API: send at A, settle C, close and reopen `outing`, then extend B and C separately. Merely opening `/branch` or switching tips must leave the Session frontier and call counters unchanged. Race `Reply after A` against a turn on B waiting for approval: no new child at A, no input or decision delivered to B. Restart with C bookmarked and B interrupted but dormant: send on C successfully; B stays interrupted and its tool count does not change. In a separate case leave an eligible wait on B; only its outstanding observation resumes, still on B. Check a supported rollback reader on representative data before admitting the writer. None of these exercises needs the separate-chat PR.

A simpler alternative is to give **every** alternative a separate Session. That fits the hub and today's executor: the quoted child is usable even without its parent. It also gives each option a new identity and loses the native context behind the quotation. Grouping those IDs under a common title would hide that difference, not give the original chat two continuations. Conversely a DB per alternative is the better boundary when the intent really is independent sharing.

## Command boundaries

The requirement is to keep both continuations in one identifiable chat without sending sibling history to the model. Starting a separate chat from here is a different intent. For the first implementation:

- **Where can I branch?** Start after a settled reply. Choosing A makes the new question a child of A without implying that the user edited B. Pi’s shortcut for editing an earlier question can wait.
- **What should `/fork` promise?** Keep the name, but say **New chat from quoted dialogue through a reply** in the picker. If people expect a full copy, change the name rather than copying native tool history or authority. Leave `/clone` unclaimed until there is a use for that contract.

Accepting this design does not require merging #271 or enabling a branch writer.
