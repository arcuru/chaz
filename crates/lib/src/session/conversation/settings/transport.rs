//! Disposable text-only Chat transport. The signed tag is positive evidence
//! from the fixture executor, never inferred from an error or missing return.
use super::*;
use crate::session::conversation::{Fidelity, ObservedBinding};
#[cfg(test)]
use crate::session::usage::CallObservation;

pub(in crate::session::conversation) type Transports = BTreeMap<(CallId, String, u8), Transport>;

pub(in crate::session::conversation) struct Transport {
    pub(super) entry: ID,
    pub(super) signer: PublicKey,
    pub(super) outcome: Outcome,
}

pub(super) enum Outcome {
    Responded(Responded),
    Rejected(#[cfg(test)] Box<Rejected>),
}

pub(super) struct Responded {
    pub(super) fact: FactId,
    pub(super) candidate: String,
    pub(super) reasoning: Option<ReasoningControl>,
}

pub(super) struct Rejected {
    pub(super) input: CallInput,
    #[cfg(test)]
    observation: CallObservation,
}

// The accepted request supplies branch and attempt. Only its first model
// sequence is eligible; there is no native result or provider accounting.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rejection {
    request: String,
    ordinal: u8,
    messages: Vec<CallMessageBinding>,
    timestamp: chrono::DateTime<chrono::Utc>,
    input_tokens: u64,
}

impl Native {
    pub(super) fn identity(
        &self,
        read: &ConversationRead,
        entry: &Entry,
        inputs: &BTreeMap<String, (&Entry, turn::AcceptedInput)>,
    ) -> Result<(CallId, String, u8)> {
        match self {
            Self::RejectedBeforeExecution { receipt } => {
                let (_, input) = inputs
                    .get(&receipt.request)
                    .context("missing rejected request")?;
                Ok((
                    CallId {
                        request: receipt.request.clone(),
                        branch: input.branch.clone(),
                        model_sequence: 0,
                    },
                    input.attempt.clone(),
                    receipt.ordinal,
                ))
            }
            Self::ModelExecuted { result } | Self::RetryExecuted { result } => {
                let op = turn::operation_in(read, entry, &result.response.operation)?;
                let Some(Fact {
                    payload: Payload::NativeModelResponse { response },
                    ..
                }) = op.facts.get(result.response.index as usize)
                else {
                    anyhow::bail!("missing native response")
                };
                let retry = matches!(self, Self::RetryExecuted { .. });
                if retry {
                    ensure!(
                        result.tools.is_empty() && response.tool_calls.is_empty(),
                        "unsupported retry tools"
                    );
                }
                Ok((
                    response.call.clone(),
                    response.attempt.clone(),
                    u8::from(retry),
                ))
            }
        }
    }
}

pub(super) fn validate_route(
    input: &turn::AcceptedInput,
    used: &Settings,
    ordinal: u8,
) -> Result<()> {
    let candidate = match ordinal {
        0 => "o",
        1 => "t",
        _ => anyhow::bail!("unsupported transport ordinal"),
    };
    ensure!(
        used.api()? == ModelApi::ChatCompletions
            && used.candidate_id == candidate
            && matches!(used.output, Some(Output::MaxTokens(n)) if n as usize == used.output_reserve),
        "invalid Chat transport controls"
    );
    if let Some(request) = &input.one_call
        && request.mode == crate::inference::Mode::Require
    {
        ensure!(
            request
                .candidate
                .as_deref()
                .is_none_or(|id| id == candidate),
            "required candidate mismatch"
        );
        if let Some(reasoning) = request.reasoning {
            use crate::inference::Reasoning;
            let required = match reasoning {
                Reasoning::ProviderDefault => None,
                Reasoning::Effort(effort) => Some(ReasoningControl::Object(effort)),
            };
            ensure!(used.reasoning == required, "required Chat effort mismatch");
        }
    }
    Ok(())
}

