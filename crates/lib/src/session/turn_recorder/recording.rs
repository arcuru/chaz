//! One synthetic transport. Only the unit scenarios inject faults, tool
//! exchanges or retries. The TUI can run one text-only round.
use super::*;
use crate::{
    agent_db::{AgentDb, AgentDbConfig},
    cache::{CacheAnchor, CacheOptions},
    config::{ModelApi, ReasoningControl},
    db_kind::{KIND_SESSION, write_marker},
    extension::projection::{self, ContextSource, ProjectedRequest},
    inference::{Candidate, Mode, Refusal, Resolved, RouteLimits, Selection},
    runtime::{CallPreparation, LLMResponse, ResponseMetadata, RuntimeRecord, RuntimeRecorder},
    session::{
        AgentRef, CallMessageBinding,
        conversation::intent,
        executor_enrollment::custody::{
            Installation,
            fixture::{BASE, UNLOCK},
            route::{Api, Egress, Request},
        },
        update_meta_on_db,
    },
    tool::ToolDefinition,
};
use anyhow::{Context, ensure};
use eidetica::{
    Instance,
    auth::{AuthKey, Permission, SigKey},
    entry::ID,
};
use serde_json::Value;

pub(super) fn route(c: &Candidate) -> anyhow::Result<Request<'_>> {
    let api = match c.api {
        ModelApi::ChatCompletions => Api::Chat,
        ModelApi::Responses => Api::Responses,
        ModelApi::AnthropicMessages => anyhow::bail!("unsupported pinned native API binding"),
    };
    Ok(Request {
        backend: &c.backend_id,
        model: &c.wire_model,
        api,
        base: BASE,
        egress: Some(Egress::Direct),
        redirect: false,
        overrides: false,
    })
}

// Unlike legacy dispatch, converted sessions must positively identify one
// home. The local Agent handle represents this peer, not the executor signer.
pub(super) async fn require_current_home(
    db: &Database,
    agent: &AgentDb,
    local: &Installation,
) -> anyhow::Result<()> {
    let roster = crate::session::try_read_meta_from_db(db).await?.agents;
    let root = agent.id().to_string();
    let mut attached = roster.iter().filter(|entry| entry.db_id == root);
    let home = attached
        .next()
        .and_then(|entry| entry.home_pubkey.as_deref())
        .and_then(|key| eidetica::PublicKey::from_prefixed_string(key).ok());
    anyhow::ensure!(
        attached.next().is_none()
            && home.is_some_and(|key| {
                &key != local.executor()
                    && agent.database().auth_identity() == Some(&SigKey::from_pubkey(&key))
            }),
        "cannot verify current session home"
    );
    Ok(())
}

pub(super) async fn observe_excluding<'a>(
    shared: &Instance,
    db: &Database,
    agent: &AgentDb,
    local: &Installation,
    pinned: &'a AgentDbConfig,
    selection: &Selection<'_>,
    rejected: Option<&str>,
) -> anyhow::Result<Resolved<'a>> {
    // Probe in resolver order, not profile order. Never touch a fallback
    // slot for a requirement. Only denials survive a probe, and only inside
    // this observation: a binding refusal excludes the entire candidate.
    let mut denied = Vec::new();
    loop {
        let proposed = pinned.resolve_inference(selection, |candidate, _| {
            (Some(candidate.id.as_str()) != rejected && !denied.contains(&candidate.id)).then_some(
                RouteLimits {
                    context: None,
                    output: None,
                },
            )
        })?;
        let c = proposed.candidate;
        let request = route(c)?;
        Box::pin(require_current_home(db, agent, local)).await?;
        if Box::pin(local.check(&UNLOCK, shared, &agent.id(), db.root_id(), &request))
            .await
            .is_ok()
        {
            return Ok(proposed);
        }
        denied.push(c.id.clone());
    }
}

