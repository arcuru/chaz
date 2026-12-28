# TUI Mode

The TUI (Terminal User Interface) is the default surface. It provides a local chat interface for testing, debugging, and session management without Matrix.

```bash
chaz --config config.yaml
```

| Launch                         | Opens                                                          | Creates a session?       |
| ------------------------------ | -------------------------------------------------------------- | ------------------------ |
| `chaz`                         | The [session hub](#session-hub), even when sessions exist      | No                       |
| `chaz "PROMPT"`                | A new conversation with `PROMPT` in the composer, unsent       | Yes, exactly one         |
| `chaz --session NAME`          | The session named `NAME`                                       | Only if `NAME` is absent |
| `chaz --session NAME "PROMPT"` | The session named `NAME` with `PROMPT` in its composer, unsent | Only if `NAME` is absent |

A prompt is never sent for you; review it and press `Enter`. `--session` takes a
session name, not an ID. If the name exists but its session cannot be opened,
chaz shows a startup error instead of opening or creating another conversation.
Exit with `Ctrl+C`; no failed launch is automatically retried.
`-p`/`--print` and `cmd` are unchanged.

## Connecting before the session is ready

After local configuration validation, the TUI draws before connecting to
Eidetica or building the runtime.
A bare launch shows the hub; a named-session or prompt launch shows a loading
view with an editable, unsent draft.
The loading view is not a new database or a second conversation.
It becomes the real session view only after resolution, observation setup and
transcript loading succeed.

| Startup display         | What is happening                                      |
| ----------------------- | ------------------------------------------------------ |
| `Connecting…`           | Connecting and logging in with the configured identity |
| `Initializing runtime…` | Building the runtime for the configured execution role |
| `Loading session…`      | Opening/creating the selected session and loading it   |
| `Startup failed: …`     | Launch failed; no fallback session or automatic retry  |

`F1` help and `Ctrl+C` work during startup.
In a loading conversation, you can edit the draft, but `Enter` cannot submit it
until the session is ready.
Hub actions and backend settings are unavailable until initialization finishes.
Quit restores the terminal immediately.
A pending connection read is cancelled; write-capable runtime construction or
session creation stays owned and is joined after restoration.
The process can therefore remain alive until that work settles.
Quitting does not roll back a session that was already created.

A first frame is not a ready backend.
The TUI log records `first_frame_ms` separately from `time_to_gateway_ms` and
`usable_session_ms` (the loaded launch view).
These clocks start after config/log setup; the existing runtime startup gate
still controls agent processing.

### Walkthrough: a delayed named launch

1. Run `chaz --session work "Review this draft"` while the configured service
   is slow.
   The loading tab shows `work · loading`, `Connecting…`, and the draft.
   Edit it while the connection or transcript read is pending; `Enter` leaves
   it unsent.
2. Once the session loads, the conversation toolbar and transcript appear.
   Your edited draft remains in the composer.
   Review it, then press `Enter` to submit it.
3. If login or session loading fails, the same view shows `Startup failed: …`
   and retains the draft.
   Use `Ctrl+C`, fix the reported cause, and relaunch with the same name.
   An existing named session that cannot be opened is never replaced with a
   new one.

## Compose while a new session opens

`Ctrl+N`, the hub's **New session** row, and `/new [group]` open a loading
composer immediately after the action is accepted.
You can type while creation, agent loading, observation setup and the first
transcript read run in the background.
This composer is local UI state, not an empty session database or a ready backend.
`Enter` leaves the draft unsent until the real session is ready.

| Control or display                       | Behavior while opening                                                   |
| ---------------------------------------- | ------------------------------------------------------------------------ |
| `Creating session…`                      | The accepted creation is queued or running                               |
| `Loading session… (ID)`                  | Creation resolved; observation and session data are loading              |
| Typing, arrows, `Alt+Enter`              | Edit the new draft without touching another conversation's draft         |
| `Ctrl+P` or `Esc`                        | Return to the hub without cancelling creation                            |
| `Ctrl+N` or **New session** from the hub | Return to the existing loading/failed composer; do not create again      |
| `Session not ready: …`                   | Keep the editable draft and report the error; do not retry automatically |
| `Ctrl+W` in a failed composer            | Discard that draft after the action settles and return to the hub        |

On success, the new tab adopts the draft and cursor unchanged.
If you have moved elsewhere, the tab keeps the draft without stealing focus.
Existing conversations retain their own drafts throughout.
A failure can happen after the database was created, so inspect the hub before
trying again.
Hiding a loading composer never rolls back a write; `Ctrl+W` hides it without
discarding the draft while the action is still pending.
The usual pending-write warning and double-quit confirmation still apply.

### Walkthrough: create during a slow load

1. From an existing chat, press `Ctrl+N` while storage is slow.
   The new view shows `New session · loading` and `Creating session…`.
   Type `Review these changes`; it appears immediately, while the old
   conversation's unsent input stays with that conversation.
2. Press `Enter` before loading completes.
   The footer still says `Draft not submitted`.
   When the view shows `Loading session… (ID)`, keep editing.
   On success the normal chat appears with the edited draft, still unsent.
3. To keep working elsewhere, press `Ctrl+P` during loading and open another
   conversation.
   Completion adds the new tab without moving you away from that conversation.
   Select the new tab to find your draft.
4. If instead the view reports `Session not ready: …`, the draft remains editable.
   Press `Ctrl+P` to inspect the hub; return with **New session** to recover the
   draft, not to retry creation.
   Copy it before using `Ctrl+W` to discard the failed view, then explicitly open
   the existing session or request another new one after resolving the error.

## Fork a chat after a reply

A fork starts a separate chat with a quoted copy of the visible human questions
and Agent replies through the reply you select. Chaz does not undo the parent
turn or copy tools, private reasoning, approvals or running jobs. The next
message you send starts a new turn in the fork. The two chats use the same
Agent and can still share its memory and tools; only their session histories
are independent.

`/fork` works in an embedded TUI chat you administer, with one Agent hosted
on this peer. Chaz checks that the chosen prefix was an unshared sequence of
completed local turns and that the new chat can keep the same Agent route and
session tool limits. Bridge sessions, routing or role overrides, compacted or
ambiguous history, over-limit excerpts and forks of forks are refused.

The new session has its own ID and stores the excerpt. Sharing it later would
share that text, even if a recipient cannot open the original session. The
parent link doesn't grant access. Renaming the parent does not break the link;
if you lose access to it, you can still use the fork.

### Walkthrough: take a different route

1. In a local chat named `outing`, ask `Suggest two ways to get to the park.`
   Suppose the Agent replies `Take the bus or walk.` Ask `When does the bus
leave?` and wait for its reply, `At ten.`
2. Enter `/fork`, select `Reply 1 of 2`, and press `Enter` for the preview.
   It shows the question about the park and the reply about the bus or walking,
   not the bus timetable. Press `Esc` to cancel without writing anything, or
   `Enter` on **Fork into new session** to open the new tab.
3. In the fork, use `/name walk` if you want a name for it. Send `Which walking
route has shade?` The answer goes to `walk`, not `outing`.
4. Use **Open parent** (`Alt+P` or `/parent`) to return to the original reply.
   The timetable exchange is still there. Use `/join walk` to return, or close
   the tabs and reopen them from the [session hub](#session-hub).
5. A request waiting for approval has no reply to fork. If you see
   `No completed reply here; choose an earlier turn.`, select an earlier reply;
   the approval stays in the parent. If you see
   `Creation uncertain; check the session hub before trying again.`, look for
   the new session there before creating another one.

## When the backend stops answering

| Status                                     | What it means                                                                                                       |
| ------------------------------------------ | ------------------------------------------------------------------------------------------------------------------- |
| `refresh failed (cached)`                  | This part of the tab didn't refresh. The last result stays on screen.                                               |
| `Backend unresponsive · cached data stale` | Two consecutive connection-health checks timed out. Chaz stops using that connection and tries to reconnect.        |
| `Backend disconnected · cached data stale` | The connection closed. Chaz tries to reconnect without restarting the service.                                      |
| `draft not submitted`                      | Enter was rejected. The text is still in the composer.                                                              |
| `action(s) pending`                        | The TUI accepted the action, but it has not reported an outcome yet.                                                |
| `Write outcome unknown`                    | A started action lost its result. It may already have committed. Check before trying again.                         |
| `queued action(s) not started`             | These actions were accepted into the local queue but never ran. Chaz prints their retained inputs, if any, on exit. |

A slow session read is not by itself a disconnect. Chaz checks the service
connection separately. While reconnecting, you can switch tabs, read cached
transcripts and edit drafts. The client makes one reconnect attempt at a time,
waiting longer between failures up to a short cap. Once the service responds,
Chaz reopens the active tab first and refreshes the others in the background.
It never sends a queued or uncertain write again for you.

### Walkthrough: keep working in cached tabs

1. If you see `Backend unresponsive · cached data stale`, use `Ctrl+H` or
   `Ctrl+L` to switch to another open conversation. You can keep typing there.
2. If you press Enter while offline, `Backend unavailable — draft not submitted`
   means your draft was not sent. `Write outcome unknown` instead describes an
   earlier action that started before the connection was lost.
3. Wait for the tab to reopen. Check the refreshed conversation for any
   uncertain action before resubmitting it. Send the retained draft only when
   you're ready; reconnecting will not send it.

## Interface Layout

```text
 tui ×
│› user:
│  What's the current time?
│
│◆ default:
│  The current time is 10:30 AM UTC.
│
 ━─────── ctx ~7.7k/128k (6.0%) tok  agent: default · model: gpt-5
 1.5k/0.2k tok • 0% cached • $0.0100  tui
+--[ > ]----------------------------------------------+
| type here...                                        |
+-----------------------------------------------------+
```

The TUI has four main pieces:

1. **Tab bar** — one tab per open conversation view. `Ctrl+N` opens and focuses a new session tab without closing the current one. Click to switch, `×` to close, or use `Ctrl+H`/`Ctrl+L` for the previous/next tab. Closing a view never deletes, detaches, or stops its session; closing the last one returns to the [session hub](#session-hub). The right side lists the keys that fit.
2. **Messages area** — conversation history with all entry types
3. **Status bar** — context meter, agent and model above sync notices, usage, cost and session name. A single-agent
   session shows `agent: <name> · model: <model>`; a multi-agent session lists
   the whole roster with the host marked `*` and each agent's model
   (`agents: alpha*→opus, beta→haiku`), collapsing to a count and the marked
   host (with its model if it fits). `ctx <used>/<max> (<percent>%) tok` shows the
   resolved agent's latest input count, effective input budget, and occupancy
   percentage. In a multi-agent session `ctx(<agent>)` names the owner, which
   need not be the host (see [Context usage](#context-usage)).
   The meter disappears when usage is unknown or space is tight. The second row shows
   running totals (`<prompt>/<completion> tok • <cached>% cached • $<cost>`)
   across **all** agents. `DEBUG` / `EXP` indicate enabled modes. Notices such as
   `⚠ refresh failed (cached)` take priority over totals when space runs out
   (see [Responsiveness](#responsiveness-and-background-refresh)). When only one
   status row fits, notices come first, followed by the session name and mode flags
   as space permits. Context and totals are hidden.
4. **Input box** — type messages and commands. Slash commands open an inline completion popup with grouped categories; arrow keys move the highlight. The input wraps at the terminal edge and grows with the draft, capped so it never takes the whole frame (a long draft squeezes the transcript instead); past that cap the box scrolls to keep the cursor visible. Use `Alt+Enter` for a new line, `Enter` to send, and `Left`/`Right` to move by a visible character (including combined Unicode characters).

An ordinary launch opens the [session hub](#session-hub) rather than any conversation; there is no built-in default session.

## Choosing a theme and reading previews

Set `tui_theme` at the top level of `config.yaml` for the starting colors.
Use **Cycle theme** in the command palette to switch between Dark, Light and ANSI in the running TUI.
This changes the same palette used by every view, without rewriting your config or syncing to other peers.

| `tui_theme` | Colors                                           |
| ----------- | ------------------------------------------------ |
| `dark`      | Dark canvas with muted highlights (default)      |
| `light`     | Light canvas and dark text                       |
| `ansi`      | Terminal background, foreground and named colors |

Fenced code uses the language tag to select a bundled syntax. Unknown languages
and oversized blocks keep plain code styling. The language label and syntax
colors are display-only: dragging over the code copies just the text.

File previews show the **request**, not proof of a successful write. `edit_file`
line numbers start at each replacement snippet. `write_file` shows proposed
content only: Chaz does not read the old file to draw a preview. `⇥` marks a
tab in the preview; copying the arguments preserves the actual tab. Check the
tool result for the outcome.

1. Set `tui_theme: light`, restart, and open a chat with a fenced `rust` block.
   Drag over `fn main() {}`. The clipboard should contain `fn main() {}` without the tag.
2. Expand an `edit_file` call replacing `red` with `blue`. Look for `@@ -1,1 +1,1 @@`,
   a deletion marked `-` and an addition marked `+`. A pending approval can also show
   this preview from the complete arguments visible in its request.
3. If the palette shows `(no matches)` for a theme search, press `Ctrl+U`, type
   `cycle theme`, and press `Enter` to change colors. A clipped approval request cannot
   be reconstructed: if you cannot verify a proposed edit, deny it and request a smaller change.

## Reading messages and tool output

| Content / control              | Display or action                                                                                 |
| ------------------------------ | ------------------------------------------------------------------------------------------------- |
| Message Markdown               | Headings, emphasis, lists, readable links and indented code                                       |
| GFM pipe tables                | Library-rendered headers, rows, inline styles and column alignment; narrow panes may wrap the box |
| Inline and fenced code         | Themed code surface; code indentation and literal escapes are retained                            |
| Collapsed tool run             | Two clipped rows: agent, run label, call count, lifecycle and outcome counts                      |
| Click either run-summary row   | Show or hide that run's tools; agent prose stays visible                                          |
| Click a nested tool header     | Show or hide complete recorded arguments, result and provenance                                   |
| `Ctrl+O` or `/expand`          | Invert this session's expansion default for runs, items and directives                            |
| Expanded JSON                  | An indented outline with decoded string values; malformed JSON stays plain text                   |
| `/debug` with an item expanded | Original argument/result spelling, still sanitized                                                |
| Unpaired audit entry           | Identity unavailable; expandable independently, never paired by proximity                         |

## Tool runs follow evidence, not adjacency

A tool run belongs to one request, attempt, execution branch and agent in this
session.
Its two-row summary appears at its first identified invocation and stays the
same height as calls arrive, including while the attempt is active.
Long summaries are clipped to the pane width; expand to read all counts and
open an item for full identities.
`R1`, `R2`, and so on are local display labels, not execution IDs.
Other attempts and concurrent agents have separate summaries.

Collapsing hides only identified tools, wherever they occur in the transcript.
All commentary, final answers, errors, approvals and stop requests stay in place.
Expanded tools stay at their invocation positions rather than moving across
commentary.
Each header's `e0.1→e3` records invocation event/index and result event: a result
shown with an earlier invocation may have arrived after intervening prose.
Known commentary carries the same run/event label.
There is no second standalone copy of a paired result.

A compact item selects an argument such as `path`, `command`, `query` or `url`,
not necessarily all its arguments.
Generic objects and arrays show field/item counts; open the item to read them.
An invocation without a result says `awaiting result` only while its attempt
has fresh activity evidence.
That is not proof this particular tool is executing.
After expiry it says `activity unknown`; after a completed unbranched attempt
it says `missing result`.
A competing branch's completed attempt does not prove this branch finished.
`stop requested` is not cancellation acknowledgement, and cancellation never
changes a previously successful tool result into a cancelled result.
The run's lifecycle and its call outcome counts are separate facts.
There is no recorded tool-output streaming variant: an awaiting item updates
when its settled result is available, without inventing partial-output status.

Expansion choices are local to the open tab and follow stable identities across
refreshes and inserted command output.
Closing and reopening the tab resets those choices, not the history.
The outer toggle retains inner choices.
Global expansion inverts the default at both levels, retaining individual
opposite-of-default choices just like directives.
`Ctrl+T` expands only [thinking summaries](#thinking-summaries), not tool runs.
Each collapsible header is a full-row click target, including its label,
right-hand space and wrapped continuation rows.
Scrolling and resizing keep the target aligned with the displayed header;
detail and provenance lines are not toggles.

## Formatting is a view, not a rewrite

Messages use Markdown styling automatically.
Links show their label and target; they do not launch a browser.
Tool output is **not** Markdown, so shell syntax, asterisks and code remain text.
Both wrap to the pane's width and use ordinary history scrolling.
Expanded argument/result bodies can be selected and copied without the UI's
indentation or soft-wrap newlines.

Expanded results preserve actual newlines, blank lines and indentation.
Complete JSON string values become text with real line breaks; an intentionally
literal backslash-n stays literal.
The TUI does not decode nested JSON inside a text value, repair incomplete JSON,
or guess at escapes in ordinary text.
Empty results remain distinct from absent results.
The outline is for reading, not for copying as valid JSON; use `/debug` and
expand for original recorded spelling.
Terminal controls are quarantined after decoding and remain neutralized on copy.

Stored history, model payloads and runtime output limits do not change.
Identified modern results use the complete native record, not its potentially
500-character audit preview.
“Complete” means everything the runtime retained, not output already removed
by a tool's own limits.
Old or ambiguous audit rows say `unpaired / identity unavailable`; result
expansion warns `Stored preview only; full evidence unavailable`.
They are not assigned to the nearest call or agent.
Use `/debug` with an unpaired result expanded to see its complete stored row,
including any prefix the normal view treats as a tool name.
`/raw` still dumps stored entries, which may contain previews rather than the
full native result.
A failed evidence read keeps the last coherent view with `⚠ refresh failed`
until a background retry succeeds.

### Walkthrough: inspect parallel calls and a missing result

1. Suppose an agent invokes two queries in one attempt.
   With a wide enough pane, the default view includes:

   ```text
   ▸ … R1 chaz · 2 tools · attempt active
     0 done · 0 failed · 0 cancelled · 2 without result · 0 unknown
   ```

   The summary stays two rows even if this attempt later makes dozens of calls.
   Commentary and the final answer remain outside it.

2. Click either summary row.
   Two nested headers appear at their invocation positions.
   If the second query returns first, its header says `done [e0.1→e1]` while
   the first remains `awaiting result [e0.0→?]`.
   Click the second header to read its arguments and result, including all
   recorded text beyond the audit preview.
   For a complete result `{"text":"one\n  two","literal":"keep \\n"}`,
   the body reads:

   ```text
         {
           "literal": keep \n
           "text": one
             two
         }
   ```

   `two` occupies a separate line; the literal `\n` does not.
   Clicking the body leaves it expanded; click its header again to collapse it.
   Toggle `/debug` to inspect the original JSON spelling.

3. Close the run and reopen it.
   The second item's detail choice is retained.
   Use `Ctrl+O` or `/expand` to invert this session's default without sending
   a message, rerunning a tool or creating a tab.
4. If the attempt completes without the first result, that item says
   `missing result`, not `done`.
   A later identity-matched result updates the same item.
   If activity merely expires, read `activity unknown` as uncertainty and
   inspect the executor rather than assuming completion or automatically retrying
   a possibly side-effecting tool.
5. On older display-only history, independently expand the explicitly unpaired
   result.
   If its stored preview ends midway through JSON, such as `{"text":"one\n…`,
   toggling cannot recover missing bytes or repair the JSON.
   Request a smaller page or inspect the original output source as appropriate;
   the TUI never pairs that preview by adjacency or reruns the tool for you.

## Tables follow the pane

Message Markdown is rendered by `tui-markdown`, with syntax highlighting applied
separately to tagged code blocks. Chaz passes the available pane width to
the library and rebuilds tables on resize; scrolling reuses the rendered text.
Lists, blockquotes and table layout follow the library's behavior. A soft line
break becomes a space.

A table's minimum column widths, padding and borders can exceed the pane width.
In that case the transcript may wrap the box and misalign its borders. Tabs and
quarantined characters can also affect alignment. Widen the terminal if needed;
Chaz does not rewrite the Markdown or substitute another table layout.

Terminal controls remain quarantined in display and clipboard text. Selection
copies rendered table text, including selected borders and padding. Stored
messages and Matrix delivery do not change.

### Walkthrough: a table, then a narrow pane

1. Open a message containing this table:

   ```markdown
   | Priority | Level  |   Note |
   | :------- | :----: | -----: |
   | P0       | **A2** | `a\|b` |
   | P2       |   A1   |   日 é |
   ```

   At a normal width it reads:

   ```text
   ┌──────────┬───────┬──────┐
   │ Priority │ Level │ Note │
   ├──────────┼───────┼──────┤
   │ P0       │  A2   │  a|b │
   │ P2       │  A1   │ 日 é │
   └──────────┴───────┴──────┘
   ```

   `A2` is bold, the middle column is centered, and the last is right-aligned.
   A pipe in a table cell must be escaped even inside inline code.

2. Shrink the terminal. The library wraps cell contents where possible. Below
   the table's minimum width, the box itself may wrap; widen the terminal again
   to make it readable. Resizing does not edit the message.

3. Select visible text after the resize; resizing or replacing a streamed
   message clears the old selection. A partial table can appear as plain
   Markdown until its delimiter row is valid.

## Context usage

The status bar's `ctx 57k/1M (5.7%) tok` pair is separate from running
prompt/completion totals. It uses the latest call matching the TUI's resolved
agent and model, not the sum of all tool-loop inputs. While a request is held, Chaz estimates its actual
projected messages and tool definitions locally. A reported input count replaces
that estimate, including a reported zero. `~` on the context numerator identifies local token counting rather than a
provider report. Neither count includes messages arriving after that call.

The token and cost totals share accounting with `/costs` and `chaz usage`.
They include all agents, interactive and scheduled calls, and survive later
errors, `no_reply`, stops and reopening. A final reply never adds those calls
again. `~` on totals or cost marks local fallback data; cost shows the reported
and estimated portions separately. `partial` means some data remains unknown.
Missing cache reports are not shown as zero cache hits.

Requested aliases and returned wire models are distinct. A request for
`gpt-sol-latest` can return `gpt-6.1-sol` without losing its context count.
Changing the requested model invalidates the previous numerator. Cost estimates
use only configured or already cached prices for the matching model; an alias's
price is not guessed for a different wire model. See [usage coverage](usage.md#reported-estimated-and-unknown).

Counts use rounded `k`/`M` suffixes, omitting a redundant `.0`.
The percentage is calculated from the unrounded counts and shown only when
both the count and budget are known; it can exceed 100% after lowering a cap.

The denominator is the runtime's effective **input** context budget, not the
output-token cap. Configured model windows take precedence over discovered
windows; an explicit agent cap can lower the budget. When the model window is
unknown, the configured input-budget fallback still applies. A zero budget is
shown as `unknown`. The bar uses learned windows already available to this
runtime on redraw. Long session names are clipped to keep the pair visible.

For example:

1. Select a model advertising a 1,050,000-token window via `/models` → select a scope → `Enter`.
   Before a response, the bar shows `ctx unknown/1.1M tok`.
2. Send a message that uses tools. If a call reports 12,345 prompt tokens,
   it shows `ctx 12.3k/1.1M (1.2%) tok` while the turn is still running.
   If the next call reports 20,000 input tokens, the pair becomes
   `ctx 20k/1.1M (1.9%) tok`; the session input total includes both calls.
   No keystroke is needed to redraw, and the final reply does not add those
   calls a second time.
3. Switch to a 32,000-token model. Until that model replies, the old model's
   count is not reused: `ctx unknown/32k tok`.
4. While the request is pending, the numerator is locally estimated. If the
   provider omits usage, that estimate remains; a later report replaces it. An agent cap of 16,000 changes the denominator
   to `16k`, including after reopening the session.
5. If a later call fails or you stop the turn, already reported usage remains
   recorded. Reopening or reconnecting reloads it from the session; during a
   failed background read the last-good display stays visible with
   `⚠ refresh failed` until a successful refresh.

## Commands

The TUI catalogs every built-in slash command in its inline completion popup — type `/` to open it, `Tab` / arrow keys to navigate, `Enter` to insert. Submit `/help` to open the scrollable catalog, where clicking a row inserts a template. From an open conversation with a draft, use `F1` → `Tab` → **Read slash command reference** to browse the same catalog without replacing the draft. The list below is grouped the same way.

When a tool approval appears, the completion popup is hidden and the draft stays unchanged. `Tab` and `Enter` won't insert a hidden suggestion or submit the partial command. After you answer the approval, completion resumes. If your click on a suggestion coincides with the approval appearing, click again on the visible approval button to answer it.

### Session

| Command               | Description                                                                                       |
| --------------------- | ------------------------------------------------------------------------------------------------- |
| `/help`, `/?`         | Open the slash command catalog                                                                    |
| `/sessions`, `/s`     | Open the session hub (also **Switch session** in the command palette)                             |
| `/new`                | Create a new session and switch to it (also `Ctrl+N`)                                             |
| `/new <group>`        | Create a new session with a named agent group attached                                            |
| `/fork`               | Start a new chat with quoted dialogue through a completed reply                                   |
| `/parent`             | Open the original reply in a chat fork or the spawning call in a Worker (also `Alt+P`)            |
| `/groups`             | List the configured agent groups                                                                  |
| `/join <ref>`         | Switch to a session by name or eidetica DB ID                                                     |
| `/branch`             | [View a settled reply in this Session](#choose-a-reply-with-branch); path-format Sessions only    |
| `/name <alias>`       | Set a human-friendly alias for the current session (also `/rename`)                               |
| `/name`               | Clear the session alias                                                                           |
| `/description <text>` | Set a browse-only description (up to 200 characters)                                              |
| `/description`        | Clear the session description                                                                     |
| `/info`               | Show session details, entry counts, and [usage summaries](usage.md#info-current-session)          |
| `/costs`              | Aggregate LLM usage and cost across all sessions ([details](usage.md))                            |
| `/interrupted`        | List turns that require an explicit retry decision                                                |
| `/retry <id>`         | Ask the executor to retry the currently observed interrupted attempt                              |
| `/channels`           | List Matrix rooms currently attached to this session                                              |
| `/share`              | Generate a shareable ticket URL for the current session                                           |
| `/sync <ticket>`      | Sync a remote session via a ticket URL                                                            |
| `/compact`            | Ask the executor to compact the current immutable session snapshot                                |
| `/autoname`           | Generate (or regenerate) the name and description now ([details](extensions.md#generate-now))     |
| `/context`            | Context-window usage for the current agent ([details](usage.md#context-window-snapshots-context)) |
| `/autocompact [<n>]`  | Show or set automatic compaction ([details](extensions.md#automatic-compaction))                  |
| `/print`              | Show the transcript, with reply previews where available                                          |
| `/stop`               | Stop the active turn in this session; idle sessions are unchanged                                 |

### Reply previews in `/print`

The joined transcript is one list, not a branch picker. If a reply has a recorded
trigger and another user message appears between that trigger and the reply,
`/print` adds a short `re:` preview. A reply directly following its trigger does
not need a cue. A missing cue does not prove what the model saw.

For example, when reading a reopened fenced test conversation:

1. `user: 2 + 2` is followed by `user: Correction: use 2 + 3 instead.`
2. `assistant (re: 2 + 2): Four.` identifies the question that triggered the
   reply. Don't read `Four.` as the answer to the correction just because the
   correction is the row immediately above it.

### Living Agents

See [Agents](agents.md) for the model and full per-command behaviour.

| Command                                            | Description                                                               |
| -------------------------------------------------- | ------------------------------------------------------------------------- |
| `/agents`, `/agent list`                           | List agents attached to this session                                      |
| `/agent add <ref>`                                 | Attach an agent (display name or DB ID)                                   |
| `/agent remove <ref>`                              | Detach an agent                                                           |
| `/agent host [<ref>]`                              | Set (or clear, with no arg) the session's host agent                      |
| `/agent room`                                      | Chat-room status: roster, host, burst budget                              |
| `/agent hosted`                                    | List every Living Agent this peer hosts                                   |
| `/agent new <name> [k=v ...]`                      | Create a Living Agent on this peer                                        |
| `/agent set <ref> <field> <value>`                 | Commit a field and project the agent folder; effective next message       |
| `/agent reload [ref]`                              | Validate/import the whole managed scope; omitted settings reset           |
| `/agent project <ref>`                             | Repair the folder outward from accepted DB data; imports nothing          |
| `/agent delete <ref>`                              | Unregister a Living Agent (DB preserved)                                  |
| `/agent share <ref>`                               | Generate a share ticket for an agent's DB                                 |
| `/agent unshare <ref>`                             | Stop sharing an agent DB                                                  |
| `/agent import <ticket> [perm]`                    | Request access to an agent DB (`admin`\|`write`\|`read`, default `write`) |
| `/agent invite <ref> <pubkey> [perm]`              | Pre-seed another peer's pubkey on this agent (`admin`\|`write`\|`read`)   |
| `/agent revoke-peer <ref> <pubkey>`                | Revoke a co-owner's access                                                |
| `/agent rehost [--agent] [--clear] <ref> [pubkey]` | Reassign the home peer for an agent or its session-level entry            |
| `/agent home-status [<ref>]`                       | List `home_pubkey` per agent + session                                    |
| `/pubkey`                                          | Show this peer's default pubkey                                           |

### Memory & Skill banks

See [Memory](memory.md).

| Command                               | Description                                                    |
| ------------------------------------- | -------------------------------------------------------------- |
| `/memory list`                        | List memory banks this peer hosts                              |
| `/memory new <name>`                  | Create a new bank on this peer                                 |
| `/memory delete <name>`               | Unregister a bank (DB preserved)                               |
| `/memory grant <bank> <agent> [perm]` | Grant an agent access to a bank (`read`\|`write`)              |
| `/memory revoke <bank> <agent>`       | Revoke an agent's access                                       |
| `/memory share <name>`                | Generate a share ticket for a bank's DB                        |
| `/memory unshare <name>`              | Stop sharing a memory bank                                     |
| `/memory import <ticket> [perm]`      | Request access to a bank via ticket (`admin`\|`write`\|`read`) |

### Sharing queue (co-ownership)

| Command                       | Description                                   |
| ----------------------------- | --------------------------------------------- |
| `/sharing`, `/sharing status` | List databases this peer is currently sharing |
| `/sharing requests`           | List pending bootstrap requests               |
| `/sharing approve <id>`       | Approve a bootstrap request by id             |
| `/sharing reject <id>`        | Reject a bootstrap request by id              |
| `/unshare`                    | Stop sharing the current session              |

### Schedule

See [Agents — Schedules](agents.md#schedules).

| Command                                                   | Description                                               |
| --------------------------------------------------------- | --------------------------------------------------------- |
| `/schedule list`                                          | List an agent's schedules                                 |
| `/schedule add <id> <cron> <agent> <task...>`             | Add a schedule (6-field cron: `sec min hour dom mon dow`) |
| `/schedule add interval <id> <seconds> <agent> <task...>` | Add a fixed-delay interval schedule                       |
| `/schedule modify <id> cron <6 fields> [agent]`           | Replace a schedule trigger with cron                      |
| `/schedule modify <id> interval <seconds> [agent]`        | Replace a schedule trigger with an interval               |
| `/schedule remove <id>`                                   | Remove a schedule by id                                   |

### Extensions

See [Extensions](extensions.md). Extensions can also register their own slash commands; they appear in the completion popup once installed.

| Command                                | Description                                                 |
| -------------------------------------- | ----------------------------------------------------------- |
| `/extensions`, `/extensions list`      | List extensions and per-session/per-agent status            |
| `/extensions add <name> [agent]`       | Enable an extension on this session or for a specific agent |
| `/extensions remove <name> [agent]`    | Disable an extension                                        |
| `/extensions settings <name>`          | Print the extension's settings                              |
| `/extensions set <name> <key> <value>` | Update an extension setting                                 |
| `/extensions reset <name> <key>`       | Remove one declared session override                        |

### LLM config

| Command                       | Description                                                                    |
| ----------------------------- | ------------------------------------------------------------------------------ |
| `/models`                     | Open Session Settings → [Models](#model-picker)                                |
| `/model`                      | Show the model resolved for the current agent + every override on this session |
| `/model <id>`                 | Set the session-wide model pin (every agent unless per-agent override wins)    |
| `/model <agent> <id>`         | Set a per-agent override scoped to this session                                |
| `/model <agent> clear`        | Clear that agent's per-agent override                                          |
| `/role [<name> [<prompt>]]`   | Show, select, or define a role                                                 |
| `/backend <name> <url> <key>` | Add a custom backend for the session                                           |
| `/backends`                   | List known backends and models                                                 |

**Model resolution order** for any given turn (highest priority first):

1. Per-agent session override — `SessionMeta.agent_models[agent_name]`
2. Session-wide pin — `SessionMeta.model`
3. The agent's `default_model` from its DB config (`/agent new … model=` or `/agent set`)
4. The backend's default model

`/model` (no args) names which source wins for the _current agent_, so the display always matches what the next message will actually run.

### TUI utilities

| Command                | Description                                                                |
| ---------------------- | -------------------------------------------------------------------------- |
| `/clear`               | Clear the display (entries remain in the database)                         |
| `/copy`                | Request clipboard copy of the latest command result in this tab as text    |
| `/raw`                 | Dump raw entry data (index, timestamp, type, sender, content)              |
| `/settings`            | Open [Session Settings](#settings) (also `Ctrl+S` in chat)                 |
| `/debug`               | Toggle debug mode (also `Ctrl+D`)                                          |
| `/expand`              | Toggle full tool-call/result and directive display (also `Ctrl+O` in chat) |
| `/quit`, `/q`, `/exit` | Exit                                                                       |

Unknown `/<name>` commands route to extension dispatch — see the error you get back for the closest match.

## Key Bindings

| Key                   | Action                                                                |
| --------------------- | --------------------------------------------------------------------- |
| `Enter`               | Accept highlighted completion (if extending); else send / execute     |
| `Tab` / `Shift+Tab`   | Open completion popup and cycle highlighted entry                     |
| `Up` / `Down`         | Move completion selection if popup is open; else scroll history (3)   |
| `PageUp` / `PageDown` | Fast scroll history (20 lines)                                        |
| `Home` / `End`        | Move cursor to start / end of input                                   |
| `Alt+Enter`           | Insert a line break in the draft instead of sending                   |
| `Esc`                 | Dismiss overlay/completion first; otherwise stop busy turn, quit idle |
| `F1`                  | Show contextual Help in a conversation or on the main Settings page   |
| `Ctrl+P` / `Ctrl+K`   | Open or close the command palette; see exceptions below               |
| `@name`               | Complete a filename in the chat draft                                 |
| `F3`                  | Expand folded paste badges in the focused draft                       |
| `Ctrl+N`              | Open and focus a new session tab (chat or session hub)                |
| `Ctrl+T`              | Toggle thinking summaries (chat only)                                 |
| `Ctrl+O`              | Toggle expanded tool calls/results and directives (chat only)         |
| `Ctrl+D`              | Toggle debug mode                                                     |
| `Ctrl+W`              | Close the active view; the last one returns to the hub                |
| `Ctrl+H` / `Ctrl+L`   | Cycle to previous / next tab (wraps, chat only)                       |
| `Ctrl+S`              | Open Session Settings in chat; Peer Settings in the hub               |
| `Ctrl+C`              | Quit                                                                  |

At a visible [tool approval](#tool-approval), select `y` for this call or `a` for all remaining calls this turn, then type the four digits shown. `n` denies immediately. A click on a visible button acts directly. `Esc` and slash commands remain available to stop the turn; `Ctrl+C` still quits.

## The command palette doesn't touch your draft

`Ctrl+P` and `Ctrl+K` open the same searchable list of native actions. Use arrow keys
or click a row to select it; `Enter` runs it, `Ctrl+U` clears the search, and `Esc`
closes the palette. It never types a slash command for you. The list changes with the
view: a path Session can open **Branches**, while inspection-only views offer no
session-editing actions. Neither chord interrupts a modal, editor, completion popup,
or approval. `Ctrl+P` still leaves the new-session composer or model picker and
retries a failed hub list; `Ctrl+K` can open the palette in a failed hub. In a healthy
hub, use `Esc` to go back to the conversation.

1. Leave `Ship Friday` unsent and press `Ctrl+P`. The first row reads `> Switch session · /sessions`.
2. Type `zxqv`. The list shows `(no matches)` and `Enter` does nothing. Press `Ctrl+U`
   and search for `peer backnds`, then press `Enter` to open **Peer Settings: Backends**.
3. Press `Esc` to return. The draft and caret are unchanged. If the palette instead
   says `Tool approval waiting · Esc close`, close it and review the approval before retrying.

## Filenames and bracketed paste

`@` starts a filename search at the caret in a chat draft, outside slash commands and
other prompts. It lists only relative filenames from the directory where you launched
Chaz; it respects local ignore files and does not follow symlinks. It does not read the
listed files, upload them, or search an executor's working directory. The scan is bounded.
`Tab`, `Enter`, or a click replaces the whole token with the selected path and never
sends the draft. `Esc` dismisses the popup.

Long or multiline bracketed pastes can show `[Pasted 6 lines · F3 expand]` in the
composer. Folding hides text on screen, not from the message you submit. `F3` expands
all badges; `Backspace` against a badge expands it before deleting anything.
A pasted leading slash is message text, not a command. Drafts carry their fold state
when switching tabs. Single-line prompts flatten line breaks rather than creating badges.

1. Launch Chaz in a directory containing `notes.md`. In chat type `Review @not`.
   Wait for the file list, then press `Tab`: the draft reads `Review notes.md`, still unsent.
2. If you see `No matching files`, change the query or press `Esc` to keep the text.
   A `File scan limited` result may omit names; you can type the path yourself.
3. Paste six lines after the filename. Press `F3` to inspect the actual text before sending.

### Open Settings without replacing a draft

In a conversation, `F1 Help` on the composer opens **Keys here**. Press `Tab` to switch to **Actions**, use `↑`/`↓` to highlight a destination, and `Enter` to open it. Use this when a terminal intercepts `Ctrl+S` or when you don't know the shortcut. Actions navigate directly rather than typing or submitting a slash command. `Esc` closes just Help; it does not reach the covered page. Settings Help describes the current pane without moving its focus or selection.

1. In a conversation, type `Ship Friday` and move the cursor just before `Friday`. Press `F1`, `Tab`, then `Down`. The highlight reads `> Open Session Settings`. Press `Enter` to open it.
2. Press `3` for Models, `Right` to focus the scope list, then `Down` if an agent is attached. Press `F1`. With an agent row focused, Help reads `Models / List · Keys here`.
3. Press `Esc` once. The same Models row still owns the list keys. Press `Esc` again to return to the composer and type `X`: it reads `Ship XFriday`, still unsent.

If you highlight the wrong action, press `Esc` instead of `Enter`. Help closes and you can keep editing at the same cursor.

### Mouse

Mouse capture is enabled. Click on completion rows, `/help` command rows, approval buttons, hub and picker rows, tab titles, or tab close `×` widgets to act on them. The scroll wheel scrolls the command catalog when it is open; in the session hub and model picker it moves the selection three rows. In Settings, it selects over the visible list rows and reads over the visible content body (see [Reading Settings details](#reading-settings-details)); headers, the category rail, and the status strip swallow it. Other overlays swallow it; otherwise it scrolls history.

### Copy conversation text

| Input                                       | Action                                                       |
| ------------------------------------------- | ------------------------------------------------------------ |
| Left drag over a message body, then release | Highlight and request clipboard copy automatically           |
| Wheel / PageUp before selecting             | Read earlier conversation text and select there              |
| Wheel while dragging                        | Extend the same selection into earlier/later visible history |
| Click elsewhere or press any key            | Clear the highlight; leave the clipboard unchanged           |

Mouse capture sends ordinary drags to Chaz rather than the terminal's native
selection. Chaz selects **message bodies**, including multiline code and external
bridge message bodies, plus expanded tool argument/result bodies. Sender labels,
timestamps, borders, separators, tool headers/provenance and live activity are not copied. Selection follows the displayed message
body: Markdown delimiters and code fences are omitted, while code indentation,
source Unicode spelling and line breaks remain. Visual soft wraps do not add
newlines. Quarantined terminal controls stay neutralized when copied.
Select after scrolling to an older message, or hold the drag and use the wheel
before releasing. There is no edge-hover auto-scroll. A plain click does not copy.
Resizing, refreshing the transcript, switching views or opening an overlay clears
the selection rather than using stale coordinates. Approval controls and other
click targets still work, and keyboard bindings (including Ctrl+C **quit**) are
unchanged.

On release, Chaz sends an **OSC 52 clipboard-write request** to the terminal. This
works over SSH without a clipboard utility on the remote host. The terminal must
support and allow OSC 52 writes; Chaz cannot read back or confirm your desktop
clipboard. Some terminals limit the size or disable remote clipboard access.
Inside tmux, application writes require `set-clipboard on` (not `external`) and
an OSC 52-capable outer terminal/terminfo. tmux can also keep the copied text in
its paste buffer. These are terminal settings, not Chaz configuration.

If your clipboard does not change, paste into a scratch document to check, then
check the terminal's OSC 52 permissions and tmux's `set-clipboard` setting.
A fallback is your terminal's mouse-capture override (often **Shift+drag**) and
its normal Copy action. That selects screen cells, not Chaz source text: it may
include borders/indentation and visual wrap newlines, and only covers visible
text. Chaz does not claim automatic clipboard copy on terminals that reject
OSC 52.

#### Copy a command result

Use `/copy` for the whole text result of a slash command such as `/agents` or
`/info`. Unlike a mouse selection, it uses the command's text before Markdown
rendering, so the original line breaks, indentation and full IDs survive even
if the visible result wraps. It skips the `system:` label and the frame. The
result stays in its tab until replaced or cleared; it is not saved to session
history. `/copy` uses the same OSC 52 request and terminal permissions as drag
selection.

1. In a conversation, run `/agents` and wait for its result to appear. Run
   `/copy` and paste. The first line is `Agents on this session:`; the entries
   below it include the full Agent DB IDs.
2. Run `/info`, wait for its result, then run `/copy` again. The paste starts
   with `Session: ` and the full session ID, followed by the other fields on
   separate lines.
3. In a new tab or after `/clear`, `/copy` says `No command result to copy in this tab`
   and leaves the clipboard alone. Run the command there first. If the result
   is visible but the paste still contains older text, check your terminal's
   OSC 52 settings as described above.

#### Walkthrough: copy a reply and code from history

1. With OSC 52 writes allowed, drag over `A short reply.` in a message body
   and release. Paste into a scratch document. It should contain exactly:

   ```text
   A short reply.
   ```

2. Scroll up with the wheel or PageUp to a reply containing code. Start at
   the first `f` and drag through the closing `}` of:

   ```rust
   fn main() {
       println!("hello");
   }
   ```

   Release and paste. The clipboard should contain those three source lines,
   including the four-space code indentation, without the sender label or
   Chaz's two-space message margin. A soft-wrapped long line remains one
   source line. To select beyond the viewport, keep holding the mouse button
   and wheel until the last line is visible, then release there.

3. If the highlight appears but pasting still yields the previous clipboard,
   the terminal may have refused OSC 52. Allow clipboard writes in that
   terminal; with tmux, check `tmux show -s set-clipboard` and enable
   `set-clipboard on` if desired. Retry the short reply and paste again.
   If writes cannot be enabled, use the terminal-native override and Copy,
   accounting for its screen-cell limitations above.

## New sessions and transcript expansion

`Ctrl+N` uses the same session-creation path as `/new` in chat or **New session**
in the hub. The existing conversation stays open, including its history and scroll
position. Settings and the model picker do not create sessions on `Ctrl+N`; press
`Esc` to return first. Help and rename overlays keep keyboard focus.

`Ctrl+O` changes only the chat display, just like `/expand`. It expands or collapses
tool runs, nested call/result items and directives without changing stored or
model-facing history. The default is per session: each open tab remembers its own
expansion setting, so toggling never disturbs another session's transcript. `Ctrl+R` still refreshes the catalog in the model picker. Plain `r` still
renames a session in the hub and keeps its existing Settings actions.
These bindings are built in; the TUI has no configurable keymap.

1. From the session hub, press `Ctrl+N` to open a new conversation.
2. Run `/name first`, then press `Ctrl+N` again. The new tab is focused and the
   `first` tab remains open. Press `Ctrl+H` to return to `first`.
3. Press `Ctrl+O`. The status bar adds `EXP`; press it again to collapse the
   transcript. This does not create a tab and leaves the `first` tab's own
   expansion setting untouched.
4. Open help with `F1` and press `Ctrl+N`. No session opens while help owns the
   keyboard. Press `Esc`, then `Ctrl+N` to create the next session.

If the backend is unavailable or session creation is already pending, no second
creation is accepted. The notice says `Backend unavailable or action queue full —
creation not accepted` or `Session creation already pending — not accepted again`.
Wait for the backend or the pending action before retrying.

### Thinking summaries

A completed Responses reply can carry a readable summary supplied by the provider.
Chaz stores that summary separately from the answer, so reopening the session still shows it, collapsed by default.
It is not appended to the answer or sent to a chat bridge.
The original native Responses items still replay unchanged on the same connection.
Encrypted reasoning is not displayed, and a reply without readable summary text has no header.

1. Send a message on a Responses model whose endpoint supports summaries. Chaz requests them by default. If the endpoint rejects the summary setting, [set `summary: none` for that model](configuration.md#native-responses-conversations) and resend.
2. Look for `▸ Thinking summary` above the answer. Click that header to open just that summary, or press `Ctrl+T` to flip the default for the current tab. `Ctrl+O` and `/expand` still control only tools and directives.
3. Close and reopen the tab. The header is collapsed again and the text is still available. If a reply has no header, its provider did not return readable summary text. Check the model and endpoint settings; the answer remains available either way.

## Debug Mode

Toggle with `Ctrl+D` or `/debug`. When active:

- Ordinary entries show timestamp and type (e.g., `[10:30:00 Message]`)
- Expanded identified tool items retain event positions, full identities and timestamps
- Expanded argument/result bodies use original recorded spelling rather than a decoded outline
- The status bar shows `DEBUG`

This is useful for understanding the session entry flow, correlating with log output, and debugging agent behavior.

The `/raw` command provides an even more detailed dump: every entry's index, timestamp, type, sender, and content in a tabular format.

## Session Hub

The session hub is the TUI's home: the list of this peer's sessions plus a pinned **New session** row.

```text
+--[ Sessions · Newest created [o] ]----------------------+
|                                                         |
| > + New session                                         |
|                                                         |
|   "work" * [tui] default • 2h ago                       |
|                                                         |
|   …3f9a1c0d [matrix] default • 1d ago                   |
|                                                         |
+---------------------------------------------------------+
 ↑↓ select · Enter open · i inspect · n new · o sort · r rename · s settings
```

| Key / action        | In the hub                                                                                      |
| ------------------- | ----------------------------------------------------------------------------------------------- |
| `↑` / `↓`, wheel    | Move the selection (the wheel moves three rows)                                                 |
| `Enter`, click      | Open the selected session, or create one on **New session** (click selects, second click opens) |
| `i`                 | Inspect the highlighted saved session without opening it; `Esc` returns to the highlighted row  |
| `n`                 | Create a session and open it; repeated requests while creation is pending are not accepted      |
| `o`                 | Toggle the main hub between **Newest created** (default) and **Recently updated**               |
| `r`                 | Rename the selected session                                                                     |
| `s` / `Ctrl+S`      | [Peer Settings](#settings); `Esc` there returns to the hub                                      |
| `Esc`               | Back to the open conversation; stays in the hub when none is open                               |
| `Ctrl+P` / `Ctrl+K` | Open the command palette; `Ctrl+P` retries a failed catalog                                     |
| `Ctrl+C`            | Quit                                                                                            |

The footer shows the subset of these keys that fits the terminal, and `Esc back` only when there is a conversation to return to.

### How the hub, sessions and views relate

A **session** is stored data: its transcript, roster and name live in the peer's database whether or not the TUI shows it. A **view** is a tab showing one session in this TUI process. The hub is the base view underneath every tab.

- **Launching creates nothing.** `chaz` opens the hub even on an empty install; you create a session explicitly with **New session** or `n`, which stores it and opens it at once. The launch prompt and `--session` forms in the [launch table](#tui-mode) are the only other ways a launch creates one.
- **Opening is not creating.** Selecting a session that already has a view focuses that view instead of adding a duplicate.
- **Closing a view is local.** `Ctrl+W` or `×` removes the view only. The session keeps its history, agents and bridge attachments, and an agent already working in it carries on. Closing the last view returns to the hub; reopen the session from there.
- **Drafts follow their view.** `Ctrl+H` moves left to the previous tab and `Ctrl+L` moves right to the next, wrapping at either end. Unsent text and the cursor stay with each conversation when you switch tabs, visit the hub, or open Settings, as does each view's scroll position. Closing a view discards its draft.
- **Settings scope is explicit.** From the hub, `s` opens Peer Settings, which needs no open conversation. Session Settings exists only for an open conversation and is titled with its name.
- **The list is local.** Rows come from this peer's session catalog: TUI sessions, Matrix-attached ones, `spawn_agent` / `spawn_worker` children, and anything synced so far. It is not an inventory of every remote peer. Agent names load only for visible rows; a row shows `…` until then. `*` marks the focused conversation.
- **A session named `tui` is ordinary.** Earlier versions opened a session named `tui` on every launch. Existing ones stay as they are and appear in the list like any other session.

The catalog provides session IDs, aliases, bridge, creation time and status; canonical names and agents get a separate metadata read for visible rows. The list never scans transcripts for counts, previews or costs, and `/costs` scans usage explicitly. The catalog loads in the background, so navigation, New and Peer Settings work while it loads. Its rows are selectable as soon as it is read; [Worker grouping](#a-transcript-is-not-an-execution) settles afterwards. _Loading sessions…_, _No saved sessions yet_ and _Failed to load sessions: … — Ctrl+P retries._ are distinct states; a failure is never shown as an empty list. A failed open or create stays in the hub with the error in the footer until the next key.

Creating a session cancels the hub's historical catalog and row reads before
starting the write. Those reads stay paused until creation settles, so a slow
historical metadata open cannot hold up New through the shared registry lock.
Creation uses the current peer defaults (or the group selected by `/new <group>`),
not the highlighted historical row. The composer opens only after the new
session's metadata and observation are ready. Returning to the hub reloads its
catalog, including the new session; results from before creation are ignored.
Leaving the hub cancels presentation reads, not an accepted creation write.
There is no automatic create retry after an uncertain result.
A repeated `/new` while creation is pending keeps the command in the composer
rather than submitting it again.
Cancelling these presentation reads does not resolve backend-wide storage stalls.

### Choosing what comes first in the hub

**Newest created** uses the catalog and makes no activity checks. Press `o`
to switch to **Recently updated**. The title shows the selected order, and
`Checking activity…` appears while the hub checks verified content activity
that this peer can read, once per ordinary active session in the catalog.
The hub applies the batch together, not row by row. Pressing `o` again stops
the check and restores creation order immediately. The highlight follows the
same session even if it moves. **New session** stays pinned, the age shown is
still time since creation, and Worker children keep their order within each
parent. The parent-specific **Workers** picker keeps its own order.

Sessions with a readable activity stamp come first, newest stamp first.
Equal or unknown stamps fall back to newest creation time first, then session
ID (missing creation times go last within that group). Old sessions and writers
that don't stamp activity, sessions not fully synced, and reads that fail or
time out can all have unknown activity. Messages, replies, and recorded tool
activity advance the order; opening a conversation, renaming it, or changing
its settings does not. Older writers may leave the last visible stamp unchanged.
The stamps come from writers' clocks,
so clock skew can put one session ahead of another even if it was used earlier.
The hub checks the current activity tips; it doesn't search old history or
backfill stamps. This is a sorting hint, not a complete activity log.

The order stays selected when you return to the hub or reconnect in the same
TUI process. A fresh `chaz` starts in **Newest created**. While **Recently
updated** is selected, the hub checks again on entry, on a catalog replacement,
or after reconnecting. It does not poll open conversations for activity; new
content alone may not move a row while the hub stays open.

#### Walkthrough: find an older conversation you used recently

1. In a fresh TUI, visit an older conversation named `work` with stamped content
   activity. Press `Ctrl+P` then `Enter` to open the hub. Once the rows appear
   under `Sessions · Newest created [o]`, highlight a newer session named
   `release` and press `o`. The title changes to `Sessions · Recently updated [o]`.
2. If `work` has newer known activity than `release`, it moves above `release`
   when the check finishes. `release` remains highlighted, and `Enter` still
   opens `release`.
3. Press `o` to return to **Newest created**. If a check is still running, the
   hub stops it without moving the highlight to another session.
4. If `work` has no readable stamp in **Recently updated**, it stays in the creation-time fallback
   order with other unknown sessions. There is no separate activity error to
   dismiss. You can still select it by name. After sync catches up, return to
   the hub with `Ctrl+P` then `Enter` in **Recently updated** to try again.

### Inspect before opening

Press `i` on a saved session to read its purpose, recorded agents and session
model pin. The heading identifies the inspected session, which can differ from
the open conversation marked `*` in the hub. This is a local, read-only snapshot:
it does not open a tab, load messages or resolve the effective model for each
agent. A pin of `Not set` means there is no session-wide override. Use Session
Settings after opening the session to see or change its model scopes.

1. With two saved sessions, open `planning`. Type `Ship Friday`, put the cursor
   before `Friday`, press `Ctrl+P` then `Enter`, and highlight the other session, `release`.
2. Press `i`. The heading reads `Inspect session: release`. If the terminal is
   short, use `↑` / `↓` to read any rows that do not fit.
3. Press `Esc` to return to the hub with `release` still highlighted. Press
   `Esc` again to return to `planning`. Typing `X` produces `Ship XFriday`, still
   unsent.
4. `New session` has no metadata to inspect. Pressing `i` there shows
   `Select a saved session to inspect`. If the highlighted session's metadata
   cannot be read, the panel says `Session metadata unavailable`. Press `Esc`
   to stay in the hub; no tab was opened in either case.

### Walkthrough: from the hub and back

1. On a fresh install, run `chaz --config config.yaml`. The hub shows only **New session**, followed by `No saved sessions yet — select "New session" above.` Nothing has been stored.
2. Press `n`. A conversation opens with an empty composer. Its tab bar includes `Ctrl+P palette`. Send a message and leave a half-typed reply in the composer.
3. Press `Ctrl+P`, then `Enter` on **Switch session**. The hub lists the new session marked `*`. Press `Esc` to return; the half-typed reply and cursor are where you left them. To open another tab, use **New session** in the palette. Use `Ctrl+H` to return to the first draft and `Ctrl+L` to switch right again; close the second view with `Ctrl+W` to return to the first.
4. Press `Ctrl+W`. The view closes and the hub returns, still listing the session; its history is intact. Select it and press `Enter` to reopen it.
5. Press `s` in the hub, read a Peer Settings page, and press `Esc` to come back to the hub. No conversation needed to be open.
6. Quit with `Ctrl+C` and run `chaz --config config.yaml --session work "draft the agenda"`. A session named `work` is created and opened, with `draft the agenda` waiting unsent. Run the same command again: `work` reopens, and no second session appears.
7. Failure: if the session index names `work` but its database can no longer be opened, the loading view stays open with the draft and an error:

   ```text
   Startup failed: Failed to open session 'work': …
   ```

   Exit with `Ctrl+C`, repair the cause, and relaunch; chaz never creates a replacement for that unreadable session. Inside the hub, a stale row that cannot be opened shows `Failed to switch session: …` in the footer and you stay in the hub.

### Walkthrough: create while history is loading

1. Launch into the hub. If the historical catalog is slow, it shows
   `Loading sessions…`; **New session** remains selectable.
2. Press `n`. The footer shows `action(s) pending` while creation runs.
   Historical reads are paused. Pressing `n` again during that wait reports
   `Session creation already pending — not accepted again` instead of queuing
   another session. Once the composer appears, type a draft; its agent is the
   first current peer default.
3. Return with `Ctrl+P` from the loading composer, or **Switch session** from
   the finished conversation. The reloaded catalog contains the new session once.
   If it reports `Failed to load sessions: … — Ctrl+P retries.`, New still works;
   `Ctrl+P` retries the catalog without repeating the creation.
4. If you visited Peer Settings while creation was pending, it stays in front
   when creation completes. Press `Esc` to return to the hub and open the newly
   stored session. Navigation does not undo the write or steal focus back.

## Inspecting Worker transcripts

| Control or display                                      | Meaning                                                                                        |
| ------------------------------------------------------- | ---------------------------------------------------------------------------------------------- |
| `[spawn]` in the session hub                            | A Worker transcript; not proof of completion                                                   |
| Indented `↳` session row                                | Reciprocal stored parent/child references; independent roots and unknown ancestry stay visible |
| `ancestry check pending` under a `[spawn]` row          | Its stored parent reference is still being checked; every row is already usable                |
| Select a row, `/join <name-or-ID>`, or `--session NAME` | Open or focus an inspection-only Worker tab                                                    |
| **Open workers**, `/workers`, or `Alt+W`                | Parent-filtered list of linked children, including unavailable references                      |
| **Open child** in an expanded tool run                  | Inspect the exact child's initial Directive and full transcript                                |
| **Parent**, `/parent`, or `Alt+P` in a child            | Return to its exact spawning call when available                                               |
| `Worker transcript · inspection only`                   | No message composer, stop, retry, approval or session-settings controls                        |
| `Esc` or **Switch session** in the palette              | Open the session hub                                                                           |
| `Ctrl+H` / `Ctrl+L`, `Ctrl+W`                           | Switch tabs, or close this local view                                                          |
| Arrows, PageUp/PageDown, `Ctrl+O`, mouse selection      | Read, expand and copy the original transcript                                                  |

### A transcript is not an execution

A Worker template is configuration; its child session is a stored transcript.
One native `spawn_worker` call links the parent request, attempt and exact tool
invocation to that child and its submitted Directive.
The parent shows the requested name/assignment, child evidence and a short result
preview. Expand the tool item to retain the original parent-call arguments/result;
open the child to read its actual assignment and activity.
A collapsed run stays two rows high, even for many Workers. Its **Open workers**
row provides the full list without flooding the parent transcript.

Child status comes from the child's own attempt and terminal references, not the
parent tool's outcome. A failed or timed-out parent call can have a later child
reply. `activity recorded` is recent evidence, not proof that a remote process is
still alive. An interrupted attempt says `outcome unknown`; a completed attempt
without a usable result reference says `completed attempt; result unavailable`.
A stop request is not cancellation acknowledgement. Usage remains session-local;
there is no descendant roll-up.

Inspection never invokes a template, registers an executor, attaches an Agent or
submits a Directive, even in an executor-capable TUI. Returning to an already open
parent preserves its draft and expansion. A parent opened by navigation is also
inspection-only; navigation does not acquire execution authority.
The inspector accepts only the local `/parent`, `/workers` and `/sessions`
navigation commands, not messages or execution commands.

Separate TUI and daemon processes using the same Eidetica service and login share
a local catalog. The visible hub refreshes on catalog changes and explicit entry.
Grouping reads small reciprocal references, not every transcript. It preserves
root ordering and the selected session ID; lazy descriptions cannot reshuffle it.
Rows do not wait for it: until a Worker's reference is checked, its row stays an
unindented root marked `ancestry check pending`. All checks for a catalog apply
together, moving verified Workers under their parents. While the hub stays open,
a later catalog change keeps the settled grouping until its own check finishes.
Leaving the hub or reconnecting discards an unfinished check, and the next hub
starts ungrouped. The parent-filtered `/workers` list appears once fully checked.
Missing parents, conflicting ancestry and legacy Workers without links remain
navigable roots with an explanation. No historical ancestry is guessed or backfilled.
The visible transcript refreshes linked child evidence at most once every five
seconds, with four child reads in flight. Cached read failures are marked stale.

Independent peers still need the existing explicit sharing/sync procedure.
A synced parent carries references, not permission or automatic child acquisition.
`/workers` retains an unavailable target; listing or opening never fetches an
arbitrary remote database or approves a share.
Chaz requires existing Write authority for inspection (Admin also works).
This applies even when Eidetica can read the underlying records with Read.
An already-bound narrower or delegated identity is never replaced with a broader
key to make inspection succeed. Unsupported delegated-service permission checks
report unavailable instead.

### Walkthrough: summary to child and back

1. Leave the TUI hub open while its same-login daemon invokes `spawn_worker`.
   A `[spawn]` row appears under the actual parent without restarting the TUI.
   In the parent's transcript, the collapsed run shows, for example:

   ```text
   ▸ … R1 chaz · 2 tools · attempt active
     1 linked Workers · Open workers (Alt+W) · 0 done · 0 failed · 0 cancelled · 2 without result · 0 unknown
   ```

2. Expand the run's first row. The linked item shows:

   ```text
       Worker helper · requested: CHILD-ASSIGNMENT-1
       Open child · activity recorded; no terminal result
   ```

   Click **Open child**, or use `/workers`, arrows and Enter.
   The full transcript opens with `Worker transcript · inspection only`.
   Read the submitted Directive and tool activity; normal scrolling and copy work.
   There is no message composer. `/parent` or `Alt+P` returns to the exact parent
   call, without losing an existing parent's draft.

3. After the child completes, the parent summary shows `Open child · completed`
   and its result preview. A daemon restart does not remove the transcript or
   reconstruct the Worker's runtime. An interrupted child still has no invented
   success: it shows `outcome unknown` until actual terminal evidence exists.
4. If the child is absent or access is unavailable, its summary shows
   `Open child · transcript unavailable: …`; `/workers` retains the reference.
   Restore the service or use the existing authorized sharing/sync procedure, then
   reopen. Do not invoke another Worker merely because inspection failed.
   A legacy `[spawn]` row without references remains inspectable and says
   `legacy ancestry unknown` rather than inventing a parent.
   If checks are slow, `[spawn]` rows say `ancestry check pending`; select and
   open sessions meanwhile. A failed check says `ancestry unavailable: …` and
   leaves its row an ordinary root.

## Settings

Settings has two separate scopes: **Peer** covers this process's hosted agents and configuration; **Session** covers the active conversation's roster and model overrides. A per-agent Session model override does not change that agent's DB default. Peer → Agents can change the DB default, which applies wherever a session override does not win.

| Entry path                         | Opens                                                                   |
| ---------------------------------- | ----------------------------------------------------------------------- |
| `Ctrl+S` in chat or `/settings`    | Session Settings (also **Open Session Settings** in `F1` → **Actions**) |
| `/models` in chat                  | Session Settings → Models, with the scope list focused                  |
| `Ctrl+S` or `s` in the session hub | Peer Settings (no open conversation needed)                             |

`Ctrl+S` does nothing while Settings or the model picker is already open. `Ctrl+H` and `Ctrl+L` cycle tabs only in chat, so Settings and pickers retain their conversation caller. Plain `PageUp`/`PageDown` still scroll. Settings remembers its caller: `Esc` returns to chat or the session hub, rather than quitting. At normal terminal sizes the category rail stays on the left and the current page on the right. Navigation starts at **Category**, then enters **List → Content** (static/empty pages skip List); see [Reading Settings details](#reading-settings-details) for all keys and pointer controls. Number keys follow the sidebar order below (`1`–`9` for Peer, `1`–`7` for Session).

A model picker returns to its Settings page on selection or `Esc`; canceling writes no model. Add prompts, add-agent pickers and YAML diffs handle `Esc` first, so cancel them before leaving Settings. Exiting Settings does not undo edits already applied.

In Models, the session pin and the agent values line up in one column. `Uses session pin` means no per-agent override. With no pin, an unoverridden agent uses its agent/backend default. A model ID on an agent's row is an explicit override, even if it matches the pin. `>` marks the row that owns the list keys.

### Shipped pages and controls

These tables list every category in sidebar order. Read-only pages are inspectors, not editors waiting for an apply key.

| Peer category | Current behavior                                                                                                                                                                                                                                                                                                                                                                                           |
| ------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Agents        | Inspect hosted agents, folder paths and projection status. `Enter` picks the DB-default model. `r` compares the managed folder with accepted DB settings, including prompt contents; `R` then `y` imports the entire scope. `p` retries DB-to-folder projection without importing. There is no per-field global-YAML merge; see [Agent folders](agents.md#two-representations-one-accepted-configuration). |
| Backends      | Read-only backend names, API base URLs, and configured/known model counts; no credential editor.                                                                                                                                                                                                                                                                                                           |
| Defaults      | Edit the ordered agents attached to new sessions; the first is the routing host. `a` opens an add prompt, `d` removes the selected row, and `Ctrl+↑` / `Ctrl+↓` reorder it. Changes persist in the peer DB, not YAML, and do not change existing session rosters. Accepted edits apply in order to the latest defaults; a pending add is not lost by a later remove or reorder.                            |
| Bridges       | Read-only status: TUI active, CLI available, Matrix/Discord external binaries.                                                                                                                                                                                                                                                                                                                             |
| Extensions    | Inspect the current registration catalog. Choose **Edit agent defaults** with `Enter` to pick a hosted agent and edit its [declared extension preferences](extensions.md#editing-extension-preferences). Not an active-instance count; MCP runtime stays on MCP.                                                                                                                                           |
| MCP           | Read-only server list and selected-server status, tools, and failure details.                                                                                                                                                                                                                                                                                                                              |
| Groups        | Read-only loaded new-session roster templates, ordered members, and current default roster. Not live groups or existing session membership.                                                                                                                                                                                                                                                                |
| Identity      | Read-only connected account default public key and fingerprint, as in `/pubkey`. No credentials, private keys or key editing.                                                                                                                                                                                                                                                                              |
| About         | Read-only version, state directory, in-process bridges, and configuration/count summary.                                                                                                                                                                                                                                                                                                                   |

| Session category | Current behavior                                                                                                                                                                       |
| ---------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Overview         | Read-only active-session identity, creation time, entry count, attached-agent count and host, current agent, and effective model. `g` runs [Generate now](extensions.md#generate-now). |
| Agents           | Inspect the attached roster. `a` opens a filtered picker of hosted agents not already attached (`Enter` adds); `d` removes the selected agent.                                         |
| Models           | Edit the session-wide pin or a per-agent session override via the [model picker](#model-picker).                                                                                       |
| Routing          | Read-only recorded host/roster, locally indexed Active+Write candidates, home-key comparison, model-resolution inputs and cached TUI agent.                                            |
| History          | Read-only counts by entry type and timestamp bounds from the selected tab's already-loaded cache, not database totals.                                                                 |
| Sharing          | Read-only local sync preference, first account-held public key and its direct auth status/permission; no tickets or permission changes.                                                |
| Extensions       | Press `Enter` to view inherited extension preferences as an authorized hosted agent and edit overrides for this whole session.                                                         |

### Editing an agent folder from Peer Settings

**Peer → Agents edits the agent itself; Session → Agents edits only the conversation roster.** A Peer model edit commits to the Agent DB and writes back its folder. A local file edit is only a draft until explicitly reloaded; the next accepted DB update can overwrite it.

| In Peer → Agents                      | Action                                                                           |
| ------------------------------------- | -------------------------------------------------------------------------------- |
| Select an agent                       | Read its real managed-folder path and last projection status                     |
| `Enter`                               | Pick the DB-default model; does not import prompt drafts                         |
| `r`                                   | Open `folder ↔ accepted DB`, including parent/worker prompt-content differences  |
| In the diff: `R`, then `y` or `Enter` | Confirm replacement of **all** editable settings, not just the highlighted field |
| In confirmation: `n` or `Esc`         | Cancel; no import                                                                |
| On the Agents page: `p`               | Force outward projection from the DB; pending drafts may be replaced             |

1. Open Peer Settings from the hub with `s` or `Ctrl+S`, choose Agents, then select `helper`. Copy its folder path and save any drafts elsewhere before changing settings.
2. Edit a referenced prompt file in that folder. Press `r` to inspect the difference; navigation and `Esc` do not apply it. Press `R` to see `replace ALL scoped settings from folder?`, review omission/default consequences, then confirm with `y`.
3. If the draft has invalid YAML or a missing source, opening the diff/reload reports the error without accepting it. Fix the draft and retry. If the DB committed but projection failed, fix the filesystem cause and use `p`, **not reload**, to restore the accepted version. `projected` records a completed export, not a continuous check that the folder matches.

See the [complete parent/worker example](agents.md#walkthrough-edit-a-prompt-and-a-worker) and [projection recovery](agents.md#diagnose-and-repair-outward-projection) for command output, defaults and failure cases. These controls replace the old global-YAML Pick/Reseed interface; they add no automatic file import.

### Peer inspectors are snapshots, not runtime verdicts

Extensions, Groups and Identity use the same scrollable Content pane as other
read-only pages. Extensions and Groups take process snapshots on category entry;
Identity dates each successful local query. Leave and re-enter a category to
refresh it. Moving focus, scrolling or editing a config file does not
refresh it. These pages have no mutation keys or clickable command actions.

**Extensions** describes what this process registered, not which Global,
agent or session instances are active. Registered hooks are actual handlers, not
declared supported hooks. A missing Global failure record means only “No recorded
Global install failure,” not healthy or enabled. A client may omit executor-side
extensions; MCP server runtime status remains on Peer MCP. `/extensions list`
inspects the current session/responding agent instead of this process catalog.

**Groups** lists loaded creation templates and the current Defaults cache, which
may differ from YAML. Members retain their configured order, even when an agent
is not loaded; they are not guaranteed attachments or a running session roster.
An empty default roster may use the legacy default at session creation. An
explicitly empty named template attaches no agents. `/groups` lists templates;
`/new <group>` creates a session and therefore mutates state. The inspector does
neither and does not hot-reload configuration.

**Identity** reads only the connected Eidetica account's default public key, with a
fingerprint derived from that same key. Agent/session keys may differ; this is
not a transport peer ID or an effective session signer. The page never reads
private key material. It shows Loading while the single local query runs, times
out after five seconds, and withholds diagnostic text on failure. No local key
means unavailable, not an authorization refusal. Loading, unavailable and failed
reads have no capture timestamp; a timestamp describes only a successful public-key
snapshot, not synchronization or network health.

### Example: inspect extensions and recover a failed identity read

1. In the hub, press `s`, then `5` for Extensions and `Right` for Content. Read
   `Scope: this process registration catalog`, then use `End` to reach the
   catalog-versus-effective-activation explanation. An empty catalog says
   `No registered extensions in this process`; it does not mean zero MCP servers.
2. To inspect session-specific activation, press `Esc`, return to a conversation,
   and type `/extensions list` deliberately. No command runs merely by reading
   its guidance on the Settings page.
3. Open Peer Settings again, press `7` for Groups, and read ordered template
   members and `Current default new-session roster`. To inspect without creating
   a session, leave Settings and use `/groups`, not `/new <group>`.
4. Press `8` for Identity. For a failed read the body says
   `Failed to read default public key; diagnostic text withheld`, or
   `Timed out reading default public key`. No old key is retained as current and
   no key is generated or imported to fill the page.
5. Leave/reopen Identity to retry. For an independent inspection, leave Settings
   and type `/pubkey`; its result may help diagnose the read, but is not an
   automatic repair. On success, the full public key and `Fingerprint` are
   reachable in Content, including at 40×8.

### Session inspectors: recorded, local, cached

Routing, History and Sharing inspect the selected open conversation. The full
session DB identifier is reachable in Content; its short form stays pinned while
reading. These pages have no mutation keys or clickable commands. Press `Right`
to read, then `Home`/`End`, page keys or the wheel to reach long fields. Existing
Agents and Models controls remain on their own pages.

Routing joins recorded session metadata with this process's agent registry and
hosted index. Candidates mean locally indexed **Active+Write** records, not total
membership or a predicted next responder. Recorded home keys are compared with
local agent keys, not tested for liveness. Local model precedence is per-agent
session override, session pin, local agent default, then backend default; a remote
agent's missing local default stays unavailable. Mentions, explicit turn overrides
and the execution-home gate can change what happens on an actual turn. The
`TUI cached agent` label is not an authorization or routing verdict.

History samples only cached entry types and timestamps. It does not read more
transcript rows, display their content, or verify persistence, completeness or the
context/compaction boundary. An empty cache says
`No cached entries; persisted history not verified`. Counts include audit rows,
not just human messages.

Sharing shows this connected account's preference for this DB, not aggregate
sharing or network health. The first account-held public key is not necessarily
the handle's signer. Its direct Active/Revoked and Read/Write/Admin record does not
resolve delegated authority. `No direct key record; delegated authority not
inspected` is not an access-denied verdict. Private keys, tickets, credentials and
raw query errors never enter these pages.

Routing and Sharing take dated local snapshots in the background on entry and
matching session-change notifications. A notification burst coalesces into one
follow-up read. History resamples when the tab cache changes. Scrolling does not
refresh anything. Leave/re-enter a category to refresh local preference changes
that have no session notification. Queries have a five-second overall deadline;
loading, unavailable, denied, malformed and failed reads are distinct from empty
results. A refresh clears old values rather than presenting them as current, and
switching sessions discards old responses. These are not atomic cross-peer views.

### Example: inspect a session and retry a failed read

1. In an open conversation, press `Ctrl+S`, then `4` for Routing and `Right`
   for Content. Example fields might read:

   ```text
   Session pin: local:small-model
   Resolution input: local:small-model
   Local resolved model: small-model
   TUI cached agent: alpha (cache, not routing verdict)
   ```

   Press `End` to read the guidance. To inspect via commands, press `Esc` and
   type `/agents` or `/agent room`, then `/model`. Do not use bare `/agent host`
   for inspection: without an argument it clears the host.

2. Reopen Settings and press `5` for History. A new tab can show
   `No cached entries; persisted history not verified`. For an independent read,
   leave Settings and use `/info`, `/print` or `/interrupted`. `/print` displays
   Message/Directive/Summary/Error rows, not every audit type. None of these
   commands proves that the TUI cache is complete.
3. Reopen and press `6` for Sharing. A disabled preference reads
   `Local sync preference: disabled (this account only)`; it does not mean other
   peers lost their historical access. If the preference cannot be decoded, the
   page instead shows:

   ```text
   Local sync preference: Failed to read source; diagnostic text withheld
   ```

   A timeout shows `Timed out reading local snapshot`. Neither error becomes a
   disabled preference, and reading the page does not create a key or repair data.

4. Leave/reopen Sharing to retry. For independent inspection, leave Settings and
   type `/sharing status` or `/sharing requests`. The latter inspects the source
   peer's request queue, not just this session. `/share` generates a ticket and
   changes serving; `/unshare` changes local serving. They are deliberate commands,
   not actions on this read-only page, and do not revoke existing peers' data.

### Example: session override, then peer inspection

1. In chat, type `/models`. The Models page opens with `Session` selected. Press `↓` to select an attached agent's row, then `Enter`; the picker title names that agent's scope.
2. Type to filter models and press `Enter` to apply one. You return to Models with a per-agent override for **this session only**. To back out instead, press `Esc` in the picker: you return to Models with no model change. Press `Esc` on Models to return to chat.
3. Open the session hub with `Ctrl+P` then `Enter`, then press `s` (or `Ctrl+S`). This opens **Peer**, not the highlighted session's Settings. Select Backends (key `2`) to inspect configured backends without editing them. Press `Esc` to return to the session hub, then `Esc` to return to chat. Merely browsing either scope does not write settings.

### Reading Settings details

#### Keys and pointer

| Input                        | Category focus                                                                                        | List focus                                                                                  | Content focus                                          |
| ---------------------------- | ----------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------- | ------------------------------------------------------ |
| `Up` / `Down`                | Cycle categories; wraps                                                                               | Select an entity or model scope; wraps                                                      | Read one wrapped line; clamps                          |
| `Right`                      | Enter a nonempty list, otherwise Content                                                              | Enter the body on Peer Agents/MCP; otherwise no-op                                          | No-op                                                  |
| `Left`                       | No-op                                                                                                 | Return to Category                                                                          | Return to the list, or Category on a static/empty page |
| `PageUp` / `PageDown`        | No-op                                                                                                 | No-op                                                                                       | Read a page, with one line of overlap                  |
| `Home` / `End`               | First/last category                                                                                   | First/last category                                                                         | Beginning/end of the body                              |
| `Tab` / `Shift+Tab`, `1`–`9` | Cycle/jump categories                                                                                 | Same, returning to Category                                                                 | Same, returning to Category                            |
| `Enter`                      | Enter a list/static body; Session Models opens its picker                                             | Peer Agents sets the selected agent's default model; Session Models opens its scoped picker | Peer Agents keeps that model action; otherwise no-op   |
| `Esc`                        | Return to the caller                                                                                  | Same                                                                                        | Same; use Left to leave only the reader                |
| Click an entity row          | Select it and focus List                                                                              | Same                                                                                        | Same                                                   |
| Click the body               | Focus Content without moving selection or reading position                                            | Same                                                                                        | Same                                                   |
| Wheel over list/body         | List: select three entities, clamped. Body: read three wrapped lines, clamped. Focus does not change. | Same                                                                                        | Same                                                   |

Action letters such as `a`, `d`, and `r`, and Defaults' `Ctrl+Up`/`Ctrl+Down`
reordering keep their existing selected-row targets. Prompts, pickers, diffs,
and approval input take precedence over the reader. A pending tool approval
shows the same request and buttons as chat at supported sizes, preserving any Settings draft and
reading position until it is answered. Wheeling or clicking a covered Settings
list cannot move its selection or the hidden chat.

#### Selection is not reading position

An agent's workers are decorative list rows, not selectable agents. In the
normal layout, a group that fits the list's row budget stays expanded.
Compact lists always summarize workers. A summarized agent row shows `[20 workers → details]` (with the
actual count). The existing body still contains every worker's fields.

When a body overflows, a pinned row identifies the selected entity and shows
its visible wrapped-line range, such as `DETAILS [1–14/131] · alpha`.
`DETAILS` is highlighted while Content owns the keys. Scrolling this body
never changes the selected agent/server or a model action's scope.
System prompts remain deliberately abbreviated previews, not full-prompt viewers.

There is one reading position. Changing the category or selected entity,
including a catalog replacement at the same index, resets it to the beginning;
leaving Settings resets it too. Focus changes and opening/canceling a model
picker or diff preserve it. Resizing rewraps the body and clamps the numeric
wrapped-line offset. It does not preserve a semantic text anchor or remember
separate positions for previously visited entities. A body that fits again
returns to its ordinary, unscrolled layout in normal Settings. Compact Content
keeps its pinned identity row. See [Small-terminal Settings](#small-terminal-settings).

#### Read an overflowing worker group

1. In an 80×24 terminal, open Peer Settings → Agents and select an agent
   `alpha` with twenty worker templates. Its row shows:

   ```text
   > [20 workers → details] alpha
   ```

   Shorter groups that fit still show their nested `└` rows.

2. Press Right to focus List, then Right again for Content. For short field
   values, the pinned row reads:

   ```text
   DETAILS [1–14/131] · alpha
   ```

   Use Down or PageDown to read. End exposes the final workers' model,
   spawn-depth, tools and prompt-preview fields; `alpha` remains selected:

   ```text
   DETAILS [118–131/131] · alpha
   ```

3. If the wheel seems inactive over the pinned row or a list header, move it
   into the body below the pinned row. Headers swallow wheel events; blank
   body cells still scroll. Move over the list only when you intend to select
   a different agent, which resets reading to Home.
4. Resize to 120×40. The same agent and focus remain selected; the visible
   range is remeasured and the offset clamps to the new last page if needed.
   Use Home to return to the first fields. Left returns to List; Esc returns
   to the session hub. Reading itself writes no settings.

### Adding an agent from Settings

In Session Settings → Agents, press `a` to open the add-agent picker.
Typing filters candidate names (case-insensitive substring); `↑`/`↓` selects,
`Enter` adds the highlighted agent, and `Esc` cancels without changing the roster.
The filtered selection remains the action target even when the list scrolls or
resizes. The wheel moves three candidates only over the picker's match rows;
background category/list clicks are ignored while the picker owns input.

For example:

1. With more candidates than visible rows, move down to the final candidate.
   The list scrolls to show `> candidate-29`; `Enter` adds that candidate,
   not a row from the previous visible page.
2. Type a filter with no matches. The picker shows `(no matches)` and `Enter`
   adds nothing. Reopen with `a`, or remove the filter with `Backspace` before
   accepting, or press `Esc` to cancel.

## Small-terminal Settings

Settings chooses its layout from the terminal's current width and height:

| Size                                                       | Layout                                                                |
| ---------------------------------------------------------- | --------------------------------------------------------------------- |
| Width ≥64 **and** height ≥14                               | Normal category rail, with list and body together on Agents/MCP.      |
| Width ≥40 **and** height ≥8, below either normal threshold | Compact: header, category breadcrumb, one content pane, status strip. |
| Width <40 **or** height <8                                 | Too-small message; no page or modal actions.                          |

Compact uses the [same navigation and reader](#reading-settings-details), not a
separate selection. The breadcrumb shows the category, ordinal and focus:
`‹ Agents 1/9 ›  LIST`. Click `‹` or `›` to cycle categories; click the category
label to focus Category. Tab, Shift+Tab and number keys still work.

Peer Agents/MCP show the list until Content owns focus. Right replaces it with
the selected entity's body; Left restores the same list selection and window.
Only the visible pane receives clicks or wheel events. Breadcrumbs, headers
and the status strip swallow the wheel. Static and empty pages use the full
content slot. Lists prioritize selected rows over decoration; Models drops
explanatory continuation rows without changing the selected model scope.

Resizing preserves focus, selection and drafts. A visible body rewraps and
clamps its numeric reading offset before drawing. Below 40×8, Settings and its
open modals are hidden without discarding their state. Typing, navigation,
scrolling, actions, submissions and confirmations are paused. Esc backs out
of the current modal (denying an approval), or leaves Settings when no modal
owns input. Ctrl+C still quits. Resize back to resume before submitting.

### Resize while reading

1. Open Peer Settings → Agents in an 80×24 terminal. Select `alpha`, with
   twenty workers, then focus List and resize to 40×8. The breadcrumb and
   summarized row read:

   ```text
   ‹ Agents 1/9 ›  LIST
   > [20 workers → details] alpha
   ```

2. Press Right. The list disappears and the breadcrumb reads
   `‹ Agents 1/9 ›  READ`. Down/PageDown reads the body; End reaches its
   final fields. At 40×8, the pinned identity leaves four reading rows,
   so longer worker blocks take multiple pages. Left returns to `alpha`
   in the list; it does not change the model action's target.
3. Resize to 39×7. The page is replaced by:

   ```text
   Peer Settings
   Too small: need 40×8
   Resize or Esc back
   ```

   Enter and action keys do nothing. If a prompt or picker was open, its
   draft/filter remains intact; nothing is submitted invisibly.

4. Resize back to 40×8 or 80×24. The same owner and selection return; the
   visible reader's offset clamps to the new wrapping. Use Home to start
   reading again, or Esc to cancel/return to the caller.

## Choose a reply with `/branch`

In a path-format Session, `/branch` lists settled assistant replies. `[tip]` marks the latest settled reply in each path and `[viewing]` marks yours. Use ↑ and ↓ to move, Enter to view the selected reply, or Esc to return without switching. The transcript ends at that reply and excludes sibling paths. Browsing does not submit a message or create a branch.

The TUI remembers explicit selections by config profile and Session in its local state directory. Opening the same Session in a different profile does not switch that profile's view. If there is no bookmark, the TUI can pick the only settled tip. It asks instead when there is a choice, or when a bookmark can no longer be read. A local bookmark never grants access to a reply.

The production writer is disabled. You cannot opt a Session into this format from the TUI or send from these views; a draft is retained if you try. Existing Sessions, including bridge Sessions, are still linear. `/branch` never makes a new Session or a quoted copy; see the [separate-chat `/fork` design](../design/chat_paths.md#four-trips-from-the-keyboard) for that distinction.

### Walkthrough: inspect both replies in the same Session

This example uses a disposable path-format fixture. In `outing`, “At ten” and “Take the cedar trail” are two continuations of “Take the bus or walk.”

1. Open `outing` from the hub, then type `/branch`. Look for `At ten [tip]` and `Take the cedar trail [tip]`. Moving the highlight or pressing Esc doesn't change the conversation.
2. Open the picker again and press Enter on `At ten`. The transcript shows the bus answer, not the trail answer. Close the tab and open the same Session again: the bus answer is still selected in this profile.
3. If the saved reply is missing, the composer reads `Choose a reply with /branch`. Open the picker and choose one of the available replies; Enter on a draft before selecting reports `Reselect a reply with /branch — draft not submitted`.

## Named Sessions

Give sessions human-friendly names instead of opaque IDs:

```text
/name daily-standup
```

Named sessions can be referenced anywhere a session identifier is accepted:

```text
/join daily-standup
```

The name appears in the status bar, session hub, and `/info` output. Names must be unique across all sessions. Use `/name` (with no argument) to clear the name.

### Metadata edits need readable stored state

Session metadata edits, including `/name`, `/model` and agent/settings changes,
first read all existing metadata. A storage failure or malformed field refuses
the whole edit, even if it targets another field. Missing fields are allowed;
unreadable fields are not treated as empty or reset to defaults.

This also applies to bridge participation settings and runtime, agent and job
metadata updates. On a transport failure, restore the connection before editing
again. Malformed stored metadata stays write-blocking; reopening the TUI or
retrying another edit does not repair it. There is no automatic reset policy.

## Session Descriptions

A description is one short line that helps you recognize a session while browsing. The [name](#named-sessions) is a unique handle you type (`/join planning`); the description is free text you read. It appears beneath the session's row in the [session hub](#session-hub) and as a `Description:` line in `/info`.

| Command               | Effect                                                     |
| --------------------- | ---------------------------------------------------------- |
| `/description <text>` | Set or replace the description                             |
| `/description`        | Clear it (as bare `/name` clears the name)                 |
| `/info`               | Show it, after `Name:`; no line when none is set           |
| `!chaz description …` | The same commands from a Matrix room attached to a session |

What to keep in mind:

- **It is for people, not models.** A description is never a system instruction, never a compaction summary, and never part of any model request. Agents cannot read or change it and get no tool for it, so describing a session costs no tokens and cannot steer a reply.
- **It is not an identifier.** It need not be unique, and `/join`, `--session` and other session references never match it. Setting or clearing it leaves the name and its lookups untouched.
- **It travels with the session.** It lives in the session's own metadata, so every peer that syncs the session sees the same text. Older sessions simply have none.
- **Writing it needs write access.** The edit is signed with your key on that session; a participant holding only read access is refused and the stored text is unchanged.
- **Input is checked, not rewritten.** Surrounding whitespace is trimmed. Text must be a single line of at most 200 characters, with no newlines, tabs or other control characters; anything else is refused and the previous description stays.

It is set by hand today. Extensions may set it through the same validated, permission-checked path the command uses.

### Walkthrough: describing a session

1. Open the session you want to describe, here one named `planning`, and set a description:

   ```text
   /description Q3 budget review with finance
   ```

   The transcript shows:

   ```text
   Session description set: Q3 budget review with finance
   ```

2. Check it with `/info`. The description follows the name:

   ```text
   Session: <session DB id>
   Name: planning
   Description: Q3 budget review with finance
   Agent: chaz
   ```

3. Press `Ctrl+P` then `Enter`. The hub row shows the description on its second line, dimmed, and cut short with `…` when the pane is narrow:

   ```text
   +--[ Sessions ]-------------------------------------------+
   |                                                         |
   | > + New session                                         |
   |                                                         |
   |   "planning" * [tui] chaz • 2h ago                      |
   |     Q3 budget review with finance                       |
   +---------------------------------------------------------+
   ```

4. A description that is too long, or that spans lines, is refused and the old text stays. From a script:

   ```text
   $ chaz cmd --session planning "/description $(printf 'x%.0s' {1..231})"
   Error: Failed to update description: Description is 231 characters; the limit is 200
   ```

   Shorten it and run `/description` again. A pasted multi-line description reports `Description must be a single line without control characters`.

5. Clear it with a bare `/description`:

   ```text
   Session description cleared.
   ```

   The hub row returns to a blank second line, `/info` drops the `Description:` line, and the name `planning` still works with `/join`.

## Model Picker

Pick a model for a specific scope — the whole session, or one agent in this session. `/models` opens Session Settings → Models, where each row is a scope you can edit:

```text
+--[ Models ]----------------------------------------------------+
|                                                                |
| > Session         claude-opus-4-7                              |
|       resolves to claude-opus-4-7                              |
|                                                                |
|   Per-agent overrides                                          |
|   chaz            (uses session pin)                           |
|   researcher      openai/gpt-5-mini                            |
|                                                                |
|   Enter — open picker for selected scope                       |
+----------------------------------------------------------------+
```

- **`Session`** (row 0) — the session-wide pin (`SessionMeta.model`, what `/model <id>` writes). Every agent uses this unless its own row sets an override.
- **`<agent>`** — per-agent override for that agent (`SessionMeta.agent_models[name]`, what `/model <agent> <id>` writes). Falls back to the session pin when unset.

`↑` / `↓` (or click) selects a row. Overflowing Settings lists keep the selected row visible. Defaults, Session Agents, and Models reserve room for their footer hints when space permits; in a short pane, selectable rows take precedence over hints. `Enter` opens the picker locked to that row's scope:

```text
+--[ Search models (143) ]----------------------------------------+
|   > _                                                          |
+-----------------------------------------------------------------+
+--[ Pick model — researcher ▼ ]---------------------------------+
|   MODEL                              IN     OUT   CACHE   CAPS |
|   ▸ anthropic/claude-opus-4.7      $15.0  $75.0    $1.5   V    |
|     openai/gpt-5-mini               $0.40  $1.6     —     V    |
|     ...                                                        |
+-----------------------------------------------------------------+
| type to filter | ↑↓ PgUp/Dn Home/End | Enter select | ...      |
+-----------------------------------------------------------------+
```

The title names the scope you're editing. The picker pulls the live OpenRouter catalog (cached 24 h, refresh with `Ctrl+R`) and merges it with the models declared in your YAML `backends:` so favorites stay pinned at the top. Each row shows input / output / cache-read prices in $/Mtok plus a capability badge: `V`ision (image input), `A`udio (audio input), `M`ovie (video input), `I`mage-gen (image output), `S`peech (audio output).

Typing in the search box does fzf-style fuzzy matching across model ids and capability labels — `vision` filters to vision-capable models without a separate UI; `claude opus` finds Anthropic's top tier across providers.

`Enter` writes the highlighted model to whichever scope the picker is locked to and returns you to the Models page. The scope is set when you open the picker — there's no in-picker scope switching; pick a different row to edit a different scope.

A catalog refresh keeps the same model highlighted even if it moves. If it disappears from the results, use the arrow keys or click a row to highlight a model before confirming.

| Key                   | Action                                              |
| --------------------- | --------------------------------------------------- |
| (typing)              | Append to fuzzy-search query                        |
| `↑` / `↓`             | Move cursor in the filtered list                    |
| `PageUp` / `PageDown` | Jump 10 rows                                        |
| `Home` / `End`        | Jump to first / last row                            |
| `Enter`               | Apply the highlighted model to the picker's scope   |
| `Ctrl+R`              | Force-refresh the catalog (bypass the 24 h cache)   |
| `Ctrl+U`              | Clear the search query                              |
| `Esc`                 | Dismiss without changing anything; return to Models |

There is no global key binding for `/models` — terminals without the keyboard-enhancement protocol can't distinguish `Ctrl+M` from `Enter`, which made any natural binding unreliable through `tmux + ssh`. Type `/models` to open. The same limitation is why a draft line break is bound to `Alt+Enter` rather than `Shift+Enter`: only terminals that negotiate the enhanced protocol report the `Shift`, which is also accepted where it arrives.

## Live turn activity

| Display                            | Source                            | Clears when                                                       |
| ---------------------------------- | --------------------------------- | ----------------------------------------------------------------- |
| `thinking...` in the messages area | Unexpired executor per-turn start | The attempt completes (including errors) or its heartbeat expires |
| `running <tool> · Esc stop`        | Local tool execution name         | The call returns, fails, times out, or is cancelled               |
| `_agent_ acknowledged turn`        | Historical Ack entry              | Never a live indicator; remains in history                        |

The TUI watches the shared session database, not its own submitted-message state.
A remote executor's start and completion arrive through sync, so a tab opened
mid-turn shows the same indicator. A crashed executor cannot leave it visible
forever: without a heartbeat, the TUI clears it within 45 seconds, checked
on its five-second refresh. The runtime's ownership of the session is not a
turn claim; an idle session shows no activity. An interrupted turn requires
`/interrupted` and an explicit `/retry` before another attempt can start.

An embedded TUI also shows the name of a tool while it is actually running in
that tab. The name is transient: it is not a transcript row or a streamed
model response. Client, Worker and Job observers use the shared session view
instead of the embedded executor's live label.

1. In an embedded TUI, send a request that uses a slow tool. When it starts,
   the composer can read `> running shell · Esc stop` (approval, if required,
   comes before execution).
2. Press `Esc` to stop it. The live label disappears, while any settled
   transcript entries remain. If no tool is running, use `thinking...` to
   distinguish an active turn from an idle conversation.

For example, after sending `@chaz:example` a question in a shared Matrix room:

1. Open that session in the TUI. During the executor's turn, the bottom of the
   messages area shows `thinking...` even though the prompt was not typed here.
2. After the reply, `thinking...` disappears; an older `chaz acknowledged turn`
   line may remain as history. On an error it also disappears.
3. If the executor exits before completion, `thinking...` clears after the
   heartbeat expires. `/interrupted` then lists the interrupted request;
   `/retry <request_id>` starts a new claim after you decide retrying is safe.

## Responsiveness and background refresh

The TUI draws cached state and handles local input independently of backend
work. Enter accepts an action into an ordered queue; it does not wait for a
session read, command, or message write. Settings opens from cached metadata,
and opening a stored session leaves the hub usable while its data loads.
Each tab owns its transcript, name/models, extension strip and live-turn count.
A completion addresses the requesting tab incarnation, never whichever tab
happens to be focused. Closing and reopening a tab cannot apply its old results.
A delayed open does not take focus after newer local navigation. Ordinary opens
resolve their destination before installing observation: `/join` to an open
tab reuses its live approval receiver. New destinations finish observation
setup before reading their initial transcript and exposing their composer.
A newly opened tab starts from a database snapshot and keeps observing later changes.
Jobs opened from either Jobs or the hub remain authorized observers, never ordinary execution sessions.

Transcript, metadata, telemetry and steering use the Verified Session snapshot
delivered by the database, with current access checked separately. The callback
reads that snapshot without waiting for a frame. If writes arrive faster than
the terminal can draw, it can skip intermediate views and show the latest one.

The hub joins its peer-local catalog (aliases, origin and closed state) with
Session metadata. It observes only visible rows without an open tab, and those
observations never load a transcript. The model and context limit use the last
applied Session and Agent DB views. These databases update independently.
Configured windows and agent caps still apply. Operation results report success
or failure without overwriting persisted display values.

| Trigger / display                      | Behavior                                                                          |
| -------------------------------------- | --------------------------------------------------------------------------------- |
| A database changes                     | Apply its latest delivered snapshot in the background, even while idle            |
| Every five seconds                     | Age retained activity; check service health and retry failed reads                |
| `⟳ refreshing (cached)`                | A read is pending; displayed data is the last successful read                     |
| `⚠ refresh failed`                     | That read failed; last-good data remains, even if another read succeeds           |
| `⚠ agent config stale`                 | Reading agent settings failed; the last accepted values remain visible            |
| `action(s) pending`                    | Accepted backend actions execute in order, one at a time                          |
| Queue full or backend disconnected     | New backend actions are not accepted; composer/prompts stay editable              |
| `Write still pending; outcome unknown` | A deadline warns, but does not cancel, retry or advance past the write            |
| Quit with unfinished actions           | Esc (without popup), Ctrl+C and `/quit` warn first; repeat to abandon queued work |

### Cached is not confirmed

The first quit with pending work shows a top-of-screen `Quit again to exit`
warning in every mode, including Settings editors, model selection and overlays.
Drafts remain intact and visible; a second explicit quit confirms exit. An open
completion popup still consumes the first Esc without arming quit.

Reads run off the terminal thread. A slow snapshot can be marked overdue while
its read finishes, without tearing down a working connection. Closing a view
discards its observation; an already-started native verification read can finish
without writing into a replacement view. A failed read leaves last-good data
visible. Readable activity or status can advance at the same frontier without
hiding a transcript error. A catalog failure retains prior rows and reports
the stale catalog separately.

Writes are different. A transport failure, timeout or cancellation cannot prove
that a message or command did not commit. The TUI never automatically retries
an accepted action. A slow write stays owned and later accepted actions remain
queued behind it. Errors report an unknown outcome rather than success; check
persisted state before deciding to resubmit. Unconfirmed accepted input is kept
and reported after terminal restoration on exit. Queued actions abandoned by
an explicit exit were not started; a started write may already have effects.

On an actual service disconnect, the TUI keeps the cached view and draft. Once
accepted actions settle, it tears down the old runtime and reconnects through
the normal connector using the same configured login and execution role.
Successful recovery reopens the same session IDs and refreshes their caches;
it does not replay submitted messages or commands. Handle reopening is separate
from hydration: a failed transcript read retains cached history while status can
refresh independently. A tab that could not reopen retries on the healthy runtime
without restarting other tabs. That tab refuses backend writes until its handle
is available, but its cached view and draft remain usable. Admission/reconnect
notices clear on acceptance, completion or recovery; unresolved write outcomes
remain visible independently. A slow health read alone is not grounds to
replace a runtime. Configuration/login errors are displayed, not retried
indefinitely.

Pending keypresses and wheel notches are handled in order, but can draw as one
frame. Pointer motion is ignored without redrawing. Rendering reuses wrapped
transcripts until they change and draws the visible rows rather than rebuilding
all history for each keystroke.

### Walkthrough: a slow backend, then a lost connection

1. In a conversation, submit a message and keep typing a second draft. The
   first action may remain pending while the second draft and local scrolling
   stay usable. Open Settings with Ctrl+S, or the hub with Ctrl+P then Enter; browsing cached
   data does not wait for the first write. If the write remains slow, the status
   reports:

   ```text
   Write still pending; outcome unknown. Not cancelled or retried; later actions remain queued
   ```

2. If a refresh fails, the transcript/name/status do not become empty. The bar
   shows `⚠ refresh failed`. An actual service disconnect reports:

   ```text
   Backend disconnected — cached data is stale; reconnecting after accepted actions settle. No writes replayed
   ```

   New backend submissions are refused while disconnected, but the existing
   draft remains editable. Do not assume a previously submitted message failed
   to commit just because the service went away.

3. When the service returns, the same views refresh and the draft survives.
   The disconnect notice clears; `⟳ refreshing (cached)` remains while a read
   is pending. If only transcript hydration fails, `⚠ refresh failed` and the
   cached transcript remain even after the extension status becomes fresh.
   A later successful read clears that read's error without replaying a write.

   Check the transcript or persisted command result before explicitly retrying
   any unconfirmed action. If you instead exit while work is pending, the first
   quit request warns; repeating it restores the terminal and reports queued
   versus potentially committed work, including unconfirmed accepted input.

## Entry Types

The TUI renders different entry types with distinct styles:

| Type       | Appearance                             | Description                                                    |
| ---------- | -------------------------------------- | -------------------------------------------------------------- |
| Message    | **Bold colored sender** + content      | Chat messages from users and agents                            |
| Directive  | **Bold sender (directive):** + content | Task instructions (from spawn_agent / spawn_worker, scheduler) |
| Ack        | Dimmed "_agent_ acknowledged turn"     | Historical audit entry; not live activity                      |
| ToolCall   | Dimmed `> tool_name(args)`             | Agent invoked a tool                                           |
| ToolResult | Dimmed `< tool_name: output`           | Tool returned a result                                         |
| Error      | Red `ERROR sender: message`            | An error occurred, or a turn was stopped                       |
| Cancel     | Dimmed `⏹ stop requested by sender`    | A participant asked the running turn to stop                   |

Senders are color-coded: agents in magenta, users in cyan, system in yellow. Green is the UI accent, not the agent sender color.

## Stopping a Running Turn

Press `Esc` while a turn is running, or send `/stop`.
The live activity line shows `thinking... Esc stop · Ctrl+C quit`.
Overlays and the completion popup dismiss on the first `Esc`; press it again to stop.
`Ctrl+C` quits, including while the agent is busy.

The frontend writes a `Cancel` event into the session with the active request and attempt IDs.
The executor observes that event through the ordinary session-write path, then interrupts its model call, approval wait, or tool execution.
The frontend does not abort the executor task itself.
A synced client uses the same event path; Matrix exposes it as `!chaz stop`.

The event targets only the attempt visible when you ask to stop.
Delayed or repeated events cannot stop a later turn, including a retry of the same request.
When no active attempt is visible, `/stop` returns `No running turn to stop.` without recording an event.
Queued requests are not cancelled.
Other sessions and already-started child sessions keep running; stop those from their own session.
Session write permission is required, and the executor ignores agent-authored or malformed stop events.

Every recorded native tool call gets a result, including calls in the batch that had not started: `Tool execution cancelled by user`.
The completed attempt has a terminal cancellation record and a visible agent `Error`: `Stopped: the turn was cancelled at the user's request.`
It retains usage from completed model calls for `/costs`, and does not produce a final reply.
If transcript persistence fails, the attempt remains interrupted rather than claiming a successful stop.

On Unix, stopping a native shell call kills its process group, including ordinary descendants.
Completed side effects are not rolled back, partial shell output is not recovered, and descendants that deliberately escape the group are outside this cleanup.
The executor must have the session registered and receive its synced event before it can stop remote work.
Matrix acknowledges the command but does not post the local terminal `Error` to the room.

### Walkthrough

1. Ask for slow shell work and approve it with `y`:

   ```text
   user:
     run sleep 20, then tell me it finished

     ▸ shell {"command":"sleep 20"}
     thinking... Esc stop · Ctrl+C quit
   ```

2. Press `Esc`, or send `/stop`. With a popup open, dismiss it first.
   The shell stops and the transcript shows:

   ```text
   system:
     Stop requested for the active turn.
     ⏹ stop requested by user
     ✗ shell Tool execution cancelled by user
     ERROR chaz: Stopped: the turn was cancelled at the user's request.
   ```

3. Send another message. The earlier event cannot target this new attempt:

   ```text
   user:
     never mind, just say hi

   chaz:
     Hi!
   ```

4. If you send `/stop` after the reply, nothing is running to stop:

   ```text
   system:
     No running turn to stop.
   ```

   Send the next message normally; there is no stop event to clear.
   Bare `Esc` while idle still quits the TUI.

## Tool Approval

The scrollable panel shows only the approval request's redacted arguments, not
the transcript or files from disk. Use `↑` / `↓`, `PageUp` / `PageDown`, or the
wheel inside the panel to read longer commands and edit previews; the decision
row stays fixed. Escape and truncation notices apply to the preview, not the
command it represents. Deny or stop if the visible request is insufficient.

When a local turn needs approval, the TUI waits for the focused prompt to appear and drains queued input before accepting a decision. It does this again when it shows a confirmation code or reveals the prompt after a popup closes. A new request or tab cannot inherit the previous choice. Enlarge the terminal if a button is missing. In chat, existing drafts keep keyboard focus: finish editing or click a visible button.

Some terminals report held keys and unmarked paste as ordinary typing. A fresh code makes accidental keyboard approval less likely; it cannot prove who typed it. Marked (bracketed) paste never answers an approval. Clicks act directly, so check the button before clicking.

1. Ask a local agent to run a tool that requires approval. Wait for the review panel, for example:

   ```text
   Tool approval (high)
   Tool: shell (high)
   Command: ls -la
   [y] approve   [n] deny   [a] approve all
   ```

2. Review the arguments. Press `y` and look for a line like `Approve: type 4827`. Type the digits on your screen without pressing Enter. For the rest of the turn, `a` instead shows `Approve all: type 6139` with its own code.
3. If you mistype a digit, the buttons return without approving. Select the action again and use the new code. Press `n` to deny without a code.
4. If the terminal says `Approval: resize to review`, enlarge it before making a decision. To stop instead, press `Esc` in chat or send `/stop`. A cancelled approval cannot answer a later tool call.

### Approval from a headless session

With `execution: client`, the TUI reads the executor's session results; it does not become an approval channel for the daemon. If the executor has no approval channel or loses it before a decision arrives, the tool does not run. This is neither a user denial nor a prompt timeout.

1. Open a headless session in the client TUI and ask the agent to run a tool that requires approval, such as `import_session_messages` when it is not auto-approved.
2. If the session has no approval channel, the transcript shows the failure without opening tool details or waiting for the agent to explain it:

   ```text
   ✗ import_session_messages: no approval channel available
   ```

3. If you want to approve that operation, make the request on an approval-capable surface, such as a local-execution TUI session. Its inline prompt lets you approve the new call; the original one did not run.

## Testing the terminal lifecycle

Contributors can run `nix develop .# -c just tui-pty` on Linux with `uv` available.
This drives the real TUI under a narrow PTY with a disposable database and a
loopback stub backend: Unicode input, final reply rendering, resize, Esc and
/stop during a blocked model call, overlay/completion-first dismissal, pending
approval and native shell cancellation, next-turn recovery, and Ctrl+C quit
while busy with terminal restoration.
It also checks that missing output fails on both early exit and timeout, and
that children are reaped.

It also stops a disposable IPC owner while Enter, Settings and hub actions
are pending, verifies ordered commands and cache/draft retention across an
actual service stop/restart, and exercises read timeout/panic under a controlling
PTY without losing terminal ownership. This complements the widget and executor tests; it does not exercise
production providers or assert rollback of effects or cancellation of durable
child jobs.
See `dev/tui-pty/README.md` for isolation details and failure artifact locations.

## Jobs: observe without taking over

`/jobs` (or `Ctrl+G`) opens the local Jobs monitor. It follows the Agent DB's
stable per-executor references, then reads the job Session DB for attempt and
result evidence. Opening Jobs discovers sources across locally hosted Agents,
not just the Agents loaded at startup. A projection row is discovery, not
execution authority.

Local v1 requires **existing Write authority** on the observed databases;
Admin is also supported, but not required. This includes the Agent/executor
sources and job sessions. The observer UI does not execute jobs, but it does
not accept Read-only credentials even when Eidetica can read the underlying
records with Read.
Chaz never upgrades a key, grants access, or substitutes a privileged credential.
A delegated service session whose native Write query is unsupported also stays
explicitly unavailable; the monitor does not guess its authority.

| Existing authority | Local-v1 behavior                                       |
| ------------------ | ------------------------------------------------------- |
| Write or Admin     | Observe; steer only an active attempt within its limits |
| Read only          | Explicit insufficient-permission outcome                |
| Unauthorized       | Refuse access; a row or job handle grants nothing       |

| Control                         | Action                                                                |
| ------------------------------- | --------------------------------------------------------------------- |
| `↑` / `↓`                       | Select an ancestry node and preview its task, activity and result     |
| `Enter`                         | Open a job in an observe-only conversation tab                        |
| `PgUp` / `PgDn`, `Home` / `End` | Read the selected task or its diagnostics                             |
| `d` / `F2`                      | Toggle technical details in Jobs (IDs, source errors, wait deadlines) |
| `F2` in a job tab               | Toggle observer/input identifiers and diagnostics                     |
| `r`                             | Refresh the overview without registering an executor                  |
| `Esc`                           | Return from the overview                                              |
| `Ctrl+G`                        | Toggle between chat and Jobs                                          |
| `Ctrl+W`                        | Close the current tab; the resident job continues                     |
| Job composer                    | Publish authenticated input for the same attempt's next model call    |

### Read tasks first, inspect identifiers when needed

The tree uses task titles, preserves ancestry and sibling order, and highlights
the selected row in bold. Its second line names the recorded status and Agent.
The header counts only jobs in the executor projection; **Context** rows
(originating conversations and references outside that projection) have a separate count.
The wrapped count line partitions those jobs by recorded evidence, not process liveness:

| Count               | Evidence in the snapshot                                                                 |
| ------------------- | ---------------------------------------------------------------------------------------- |
| pending             | Request awaiting acceptance                                                              |
| queued              | Accepted, no start recorded                                                              |
| activity recorded   | Executor reported active or recent activity, without an unfinished wait for that attempt |
| child wait recorded | Same activity evidence plus at least one unfinished `job_wait` for that attempt          |
| uncertain           | Started, without recent activity evidence                                                |
| interrupted         | Executor explicitly reported an interrupted attempt; inspect before retrying             |
| finished            | Completed, failed or rejected                                                            |
| unavailable         | Missing status or unreadable source, even if the projection retains an old status        |

Only nonzero groups are shown, leaving room for inspection on small terminals.
Each job contributes once; multiple wait records do not multiply the job count.
Context references are excluded even if they have job status or waits.
A completed job says **Completed**, not “claimed.”
Missing data says **Unavailable**, not “no jobs.”
The selected task repeats its full recorded status and **Counted as** group in the
scrollable body, so a clipped row or heading does not hide the distinction.

Wide terminals show the tree and selected task side by side. Below 110 columns
they stack, leaving the detail pane the larger share. The detail starts with
the task, parent/children, recorded waits and terminal result, then recent
activity. Long tasks wrap; `PgUp`/`PgDn` read them without moving the tree
selection. `Home`/`End` jump to either end. `d` switches to IDs, executor/source
diagnostics and full recent records; press it again to return to the task.

**Started · recent activity** means activity was recently recorded, not that the
job is proven running. **Started · status uncertain** has no such recent evidence.
Wait labels come from entered, bounded `job_wait` calls, not model intentions.
**Wait recorded (unfinished)** is persisted evidence, not proof the execution is
still waiting, even if the deadline has passed. **Started · child wait recorded**
distinguishes that evidence from other recent activity; it does not assert that
the child is still running or blocking the parent. Finished waits and waits from
earlier attempts remain inspectable but do not change the activity count.
A start without recent activity stays **uncertain**, even with unfinished waits.
The count line describes the retained snapshot, not elapsed-time reclassification;
press `r` for a new observation. No bucket is an “executing now” count.
The freshness line shows snapshot age or a stale refresh failure;
unavailable sources stay visible. No progress, ETA or heartbeat is invented.
This view does not fetch remote databases or request access automatically.

Opening a job does not start work, adopt a runtime, or append another ordinary
turn. The tab follows persisted messages and tool activity. Job-local settings,
retry, cancellation and approval-policy changes are unavailable here.
Closing a tab or the client does not cancel the job or discard published input.

Jobs uses the same [background boundary](#responsiveness-and-background-refresh)
as ordinary conversations: selection, diagnostics, cached scrolling and drafts
stay local while refreshes or accepted actions run. Overview refreshes coalesce;
opening an observer and publishing steering use the ordered action queue.
Pending work and exit confirmation remain visible in both Jobs and observer tabs.
Reconnect reopens job tabs as observers, never as ordinary executing sessions.

### Steering an active turn

Chat and Jobs use the same next-call input path. A finished Job stays
view-only and cannot change the result already delivered to its parent.
A Job tab is still an observer, not another executor or a way to change its
tools, grants or limits.

| Control / display             | Meaning                                                                         |
| ----------------------------- | ------------------------------------------------------------------------------- |
| `Enter` while busy            | Publish steering for the observed active attempt                                |
| `Enter` in idle Chat          | Start an ordinary turn if still idle; otherwise steer the sole eligible attempt |
| `Alt+Enter`                   | Insert a newline; do not submit                                                 |
| `> next-call input`           | The composer is targeting a started turn                                        |
| Gray input body below history | Published or selected, but not yet incorporated                                 |
| Normal user text in history   | Incorporated in a model request after its projection and budget checks          |
| `F2`                          | Inspect request/attempt IDs and receipts, including inputs already promoted     |
| Finished Job composer         | View-only; sending cannot reopen the job                                        |

When an idle Chat submission reaches the front of the action queue, the TUI
checks the session again. If it is still idle, the text starts an ordinary
turn. If exactly one eligible attempt has started, the text goes to that
attempt as steering, not as a follow-up turn. If more than one attempt is
eligible, the TUI refuses the send rather than choosing between them.

The executor finishes the current model response and **every tool in its native
batch** before taking steering. It takes **all pending inputs together**, in
publication order, not UUID or timestamp order. Concurrent publications with
no causal order use the database's canonical entry order. Tools and approval
waits are not interrupted. Tool-free turns use the same boundary. A final text
or silence decision becomes provisional if input was accepted before closing;
the same attempt continues before publishing its terminal result.

The whole pending body is gray. Acceptance alone does not promote it. After
required context projection, budget and native replay checks, the host records
incorporation before invoking the backend. That moves the input into normal history after
the preceding assistant/tool exchange and before the next assistant reply.
Intermediate assistant text stays visible. Refresh and reopening reconstruct
that order from durable boundaries, not the time you typed the input.

Incorporation is a **local** fact, not proof that a remote model received or
understood anything. Receipts distinguish `Queued · published, awaiting
acceptance`, `Accepted · awaiting next call`, and `Accepted · dispatch recorded
for call N; inclusion unconfirmed`. `Included · call N returned` means a response
to that request was observed. `F2` retains those diagnostics after promotion.
A backend failure can leave promoted text with an uncertain receipt; it is not
silently replayed into a new attempt. A projection or budget refusal leaves
unincorporated text gray and reports `Not applied` when the attempt ends.

Closing a tab does not discard published input. A lost publication
acknowledgement retains the request ID for the client lifetime, including tab
close/reopen and reconnect. Resending the same text retries that ID against
its original attempt; different text is refused until the publication is
resolved. A definite pre-publication refusal recovers the text without
retaining an uncertain ID. A send captured while busy keeps the observed
attempt as its target: if that attempt closes or is retried before a new
publication, the input is refused, not redirected or turned into an idle
follow-up. Inspect the outcome, then explicitly resubmit if you still want
it. A completed Job cannot accept that resubmission.

Completed supported attempts preserve steering in later Chat context within
the normal history budget. Chat Completions and Responses use the same steering
boundaries. Responses retains the original native assistant items and paired
function outputs around steering, including after reopening or wait recovery;
it does not replace them with the displayed text. A valid checkpointed `job_wait` restores already
incorporated input in place and drains newly pending input after the wait's
paired result. Only that observation resumes; earlier model calls and tools do
not run again. Other interrupted attempts require explicit retry, which does
not adopt their unconfirmed steering. Stopping while a steered call is in
flight leaves its receipt uncertain. Later Chat context excludes that
unconfirmed input but keeps earlier observed text and paired tool exchanges. No exactly-once external-effect guarantee
is implied.

Upgrade every executor, client, transport peer and history consumer sharing
a session **before** enabling these writers. Older tolerant readers preserve
the new records but cannot display promoted text, replay that attempt's
structured context or resume its checkpoint. Older executors do not consume
Chat steering. There is no automatic peer negotiation; upgrade an old reader
rather than rewriting history. See the [reader-first upgrade contract](../architecture/sessions.md#reader-first-wire-compatibility).

### Walkthrough: busy Chat and recovery

1. In Chat, send `Compare the two formats`. While the agent is busy, type
   `Use a small example`, press `Alt+Enter`, type `Show the trade-off`, then
   press `Enter`. The pending area shows both lines in gray:

   ```text
   Input 1 · Queued · published, awaiting acceptance
   Use a small example
   Show the trade-off
   ```

2. Send another steering message before the next boundary. The current
   response and full tool batch finish first. All pending messages then appear
   together as normal user text, followed by the assistant's continuation.
   There is no separately scheduled follow-up turn. Press `F2` while that
   response is in flight to inspect `Accepted · dispatch recorded for call 1;
inclusion unconfirmed`. A returned response changes the receipt to
   `Included · call 1 returned`. Call numbers are illustrative.

3. Close and reopen the tab. The provisional assistant text, promoted input
   and continued answer still appear once, in that order. Idle Chat can now
   accept an ordinary new turn.

4. If you press `Enter` in idle Chat while an earlier action is still
   pending, another turn can start before your send runs. With one eligible
   attempt, look for your text in gray with the receipt
   `Queued · published, awaiting acceptance`. This confirms publication for
   that turn, not that the executor or model has consumed the text.
   If multiple attempts are eligible, the TUI reports
   `No unambiguous recent started attempt; input not published, no automatic replay`.
   Recover your text and check which turn is active before resubmitting.

5. If the attempt you saw while busy finishes before your queued publication
   runs, the action fails with `Input refused before publication` and recovers your text. It
   has not scheduled another turn. Read the final answer before pressing
   `Enter` again in idle Chat. If instead acknowledgement was lost, inspect
   persisted receipts and resend the **same** text to resolve the existing ID,
   rather than creating duplicate input.

6. If a required context projector refuses the continuation or its input
   exceeds the budget, the body stays gray with `Not applied`. A backend
   dispatch failure instead can leave normal-colored text with `Uncertain` in
   `F2` details. Neither outcome is confirmation of remote delivery or a reason
   to replay automatically. Recover the text and make an explicit next action.

### Walkthrough: account for a parent and child

1. In a disposable local setup with existing Write authority, submit a parent
   job that spawns a child and enters `job_wait`. Open `/jobs` and press `r`.
   If the snapshot contains recent parent activity, its unfinished wait and a
   queued child, the header reads `2 jobs · 1 context` (the originating chat).
   The count line reads:

   ```text
   1 queued · 1 child wait recorded
   ```

   These values are an illustrative snapshot, not guaranteed scheduling order.
   Select the parent: `Started · child wait recorded` and
   `Counted as: child wait recorded` distinguish it from the queued child.
   Its preview names the child under `Children` and `Wait recorded (unfinished)`.
   `Enter` opens the parent's transcript without acquiring execution.

2. Return to Jobs after both jobs finish and press `r`. The same two jobs now
   contribute to `2 finished`; the originating chat remains context. Old wait
   records remain inspectable but do not turn a finished job back into a wait.
3. If refresh fails, `Stale · refresh failed/timed out` leaves the old counts
   visible, not a new claim about execution. Restore the disposable service
   connection and press `r`. A readable start with no recent activity counts
   as `uncertain`, not active; an unreadable job counts as `unavailable`, not
   queued or finished merely because its projection retains that old status.
   Select it and press `d` for source diagnostics; do not retry work based on
   an old count alone.

### Walkthrough: steer, then inspect

1. Run a client-role TUI against the same configured Eidetica service as a
   resident executor (`execution: client` on the viewer), using existing
   Write-authorized credentials (Admin also works). Ask the executor's
   ordinary conversation to submit a local Agent job with `spawn_agent`.
2. Open `/jobs`. At 80 columns the tree sits above the detail. Select the task
   titled `Compare storage choices`; its row and detail heading say
   `Started · recent activity`. The preview names its parent and any recorded
   child waits. Press `d` to see the source/attempt IDs, then `d` to hide them.
   `PgDn` reads a long task; the tree selection stays put. Resize to 120 columns
   for the side-by-side layout. Press `Enter` to open the job tab. Its fixed
   banner says `Job observer` and `Write-capable · recorded, not proven live`.
3. Send `Use the smaller example first`. The receipt reads
   `Input 1 · Queued · published, awaiting acceptance`, then
   the body moves into normal history before the next response. `F2` shows
   `Input 1 · Accepted · dispatch recorded for call 1; inclusion unconfirmed`,
   and later `Input 1 · Included · call 1 returned`. Input/call numbers here
   are illustrative. `F2` reveals the request and attempt IDs; it does not send
   input. Close the tab with `Ctrl+W`: the resident executor still finishes.
4. Reopen Jobs. The row says `Completed` (or `Failed`), and the preview's
   `Result` (or `Outcome`) appears above recent activity. Open it to read the
   transcript and input receipts. The composer says `Finished job · view-only`.
   Sending again is refused; it cannot replace the result or start work.
5. With an independently Read-only credential, opening the job is refused:
   `insufficient permission: local-v1 job observation requires existing Write authority (Admin allowed); Read is unsupported`.
   An unreadable source stays explicitly unavailable; it is not an empty
   successful Jobs view. Return to the viewer's already Write-authorized
   credential to inspect it. Chaz does not grant or upgrade authority.
6. For another failure path, stop only the disposable viewer's access to its test
   service. A refresh displays `Stale · refresh failed/timed out` with the
   retained task and result still readable. Selection and `d` diagnostics remain
   usable; an observer retains its transcript, receipts and editable draft with
   an `Unavailable` banner. Restore access and press `r` to refresh. After an
   actual reconnect, the same observer and draft recover without another job turn.
   A stale start is not an invitation to replay: inspect the attempt before
   using the separate explicit retry workflow outside the job observer.
