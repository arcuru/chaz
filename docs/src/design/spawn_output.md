# Structured spawn results

A parent that asks a reviewer for a verdict should not have to distinguish a verdict from a quotation in a conversation. Both spawn tools accept an optional `output_schema`. One spawn asks for one JSON object, not a file, a stream, or a new messaging protocol. The parent still decides what to do with the data. Matching the schema does not make the contents trustworthy.

## Contract

Validate the schema before creating a child. Accept at most 4096 compact JSON bytes and eight levels of schema nodes. Every node specifies `type`: `object`, `array`, `string`, `integer`, `number`, or `boolean`. Objects can declare `properties`, unique `required` names from those properties, and a boolean `additionalProperties` (default true). Arrays require `items`. Reject unsupported keywords rather than silently ignoring constraints. There are no references, regexes or external fetches.

For a child turn with a stored `output_schema` contract, instruct the model to submit the object through `finish`. Like `no_reply`, `finish` is a scoped runtime terminal action. It is not registered as an ordinary tool, needs no grant, and is available even when ordinary tools are disabled. A tool-capable model is required.

The `finish` arguments are the object itself, with no wrapper, and `finish` must be the sole call in the model response. Validate the arguments against the stored schema and the 16384-byte reply limit. An invalid call returns a diagnostic such as `schema_mismatch: check required fields, types and extra properties; retry finish`, so the model can correct the call in the same turn. A valid call ends the turn immediately and passes compact JSON through the existing final-reply observation path. A plain final response, even if it contains valid JSON, supplies no artifact and is observed as `contract_error: empty_reply`. Do not extract JSON from prose or substitute the last tool result.

Observation still reports `empty_reply`, `too_large`, `invalid_json` or `schema_mismatch` for invalid stored replies, never a partial artifact or the offending reply. Execution errors and cancellation remain distinct from contract violations.

- Agent submission still returns a handle. `job_status` and `job_wait` return `Succeeded` with null text and a top-level `artifact`, or `Failed` with a diagnostic and top-level `contract_error`. Ordering corrections wrap this object as before.
- Synchronous `spawn_worker` and a completed `worker_wait` return `{"state":"completed","artifact":...}` or `{"state":"failed","contract_error":"..."}`. Async submission still returns the handle. Require a recorded Worker invocation for structured calls; never guess from the latest chat entry.
- Omit the schema to retain all existing text and no-reply behavior.

## Durable evidence, derived result

Store the contract version and schema in the child DB keyed by Directive ID, in the transaction that inserts the Directive, before discovery. Do not infer intent from matching prompt text. Absence means an ordinary call; malformed records and unknown versions are observation errors. Use the same snapshot to read the contract and the accepted job's matching terminal receipt or the exact Worker attempt's `worker_outcomes_v1` reference and final entry. Keep the original evidence intact: the receipt records execution, not schema conformance. Project the validated result on observation, not by copying an artifact into a display link or rewriting a transcript. This keeps existing link versions, ordinary receipts, and previously recorded structured results readable under their existing observation rules. The `finish` requirement applies at execution, not retroactively to stored replies. Upgrade executors and observers before relying on `finish`; older executors can expect a JSON text reply instead, and observers that predate output contracts only understand raw execution outcomes.

A resumed `job_wait` observes the same handle under its original deadline. Neither the checkpoint nor the caller supplies a replacement schema. Validation is deterministic for the stored version, requires no model call and grants no new access. Worker waits remain scoped to the original invocation and do not acquire restart semantics.