impl Rejection {
    pub(super) fn project(
        self,
        db: &Database,
        entry: &Entry,
        accepted: &turn::AcceptedInput,
        used: &Settings,
    ) -> Result<Rejected> {
        let representations: Vec<_> = self
            .messages
            .iter()
            .filter_map(|slot| match slot {
                CallMessageBinding::Representation(id) => Some(id.clone()),
                _ => None,
            })
            .collect();
        ensure!(
            representations.contains(&accepted.representation())
                && self.input_tokens <= used.budget() as u64,
            "invalid rejection selection or budget"
        );
        Ok(Rejected {
            input: CallInput {
                call: CallId {
                    request: self.request,
                    branch: accepted.branch.clone(),
                    model_sequence: 0,
                },
                attempt: accepted.attempt.clone(),
                observed: ObservedBinding {
                    database: db.root_id().to_string(),
                    frontier: Snapshot::from(entry.parents()?),
                },
                representations,
                renderer_version: 1,
                context_version: 1,
                requested_model: used.requested_model.clone(),
                api: used.api()?.as_str().into(),
                effective_nonsecret_settings: used.controls()?,
                sources: vec![],
                accepted_additions: vec![],
                messages: self.messages,
                tools: vec![],
                fidelity: Fidelity::Approximate,
                reasons: vec!["Rejected before execution; no provider response".into()],
            },
            #[cfg(test)]
            observation: CallObservation {
                model_sequence: 0,
                timestamp: self.timestamp,
                requested_model: used.requested_model.clone(),
                request_budget_tokens: Some(used.budget()),
                input_tokens: self.input_tokens,
                output_tokens: None,
                prices: None,
                metadata: None,
                responded: false,
            },
        })
    }
}

#[cfg(test)]
pub(in crate::session::conversation) async fn stage_rejection(
    txn: &Transaction,
    read: &ConversationRead,
    db: &Database,
    used: &Settings,
    input: CallInput,
    observed: CallObservation,
) -> Result<bool> {
    ensure!(
        input.call.model_sequence == 0
            && observed.model_sequence == 0
            && input.tools.is_empty()
            && input.accepted_additions.is_empty()
            && !observed.responded
            && observed.output_tokens.is_none()
            && observed.metadata.is_none()
            && observed.prices.is_none()
            && observed.requested_model == used.requested_model
            && observed.request_budget_tokens == Some(used.budget()),
        "invalid pending rejection"
    );
    let retry = stage(txn, read, db, used, &input.call, &input.attempt).await?;
    validate_route(
        &read.provenance.inputs[&input.call.request].1,
        used,
        u8::from(retry),
    )?;
    let receipt = Rejection {
        request: input.call.request,
        ordinal: u8::from(retry),
        messages: input.messages,
        timestamp: observed.timestamp,
        input_tokens: observed.input_tokens,
    };
    staging::atom_in(
        &txn.get_store::<ProvenanceStore>(provenance::STORE).await?,
        &Record {
            version: 2,
            observation: Native::RejectedBeforeExecution { receipt },
        },
    )
    .await?;
    Ok(retry)
}

#[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
impl ConversationRead {
    pub(in crate::session::conversation) fn retry_receipt(
        &self,
        call: &CallId,
        attempt: &str,
        key: &PublicKey,
    ) -> Result<Option<&ID>> {
        let Some(first) = self.transport(call, attempt, 0)? else {
            return Ok(None);
        };
        ensure!(
            first.signer == *key
                && matches!(first.outcome, Outcome::Rejected(..))
                && self.transport(call, attempt, 1)?.is_none(),
            "transport already settled or foreign receipt"
        );
        Ok(Some(&first.entry))
    }

    fn transport(&self, call: &CallId, attempt: &str, ordinal: u8) -> Result<Option<&Transport>> {
        if let Some(issue) = self.inspection.issues.first() {
            return Err(issue.clone().into());
        }
        Ok(self
            .provenance
            .transports
            .get(&(call.clone(), attempt.to_owned(), ordinal)))
    }
}

#[cfg(test)]
impl ConversationRead {
    pub(in crate::session) fn recorded_transport(
        &self,
        call: &CallId,
        attempt: &str,
        ordinal: u8,
    ) -> Result<Option<&CallInput>> {
        let Some(transport) = self.transport(call, attempt, ordinal)? else {
            return Ok(None);
        };
        Ok(match &transport.outcome {
            Outcome::Rejected(rejected) => Some(&rejected.input),
            Outcome::Responded(_) => self
                .provenance
                .calls
                .get(&(call.clone(), attempt.to_owned())),
        })
    }

    pub(in crate::session) fn transport_observation(
        &self,
        call: &CallId,
        attempt: &str,
        ordinal: u8,
    ) -> Result<Option<&CallObservation>> {
        Ok(
            match self.transport(call, attempt, ordinal)?.map(|t| &t.outcome) {
                Some(Outcome::Rejected(rejected)) => Some(&rejected.observation),
                Some(Outcome::Responded(response)) => {
                    let index = self
                        .provenance
                        .response_usage
                        .get(&response.fact)
                        .context("missing response accounting")?;
                    Some(&self.provenance.accounting[*index].call)
                }
                None => None,
            },
        )
    }

