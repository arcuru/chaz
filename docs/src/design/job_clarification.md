# Job Clarification

A delegated Agent can finish a turn without finishing its job. This is a conversation boundary, not a suspended model call. See [Pausing an Agent job for clarification](../user_guide/agents.md#pausing-an-agent-job-for-clarification).

## One job, several Directives

Only an accepted Agent execution interprets a complete final message of the form `{"chaz_needs_input":"Which edition?"}` as a question. A quoted fragment, tool output, or ordinary Worker answer is not a signal. The executor supplies this convention in the job prompt. The question and reply must each be nonblank and fit in 4096 UTF-8 bytes. At most eight questions can be committed per job. There is no timer that guesses an answer.

The child commits its final message, transcript, completed attempt and a `job_questions_v1` row together, **without** a terminal `job_result`. The question ID is the execution branch ID, not a timestamp. Status follows the chain from the accepted Directive. An unanswered question reports `NeedsInput`, not success or interruption. Both resident and unloaded `job_wait` observers stop here, using the ordinary [checkpoint retirement and slot reacquisition path](checkpointed_waits.md). The parent's next action is not part of the checkpoint.

`job_reply` takes the child handle, current question ID and answer. The executor derives the caller from the persisted parent turn, checks the direct parent and home, and revalidates the accepted chain. The reply transaction links the question to a new Directive via `job_answers_v1`, keyed by the inserted entry ID. Only this linked Directive may start the next turn. The child sees the conversation, not a replay of earlier tool effects. It keeps its identity, depth, tool and grant ceilings, and home checks. Neither a question nor its answer grants capabilities. Only a job whose pinned direct-parent scope includes `job_reply` gets the clarification prompt or can pause. A well-formed clarification envelope with an unavailable, blank, oversized, or ninth question completes the attempt with a typed failure receipt. Storage errors and inconsistent histories are not converted into those failures.

Admission checks the accepted Directive by ID, validates all additional Directives against linked answers, and reads request, acceptance, transcript, and clarification links at one child DB snapshot. An ancestor validation error holds descendant admission for retry, rather than rejecting the descendant. A terminal receipt must match the latest linked Directive and its completed attempt; a late receipt for an earlier turn holds the job instead of reporting the answer as runnable. Normal completion writes the single terminal receipt for the last attempt.

## Failure boundaries

- Before the question commit a started attempt remains ambiguous (`StartedUnknown` to a client, `Interrupted` to the executor). After it, restart finds a completed turn and nothing queued. A crash during reply either leaves the question open or leaves the next Directive queued. Inspect status after an uncertain write; never resubmit automatically.
- A queued answer can start after restart. Once started, it follows the same interruption rules as the original Directive. Only an eligible exact `job_wait` checkpoint can resume automatically. Resuming observation never issues a reply.
- Local replies serialize per child. Stale and duplicate IDs fail. Disconnected or competing links fail closed rather than choosing an answer by clock or merge order. As with execution branches, disconnected executors can act before observing a conflict: this is not distributed fencing or exactly-once execution.
- The trust boundary is the existing broad, same-login local executor. A DB writer is not isolated from another same-login writer. Upgrade all participating readers and writers before use: older readers do not understand the new state or additional Directives. This protocol neither adopts a Worker nor extends live steering.
