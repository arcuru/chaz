# Structured spawn results

A parent that asks a reviewer for a verdict should not have to distinguish a verdict from a quotation in a conversation. Both spawn tools accept an optional `output_schema`. One spawn asks for one JSON object, not a file, a stream, or a new messaging protocol. The parent still decides what to do with the data. Matching the schema does not make the contents trustworthy.

## Contract

Validate the schema before creating a child. Accept at most 4096 compact JSON bytes and eight levels of schema nodes. Every node specifies `type`: `object`, `array`, `string`, `integer`, `number`, or `boolean`. Objects can declare `properties`, unique `required` names from those properties, and a boolean `additionalProperties` (default true). Arrays require `items`. Reject unsupported keywords rather than silently ignoring constraints. There are no references, regexes or external fetches. `integer` requires exact preservation of the integral value. `number` has ordinary JSON parser precision (fractional and exponent forms can round or underflow); use a string to retain exact decimal digits.

Append the schema and a JSON-only instruction to the child Directive. Check the entire final reply (at most 16384 bytes before parsing), without stripping fences, extracting substrings or retrying. Before converting to an artifact, reject duplicate member names after JSON escape decoding and the reserved `$serde_json::private::RawValue` member name at any depth, including in properties the schema does not constrain. Report `empty_reply`, `too_large`, `invalid_json` or `schema_mismatch` in `contract_error`, never a partial artifact or the offending reply. Execution errors and cancellation remain distinct from violations.

- Agent submission still returns a handle. `job_status` and `job_wait` return `Succeeded` with null text and a top-level `artifact`, or `Failed` with a diagnostic and top-level `contract_error`. Ordering corrections wrap this object as before.
- Synchronous `spawn_worker` and a completed `worker_wait` return `{"state":"completed","artifact":...}` or `{"state":"failed","contract_error":"..."}`. Async submission still returns the handle. Require a recorded Worker invocation for structured calls; never guess from the latest chat entry.
- Omit the schema to retain all existing text and no-reply behavior.

## Durable evidence, derived result

Store the contract version and schema in the child DB keyed by Directive ID, in the transaction that inserts the Directive, before discovery. Do not infer intent from matching prompt text. Absence means an ordinary call; malformed records and unknown versions are observation errors. Use the same snapshot to read the contract and the accepted job's matching terminal receipt or the exact Worker attempt's `worker_outcomes_v1` reference and final entry. Keep the original evidence intact: the receipt records execution, not schema conformance. Project the validated result on observation, not by copying an artifact into a display link or rewriting a transcript. This keeps existing link versions and ordinary receipts readable. Upgrade executors and observers before using structured calls. Older executors can substitute the last tool result for an empty final reply; older observers only understand raw execution outcomes.

A resumed `job_wait` observes the same handle under its original deadline. Neither the checkpoint nor the caller supplies a replacement schema. Validation is deterministic for the stored version, requires no model call and grants no new access. Worker waits remain scoped to the original invocation and do not acquire restart semantics.

The parent transcript records a successful, unchanged artifact observation as `StructuredSuccess`, alongside the raw bounded tool output. Live context and replay use JSON angle escapes for those complete JSON results only. Ordinary results (including JSON lookalikes), transformed results, and old checkpoints retain legacy XML entity escaping. Older readers treat the new outcome as unknown rather than guessing its meaning on replay.