pub(super) async fn attach(
    db: &Database,
    id: &ID,
    member: &eidetica::PublicKey,
    display: &str,
) -> anyhow::Result<()> {
    write_marker(db, KIND_SESSION, "fixture").await?;
    let tx = db.new_transaction().await?;
    tx.get_settings()?
        .set_auth_key(member, AuthKey::active(None, Permission::Write(10)))
        .await?;
    tx.commit().await?;
    update_meta_on_db(db, |meta| {
        meta.agents.push(AgentRef {
            db_id: id.to_string(),
            display_name: display.into(),
            home_pubkey: Some(member.to_string()),
        })
    })
    .await?;
    Ok(())
}

pub(super) enum Return {
    #[cfg(test)]
    RejectedBeforeExecution,
    Response(Box<LLMResponse>),
}

pub(super) const OPAQUE: &str = "stub-opaque-reasoning";

pub(super) fn reply(
    api: ModelApi,
    requests: &[Value],
    omit_responses_model_on: Option<usize>,
) -> anyhow::Result<Return> {
    let content = format!("reply {}", requests.len());
    if api == ModelApi::Responses {
        let reported = (omit_responses_model_on != Some(requests.len())).then_some("served-model");
        return crate::responses::parse_fixture_response(
            serde_json::json!({
                "status":"completed", "id":format!("resp_{}", requests.len()),
                "model":reported, "usage":{"input_tokens":11,"output_tokens":7,"total_tokens":18},
                "output":[
                    {"type":"reasoning", "encrypted_content":OPAQUE},
                    {"type":"message", "status":"completed", "role":"assistant",
                     "content":[{"type":"output_text", "text":content}]}
                ]
            }),
            requests.last().context("missing stub request")?["model"]
                .as_str()
                .context("missing stub model")?,
        )
        .map(Box::new)
        .map(Return::Response);
    }
    Ok(Return::Response(Box::new(LLMResponse::Text {
        content,
        provider_extra: Default::default(),
        metadata: Some(ResponseMetadata {
            model: "served-model".into(),
            ..Default::default()
        }),
    })))
}

pub(super) struct Executor<'a> {
    shared: &'a Instance,
    agent: &'a AgentDb,
    local: &'a Installation,
    input: &'a ID,
    recorder: &'a TurnRecorder,
    db: Database,
}

#[derive(Default)]
pub(super) struct Round {
    pub sequence: u64,
    pub retry: bool,
    pub tools: Vec<ToolDefinition>,
    #[cfg(test)]
    pub expect_chat: bool,
    #[cfg(test)]
    pub alter_wire: Option<fn(&mut Value)>,
    #[cfg(test)]
    pub wrong_tools: bool,
    #[cfg(test)]
    pub wrong_api: bool,
}

/// Actual controls returned to the recording fixture caller, not a provider
/// field or a durable settings record.
#[derive(Debug)]
pub struct FixtureSelection {
    pub alias: String,
    pub candidate: Candidate,
    pub reasoning: Option<ReasoningControl>,
    pub fallback: Option<Refusal>,
    #[cfg(feature = "tui-inference-fixture")]
    scope: FixtureSendScope,
}

#[cfg(feature = "tui-inference-fixture")]
#[derive(Debug)]
struct FixtureSendScope {
    session: ID,
    agent: ID,
    call: crate::session::CallId,
    attempt: String,
    ordinal: u8,
}

#[cfg(feature = "tui-inference-fixture")]
impl FixtureSelection {
    /// Live reason for this verified publication, never a claim derived from
    /// a difference between the accepted request and the responding wire.
    pub fn fallback_for(&self, sent: &crate::session::PublishedSend) -> Option<Refusal> {
        let scope = &self.scope;
        self.fallback.filter(|_| {
            sent.answer.database == scope.session.to_string()
                && sent.agent == scope.agent
                && sent.call == scope.call
                && sent.attempt == scope.attempt
                && sent.ordinal == scope.ordinal
                && sent
                    .one_call
                    .as_ref()
                    .is_some_and(|request| request.mode == Mode::Prefer)
        })
    }
}

pub(super) struct Recorded {
    #[cfg(feature = "tui-inference-fixture")]
    pub content: Option<String>,
    #[cfg(test)]
    pub slots: Vec<CallMessageBinding>,
    #[cfg(test)]
    pub tool: Option<crate::runtime::ToolCallRequest>,
    #[cfg(test)]
    pub observation: usage::CallObservation,
    pub selection: FixtureSelection,
}

