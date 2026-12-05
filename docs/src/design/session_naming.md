# Session Names and Descriptions

`session_naming` started as an opt-in, one-shot namer: on the first eligible turn it asks a model for a name and stores it only if the session is still unnamed.
Two gaps remained.
There was no way to name a session without enabling automatic calls, and no way to replace a name once one existed.
The browse-only session description, added separately, had no generator at all.

This design closes both gaps without adding a second extension, a second call, or a policy engine.
User-facing behavior is in [Model-assisted session names](../user_guide/extensions.md#model-assisted-session-names); settings scope and inheritance are in [Editing Extension Settings](extension_settings.md).

## One call, two fields

Every generation, automatic or manual, sends one instruction asking for two lines: a name, then a one-sentence description.
Either line can be unusable; each is validated and leak-scanned on its own, so a bad description never costs the name.

_Alternative considered:_ separate name and description calls. That doubles cost and latency for a field that is only browse metadata, and makes "at most one automatic call per session" harder to state.

## Triggers

| Trigger      | Runs when                                                     | Writes                                                      |
| ------------ | ------------------------------------------------------------- | ----------------------------------------------------------- |
| Automatic    | `enabled` is true, the session is unnamed and not `attempted` | Only absent fields; never replaces anything                 |
| Generate now | A user issues `/autoname` (or TUI `g`) for the session        | Both fields, unless one was edited after generation started |

Generate now is a **session command**, not a setting.
A boolean such as `generate: true` would run on save, replay on sync, and make a one-time action look like a preference.
As a `SessionCommand`, it travels the same executor path as `/compact`: the client snapshots the session, the executor that owns the session runs it, and the outcome is recorded on the command attempt.
An older executor keeps the command as unknown and never runs it.

Generate now ignores `enabled` and the `attempted` marker in both directions: it does not need automatic naming, and it does not enable or consume it.
It does require the extension to be active for the session and the requesting agent, so removing the extension or an agent opt-out also turns it off.

_Deferred:_ refresh triggers, such as regenerating after N turns or on a topic change.
They would need a per-field replacement policy that distinguishes generated values from typed ones, and a frequency bound that survives restarts.
Nothing consumes them yet, so they are left out; a later field can be declared when the behavior is implemented.

## Settings

Generation reads the existing declared fields, with the same precedence for both triggers: a session pin, then the requesting agent's preference, then the extension default.
`model: null` selects the model a turn by that agent would use.
There are no per-field model or enable settings; one model produces both fields in one reply.

## Races with explicit edits

Both fields are read before inference.
After the reply, each is written only if it still holds the value read earlier, so a `/name` or `/description` made in the meantime wins.
Name writes keep the existing alias-index lock and collision check.
Description edits do not take that lock, so the comparison is repeated inside the metadata write itself.

The session's observation lock orders a manual generation after an automatic attempt already queued for the same session, so the two never run at once.

## Bounding calls

- Automatic: at most one call per session, marked before inference so crashes and restarts cannot loop.
- Manual: one call per explicit request; the TUI `g` key refuses to submit while the backend is unavailable or its action queue is full.
- Both: the shared auxiliary limits (output cap, 10-second deadline, no tools, no retries).

## What leaves the session

The automatic path keeps its existing context: the public request the main model just saw, plus its reply.
Generate now runs outside a turn, so there is no such request.
It sends a transcript of context messages, directives and summaries since the last summary, the same material `/compact` reads, with no system prompt, tool definitions, tool output or audit entries.

_Alternative considered:_ rebuilding the full turn context for a manual request. That would expose more than is needed to name a conversation, and it couples a metadata action to prompt assembly and projection.

## Usage accounting

Each call's normalized usage is stored in the extension's `last_usage`, separate from the main reply's totals and `/costs`, as before.
`status` records the outcome: `named`/`preserved`/`failed` for automatic runs and `generated`/`preserved`/`failed` for manual ones.
Provider-side cost for a failed or truncated call can be unknown, not zero.