    pub(in crate::session) fn response_transport(
        &self,
        fact: &FactId,
    ) -> Result<Option<(&CallId, &str, u8)>> {
        if let Some(issue) = self.inspection.issues.first() {
            return Err(issue.clone().into());
        }
        let Ok(Fact {
            payload: Payload::NativeModelResponse { response },
            ..
        }) = super::super::view::fact(fact, &self.operations)
        else {
            return Ok(None);
        };
        Ok(self
            .responding_transport(fact, &response.call, &response.attempt)?
            .map(|(ordinal, _, _)| (&response.call, response.attempt.as_str(), ordinal)))
    }

    pub(in crate::session::conversation) fn rejected_entry(
        &self,
        entry: &ID,
    ) -> Option<&CallInput> {
        self.provenance
            .transports
            .values()
            .find_map(|t| match &t.outcome {
                Outcome::Rejected(r) if t.entry == *entry => Some(&r.input),
                _ => None,
            })
    }
}

impl ConversationRead {
    /// Resolve position within this call using the exact validated response
    /// fact. In particular, ordinal zero may only be a rejection receipt.
    fn responding_transport(
        &self,
        fact: &FactId,
        call: &CallId,
        attempt: &str,
    ) -> Result<Option<(u8, &ID, &Responded)>> {
        let mut matches = self
            .provenance
            .transports
            .range(
                (call.clone(), attempt.to_owned(), 0)..=(call.clone(), attempt.to_owned(), u8::MAX),
            )
            .filter_map(|((_, _, ordinal), transport)| match &transport.outcome {
                Outcome::Responded(response) if response.fact == *fact => {
                    Some((*ordinal, &transport.entry, response))
                }
                _ => None,
            });
        let matched = matches.next();
        ensure!(matches.next().is_none(), "ambiguous responding transport");
        Ok(matched)
    }

    pub(in crate::session::conversation) fn published_send(
        &self,
        agent: &ID,
        rows: &[crate::session::history::DisplayRow],
    ) -> Result<Option<crate::session::history::PublishedSend>> {
        use super::super::view;
        use crate::session::history::PublishedSend;

        // Choose the last displayed answer by this Agent, not the last raw
        // response. Once chosen, missing evidence never selects an older send.
        let agent_root = agent.to_string();
        for answer in rows
            .iter()
            .rev()
            .filter_map(|row| row.representation_id.as_ref())
        {
            let Some(fact) = self.provenance.published_responses.get(answer) else {
                continue;
            };
            let Payload::NativeModelResponse { response } =
                &view::fact(fact, &self.operations)?.payload
            else {
                anyhow::bail!("publication lacks its validated native response");
            };
            let (_, input) = self
                .provenance
                .inputs
                .get(&response.call.request)
                .context("publication lacks its accepted input")?;
            let pin = input
                .pin
                .as_ref()
                .context("publication lacks its accepted Agent pin")?;
            let config = self
                .pins
                .config(pin)
                .context("publication lacks its accepted Agent pin")?;
            if config.database != agent_root {
                continue;
            }
            let Some((ordinal, entry, sent)) =
                self.responding_transport(fact, &response.call, &response.attempt)?
            else {
                return Ok(None);
            };
            let recorded = self
                .recorded_call_entry(entry)?
                .context("missing responding call")?;
            return Ok(Some(PublishedSend {
                answer: answer.clone(),
                agent: agent.clone(),
                accepted_pin: pin.clone(),
                call: response.call.clone(),
                // The verified response binds this request and branch.
                // Retries share the first logical call; tool follow-ups don't.
                one_call: input
                    .one_call
                    .as_ref()
                    .filter(|_| response.call.model_sequence == 0)
                    .map(|request| request.borrowed().into()),
                attempt: response.attempt.clone(),
                ordinal,
                candidate: sent.candidate.clone(),
                requested_model: recorded.requested_model.clone(),
                reasoning: sent.reasoning,
                // These adapters normalize a missing response model to the
                // requested name. An identical value cannot prove an echo.
                provider_model: response
                    .metadata
                    .as_ref()
                    .map(|metadata| &metadata.model)
                    .filter(|model| !model.trim().is_empty() && **model != recorded.requested_model)
                    .cloned(),
            }));
        }
        Ok(None)
    }
}