impl<'a> Executor<'a> {
    pub(super) async fn begin(
        shared: &'a Instance,
        agent: &'a AgentDb,
        local: &'a Installation,
        input: &'a ID,
        recorder: &'a TurnRecorder,
    ) -> anyhow::Result<Self> {
        recorder.begin_turn(false).map_err(anyhow::Error::msg)?;
        let db = recorder.session.lock().await.database().clone();
        ensure!(
            db.auth_identity() == Some(&SigKey::from_pubkey(local.executor())),
            "wrong executor"
        );
        Ok(Self {
            shared,
            agent,
            local,
            input,
            recorder,
            db,
        })
    }

    pub(super) async fn check(&self, candidate: &Candidate) -> anyhow::Result<()> {
        let route = route(candidate)?;
        Box::pin(require_current_home(&self.db, self.agent, self.local)).await?;
        Box::pin(self.local.check(
            &UNLOCK,
            self.shared,
            &self.agent.id(),
            self.db.root_id(),
            &route,
        ))
        .await?;
        Ok(())
    }

    pub(super) async fn execute(
        &self,
        round: Round,
        alter_replay: impl FnOnce(&mut ProjectedRequest) -> anyhow::Result<()>,
        #[cfg(test)] before_send: impl AsyncFnOnce() -> anyhow::Result<()>,
        send: impl AsyncFnOnce(ModelApi, Value) -> anyhow::Result<Return>,
    ) -> anyhow::Result<Option<Recorded>> {
        let Self {
            shared,
            agent,
            local,
            input,
            recorder,
            ref db,
        } = *self;
        let sequence = round.sequence;
        let retry = round.retry;
        let with_tools = !round.tools.is_empty();
        let fresh = recorder
            .fresh_call_context(&[], &[])
            .await
            .map_err(anyhow::Error::msg)?
            .context("no pinned execution")?;
        let history = Session::history(db).await?;
        let (accepted, defaults, request) =
            Box::pin(history.preflight_selection(input, agent, &recorder.call_id(sequence)))
                .await?;
        let selection = Selection {
            intent: &defaults.intent(),
            request: request.as_ref().map(intent::Request::borrowed),
            worker_or_preset: None,
            needs_tools: with_tools,
            modalities: &[],
            required_input: None,
            requested_output: 4000,
            fallback_context: 8192,
        };
        let resolved = Box::pin(observe_excluding(
            shared,
            db,
            agent,
            local,
            &accepted,
            &selection,
            retry.then_some("o"),
        ))
        .await?;
        if let Some(reason) = resolved.fallback {
            // Selection before a text send is not authority to retry or replay tools.
            ensure!(
                reason == Refusal::NoEligibleRoute
                    && selection
                        .request
                        .is_some_and(|request| request.mode == Mode::Prefer)
                    && sequence == 0
                    && !retry
                    && !with_tools,
                "unsupported pinned fixture fallback"
            );
        }
        #[cfg(test)]
        if round.expect_chat {
            ensure!(
                resolved.candidate.api == ModelApi::ChatCompletions
                    && resolved.candidate.id == if retry { "t" } else { "o" },
                "wrong Chat transport"
            );
        }
        let budget = Some(resolved.input_budget());
        let mut pack = ProjectedRequest {
            cache: CacheOptions {
                anchors: if resolved.candidate.backend_id == "openrouter" {
                    vec![CacheAnchor::LatestUser]
                } else {
                    vec![]
                },
                ..Default::default()
            },
            messages: fresh.messages,
            tools: round.tools,
        };
        alter_replay(&mut pack)?;
        projection::check_budget(&pack, budget)?;
        let _slots = fresh
            .sources
            .iter()
            .map(|source| match source {
                ContextSource::Instructions => Ok(CallMessageBinding::PinnedInstructions),
                ContextSource::ConversationRepresentation { id } => {
                    Ok(CallMessageBinding::Representation(id.clone()))
                }
                _ => anyhow::bail!("not a signed input slot"),
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let route = route(resolved.candidate)?;
        let api = resolved.candidate.api;
        let wire = if api == ModelApi::Responses {
            crate::responses::pinned_responses_fixture(&resolved, &pack.messages, &pack.cache)?
        } else {
            crate::openai::serialize_pinned_chat_fixture(
                &resolved,
                route.base,
                &pack.messages,
                &pack.cache,
                &pack.tools,
            )?
        };
        #[cfg(test)]
        let wire = {
            let mut wire = wire;
            if let Some(alter) = round.alter_wire {
                alter(&mut wire);
            }
            wire
        };
        let mut observation = usage::CallObservation {
            model_sequence: sequence,
            timestamp: Utc::now(),
            requested_model: resolved.candidate.wire_model.clone(),
            request_budget_tokens: budget,
            input_tokens: crate::context::estimate_request_tokens(&pack.messages, &pack.tools)
                as u64,
            output_tokens: None,
            prices: None,
            metadata: None,
            responded: false,
        };
        let check = || self.check(resolved.candidate);
        Box::pin(check()).await?;
        recorder
            .bind_adapter_fixture(&resolved, &pack.cache, &wire, &pack.tools)
            .await?;
        #[cfg(test)]
        if round.wrong_tools {
            pack.tools.clear();
        }
        #[cfg(test)]
        let prepared_api = if round.wrong_api {
            ModelApi::ChatCompletions
        } else {
            api
        };
        #[cfg(not(test))]
        let prepared_api = api;
        recorder
            .prepare_call(CallPreparation {
                observation: observation.clone(),
                messages: &pack.messages,
                baseline: &pack.messages,
                sources: Some(&fresh.sources),
                tools: &pack.tools,
                cache: &pack.cache,
                max_retries: 0,
                api: Some(prepared_api),
            })
            .await
            .map_err(anyhow::Error::msg)?;
        Box::pin(check()).await?;
        #[cfg(test)]
        Box::pin(before_send()).await?;
        // Custody may have suspended since preparation. Check the live attempt
        // last; the guard does not lease authority across dispatch.
        let fenced = recorder.fenced.as_ref().context("not fenced")?;
        Box::pin(recorder.require_fenced_active(fenced)).await?;
        let reply = Box::pin(send(api, wire)).await?;
        Box::pin(check())
            .await
            .context("fixture result authority")?;
        #[cfg(test)]
        let Return::Response(reply) = reply else {
            return Ok(None);
        };
        #[cfg(not(test))]
        let Return::Response(reply) = reply;
        observation.response(&reply);
        recorder
            .observe_call(observation.clone())
            .await
            .map_err(anyhow::Error::msg)?;
        let (content, tool_calls, provider_extra, metadata) = match *reply {
            LLMResponse::Text {
                content,
                provider_extra,
                metadata,
            } => (Some(content), vec![], provider_extra, metadata),
            LLMResponse::ToolCalls {
                content,
                tool_calls,
                provider_extra,
                metadata,
            } => {
                ensure!(
                    sequence == 0 && with_tools && tool_calls.len() == 1,
                    "unexpected tools"
                );
                (content, tool_calls, provider_extra, metadata)
            }
        };
        let tool = tool_calls.first().cloned();
        Box::pin(require_current_home(db, agent, local)).await?;
        recorder
            .record(RuntimeRecord::ModelResponse {
                model_sequence: sequence,
                content: content.clone(),
                tool_calls,
                provider_extra,
                metadata,
                terminal: tool.is_none(),
            })
            .await
            .map_err(anyhow::Error::msg)?;
        Ok(Some(Recorded {
            #[cfg(feature = "tui-inference-fixture")]
            content,
            #[cfg(test)]
            slots: _slots,
            #[cfg(test)]
            tool,
            #[cfg(test)]
            observation,
            selection: FixtureSelection {
                alias: resolved.alias.id.clone(),
                candidate: resolved.candidate.clone(),
                reasoning: resolved.reasoning,
                fallback: resolved.fallback,
                #[cfg(feature = "tui-inference-fixture")]
                scope: FixtureSendScope {
                    session: db.root_id().clone(),
                    agent: agent.id(),
                    call: recorder.call_id(sequence),
                    attempt: recorder.attempt.attempt_id.clone(),
                    ordinal: u8::from(retry),
                },
            },
        }))
    }
}
