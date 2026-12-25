# Exact spawn evidence and isolated child admission

**Design record.** Nothing described here is implemented or authorized. Chaz does not support isolated resource-delegation evidence for either spawn path, and this document does not change that. It records what Chaz stores today, the decision to keep isolated child admission unsupported, and hypothetical evidence that would bind one exact spawn. It covers an explicit `spawn_worker` or `spawn_agent` call that creates a fresh, dedicated child. A named-recipient message, existing-session continuation, or wait on a child is not a spawn and cannot issue resources. The evidence would be inert: it would not grant DB access, activate resources, or authorize a turn by itself.

## What Chaz records today

`runtime.rs` records `ModelResponse` before the tool-call hook. The hook can edit arguments or block the call. The recorded response identifies what the model asked for, not the arguments that reached the spawn tool or the subset resolved from them.

For a recorded Worker, the parent stores `worker_spawns_v1` and the child stores `worker_origin_v1` alongside the submitted Directive. Readers can match the reciprocal root and spawn IDs, the Directive row and the exact call site. The transcript match checks identity and call coordinates, not equality with hook-mutated arguments. These are [inspection links](worker_sessions.md), not admission receipts. A Worker is a template invocation without its own Agent identity or an Agent-job acceptance.

For an Agent job, `session/registry.rs` prepares a child with the account default key and parent-tree delegation capped at `Admin(0)`. It commits the request and one submitter Directive before publishing the child for discovery. `server/jobs.rs` inspects the published child, validates the parent, derives the allowed definition from hosted Agent state, checks the target and home, and commits `job_acceptance` at `v1` through the supplied child DB handle. An already projected acceptance can be read and compared without creating a new signed contribution. The accepted-job chain reuses the published-child inspection, including the mandatory parent delegation, before permitting execution. Ordinary Worker preparation also uses the default key and parent delegation.

Three checks answer different questions:

- `ExecutorCapability` gates a process role. The server uses it to distinguish an executor from a client, even when a same-login client can write and publish a request. It is not a signing identity in a persisted entry.
- A verified native entry tells a reader which key signed and whether the write was authorized at its historical parents. A historical DB writer is not necessarily the executor that ran admission. Current Write, a projected row and a copied signature are not substitutes for verification of the original entry.
- `executor_pubkey` in the accepted definition names the hosted target's key. Home metadata helps select the peer that may run work; neither value identifies the signer used by the acceptance transaction or proves the process gate ran.

## Decision: isolated child admission stays unsupported

Isolated child admission stays unsupported for now. A closed direct-key child profile for both admission and revalidation was considered and is not proposed. Merging this document grants no signing authority, releases no implementation and changes no runtime behavior.

Under the settled permission model, **Write on the database that launches jobs from valid writes is the launch permission**. A holder of Write on that job-launch database may submit a valid launch write there. A separate executor permission is not a product requirement for that submission. The scope is that database only: Write on an arbitrary or unrelated database does not launch jobs.

Keep three things apart:

- **Launch permission** is the Write that authorizes the launch write on the job-launch database.
- **Current gates** are what the runtime checks after a valid write: the executor process role, validation of the published child against its parent, and the target and home checks described above. They are current validation, process and home restrictions, not a second launch permission. This document leaves them, the legacy tool exclusions (including the Agent-job `spawn_worker` exclusion), depth and concurrency limits, and wait behavior unchanged.
- **Admission and execution** are different facts. An executor's admission record shows which work it accepted. It does not show that the work ran, and an execution record is not an admission receipt. A submitted launch write shows neither.

Nor do the three checks above stand in for one another: a verified Write does not show that the process gate or the admission checks ran, the process role is not a persisted signer, and a home label grants neither Write nor admission.

Confining what a launched session may do remains a goal. Launch permission does not provide it, and neither does current attachment: ordinary target attachment grants the Agent key Write and adds AgentDB delegation, so other keyholders of that Agent database inherit access. Neither the evidence below nor this document delivers that confinement.

## Hypothetical evidence

These records would stay separate from existing strict formats. Names below describe the versioned records, not an adopted wire format.

1. **Parent `Spawn/1` commitment.** The requesting parent signs in the parent DB. Bind the parent root, the parent cut used to check authority at issuance, the exact native response entry and the full `WorkerCallSite`: request, attempt, execution branch (including its absence), Agent, model sequence, call index and call ID. Bind the spawn kind, the final arguments actually consumed after hooks, the exact resolved resource selection and the fresh child root. Capture after resolution, not from model text, a preset name or a later lookup. The selected set must be provably within the caller's authority at that cut; equal and narrower sets are valid. An empty selection cannot inherit defaults. Reject unknown or overbroad selections.
2. **Child evidence.** For a Worker, reuse the reciprocal spawn/origin coordinates. Pin the exact native origin and Directive contributions and the Directive row; verify the corresponding parent spawn link and call site. Do not manufacture a job acceptance for a Worker. For an Agent job, pin the exact native request and original Directive contributions (including the Directive row). Only after the current admission checks would the admitting executor commit the real `job_acceptance/v1` and a separate `Admission/1` together in one entry. `Admission/1` binds the child root, request and Directive references, and the opaque reference to the signed parent commitment. It does not countersign a preexisting projected acceptance. The admitted definition in that same entry must agree with the submitted work and the allowed scope; a request, Directive, or matching display row alone is not admission. An admission record is evidence of what was accepted, not of execution.
3. **Parent completion link.** Pin the returned native child entry ID for the acceptance and `Admission/1`, or the exact Worker references for the Worker path. Write this link after the child commit, so no entry needs to contain its own ID. Verify all references and their expected ancestry under the named roots, including linkage back to the same `Spawn/1` and call. Inspect native contributions for uniqueness; merged views can hide duplicates or conflicts. A projected row or a copied signature is not the admission contribution.

Keep arguments, authority inputs and the resolved selection in the parent's authorized audience. The child gets the submitted task and data it is allowed to receive, plus only the opaque commitment and the coordinates needed to verify the binding. Do not copy the parent transcript or resource inventory into the child. A link does not grant read access to either DB, and a filtered view does not hide underlying entries from DB readers. If the audiences cannot be kept separate, this evidence is unavailable.

A missing commit or completion link, ambiguous contribution, unsupported version, mismatch, conflict or replay would leave this evidence unavailable. Do not fall back to legacy rows, create a replacement child on uncertain publication, or rerun admission just to fill in missing evidence. Offline verification would need retained native entries and their historical authorization. Verified history does not replace current execution or resource-use checks.

## Hypothetical checks, not authorization

No implementation is authorized. If this evidence is ever built, these checks would be required before it could be accepted. None has been implemented or run.

- Use real signed native entries on fresh dedicated roots. Show a positive binding and a proper narrowed selection on each path. For the job, exercise real admission and revalidation through the current gates, not a synthetic acceptance; for the Worker, exercise reciprocal links to the exact submitted Directive.
- Distinguish same-text calls at different sites and reject pre-hook argument substitution. Reject a copied or foreign acceptance, wrong root or Directive, duplicate, conflicting or incomplete links, and replay. Verify no extra parent-side data appears on the child side.
- Reopen the saved evidence offline after restart without runtime handles or a fresh settings lookup for historical facts. Retain the exact binding, refuse incomplete evidence without replay, and check current admission and execution restrictions separately. Re-run legacy Worker-link and job regressions to check that existing behavior has not changed.
