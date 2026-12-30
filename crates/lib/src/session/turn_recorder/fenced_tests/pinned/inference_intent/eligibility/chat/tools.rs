//! A single in-memory Add between two independently prepared Chat calls.
use super::*;
use crate::{
    runtime::{RuntimeMessage, ToolCallRequest, ToolResultOutcome},
    session::conversation::{FactId, atom, staging::AcceptedValue},
    tool::ToolDefinition,
};

const ID_WIRE: &str = "wire-1";
const ARGS: &str = r#"{"a":2,"b":2}"#;

#[derive(Clone, Copy, Debug)]
pub(super) enum Case {
    Success,
    Unsupported,
    WrongPreparation,
    WrongResult,
    WrongReplay,
    ChangedSchema,
    RevokeDuringTool,
    Uncertain,
}

pub(super) fn definition() -> ToolDefinition {
    ToolDefinition {
        name: TOOL.into(),
        description: "Add two fixture numbers".into(),
        parameters: json!({"type":"object","properties":{"a":{"type":"integer"},"b":{"type":"integer"}},"required":["a","b"],"additionalProperties":false}),
        strict: true,
    }
}

pub(super) fn reply() -> LLMResponse {
    LLMResponse::ToolCalls {
        content: None,
        tool_calls: vec![ToolCallRequest {
            id: ID_WIRE.into(),
            name: TOOL.into(),
            arguments: ARGS.into(),
        }],
        provider_extra: Default::default(),
        metadata: Some(ResponseMetadata {
            model: "served-tool-model".into(),
            ..Default::default()
        }),
    }
}

pub(super) fn arguments(call: &ToolCallRequest) -> anyhow::Result<Value> {
    let args = serde_json::from_str::<Value>(&call.arguments)?;
    ensure!(
        call.name == TOOL && !call.id.is_empty() && args == json!({"a":2,"b":2}),
        "unsupported synthetic invocation"
    );
    Ok(args)
}

impl Case {
    pub(super) async fn execute(
        self,
        recorder: &FixtureRecorder,
        effects: Arc<AtomicUsize>,
        call: ToolCallRequest,
        args: Value,
    ) -> anyhow::Result<RuntimeRecord> {
        let context = tool_context_with_host(
            recorder.session.clone(),
            Arc::new(ToolRegistry::new()),
            Arc::new(MockHost::new()),
        );
        let output = Add(effects, ToolPause::default())
            .execute(args, &context)
            .await?;
        ensure!(!matches!(self, Self::Uncertain), "uncertain tool effect");
        Ok(RuntimeRecord::ToolResult {
            model_sequence: 0,
            call_index: 0,
            call_id: if matches!(self, Self::WrongResult) {
                "foreign".into()
            } else {
                call.id
            },
            name: call.name,
            output,
            outcome: ToolResultOutcome::Success,
        })
    }

    pub(super) fn alter_replay(self, pack: &mut ProjectedRequest) -> anyhow::Result<()> {
        let Some(RuntimeMessage::ToolResult { call_id, .. }) = pack.messages.last_mut() else {
            anyhow::bail!("missing tool replay");
        };
        match self {
            Self::WrongReplay => *call_id = "foreign".into(),
            Self::ChangedSchema => {
                pack.tools[0].parameters["properties"]["a"]["type"] = json!("string")
            }
            _ => {}
        }
        Ok(())
    }
}

#[tokio::test]
async fn pinned_fixture_chat_tools_reopen_paired_calls() -> anyhow::Result<()> {
    Box::pin(exercise(Case::Success)).await
}

#[tokio::test]
async fn pinned_fixture_chat_tools_refuse_before_further_dispatch() -> anyhow::Result<()> {
    for case in [
        Case::Unsupported,
        Case::WrongPreparation,
        Case::WrongResult,
        Case::WrongReplay,
        Case::ChangedSchema,
        Case::RevokeDuringTool,
        Case::Uncertain,
    ] {
        Box::pin(exercise(case)).await?;
    }
    Ok(())
}

async fn exercise(case: Case) -> anyhow::Result<()> {
    let disk = tempfile::tempdir()?;
    let problem = matches!(case, Case::Unsupported).then_some("unsupported-tools");
    let (shared, db, agent, x) =
        Box::pin(setup_fixture(&disk, Binding::OpenRouter, problem)).await?;
    let live = session(&Box::pin(x.fixture_writer(&db)).await?).await;
    let mut request = require_o();
    request.reasoning = Some(Effort(ReasoningEffort::High));
    let (input, attempt, recorder) = Box::pin(Session::submit_pinned_fixture(
        live.clone(),
        agent.clone(),
        message("user", "first"),
        AGENT.into(),
        TurnCancel::new(),
        intent::Submission::OneCall {
            observed: Box::pin(observe_choice(&db, &agent)).await?,
            request: request.clone(),
        },
    ))
    .await?;
    let mut stub = Stub::default();
    let run = Box::pin(execute(
        &shared,
        &agent,
        &x,
        &input,
        &recorder,
        &mut stub,
        Admission::ToolExchange(case),
    ))
    .await;
    let settled = db.snapshot().await?;
    let keys = [recorder.call_id(0), recorder.call_id(1)];
    let attempt = attempt.attempt_id;
    let success = matches!(case, Case::Success);
    let slots = if success {
        let slots = run?;
        let mut guard = live.lock().await;
        Box::pin(recorder.complete(&mut guard, Some(message(AGENT, "reply 2")), None)).await?;
        slots
    } else {
        let reason = match case {
            Case::Unsupported => "no permitted route",
            Case::WrongPreparation => "fixture preparation differs from serialized request",
            Case::WrongResult => "tool result has wrong occurrence",
            Case::WrongReplay => "invalid tool replay",
            Case::ChangedSchema => "accepted tool declaration changed",
            Case::RevokeDuringTool => "fixture tool result authority",
            Case::Uncertain => "uncertain tool effect",
            Case::Success => unreachable!(),
        };
        let err = run.unwrap_err();
        assert!(format!("{err:#}").contains(reason), "{case:?}: {err:#}");
        vec![]
    };
    assert!(recorder.begin_turn(false).is_err());
    let signer = SigKey::from_pubkey(x.executor());
    let root = db.root_id().clone();
    let agent_id = agent.id();
    drop((recorder, live, agent, db, shared));

    let shared = reopen(&disk).await;
    let account = shared.login_account("test", "test-password").await?;
    let db = account.open_database(&root).await?;
    let agent = AgentDb::from_database(account.open_database(&agent_id).await?);
    let history = Session::history(&db).await?;
    let rows = history.display_rows().await?;
    let accounting = history.conversation_accounting().await?;
    let started = !matches!(case, Case::Unsupported | Case::WrongPreparation);
    let sends = usize::from(started) + usize::from(success);
    assert_eq!(stub.requests.len(), sends, "{case:?}");
    assert_eq!(stub.effects.load(Ordering::SeqCst), usize::from(started));
    assert_eq!(accounting.len(), sends);
    if !success {
        assert_eq!(rows.len(), 1);
        assert_eq!(history.snapshot(), &settled);
        assert!(history.recorded_call(&keys[1], &attempt).await?.is_none());
        assert_eq!(
            history.recorded_call(&keys[0], &attempt).await?.is_some(),
            started
        );
        if matches!(
            case,
            Case::Uncertain | Case::RevokeDuringTool | Case::WrongResult
        ) {
            assert_eq!(
                Snapshot::from(db.get_entry(&settled.tips()[0]).await?.parents()?),
                Snapshot::from([input])
            );
        }
        if matches!(case, Case::Uncertain) {
            let reopened = session(&Box::pin(x.fixture_writer(&db)).await?).await;
            let err = Box::pin(Session::start_pinned_fixture(
                reopened,
                agent,
                message("user", "first"),
                AGENT.into(),
                TurnCancel::new(),
            ))
            .await
            .err()
            .context("replayed uncertain tool")?;
            assert!(err.to_string().contains("unsettled attempt"), "{err:#}");
            assert_eq!(db.snapshot().await?, settled);
        }
        return Ok(());
    }
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (rows[1].sender.as_str(), rows[1].content.as_str()),
        (AGENT, "reply 2")
    );
    let snapshot = Box::pin(history.pinned_client_snapshot(&agent))
        .await?
        .context("missing pinned snapshot")?;
    let sent = snapshot.published_send.context("missing final send")?;
    assert_eq!(sent.call, keys[1]);
    assert_eq!(
        sent.one_call, None,
        "tool follow-up must not inherit the request"
    );
    let publication = db.get_entry(&history.snapshot().tips()[0]).await?;
    assert_eq!(Snapshot::from(publication.parents()?), settled);
    let final_entry = db.get_entry(&settled.tips()[0]).await?;
    let tool_cut = Snapshot::from(final_entry.parents()?);
    let result = db.get_entry(&tool_cut.tips()[0]).await?;
    let first_cut = Snapshot::from(result.parents()?);
    let first_entry = db.get_entry(&first_cut.tips()[0]).await?;
    assert_eq!(result.auth().key, signer);
    assert_eq!(publication.auth().key, signer);
    let accepted = Snapshot::from([input.clone()]);
    assert_eq!(Snapshot::from(first_entry.parents()?), accepted);
    assert_wire(&stub.requests);
    let initial = [
        RuntimeMessage::System(A.into()),
        RuntimeMessage::User("first".into()),
    ];
    let estimate = crate::context::estimate_request_tokens(&initial, &[definition()]);
    assert_eq!(stub.observations[0].input_tokens, estimate as u64);
    assert!(stub.observations[1].input_tokens > estimate as u64);
    let mut facts = Vec::new();
    for (i, entry) in [&first_entry, &final_entry].into_iter().enumerate() {
        let key = &keys[i];
        assert_eq!(entry.auth().key, signer);
        result_settings::assert_delta(entry, [8, 1][i]);
        result_settings::assert_compact_provenance(entry);
        let at = Session::history_at(&db, &Snapshot::from([entry.id()])).await?;
        let call = at
            .recorded_call_entry(entry.id_ref())
            .await?
            .context("missing result")?;
        assert_eq!(history.recorded_call(key, &attempt).await?, Some(call));
        assert_eq!(
            history.recorded_call_entry(entry.id_ref()).await?,
            Some(call)
        );
        assert_eq!(call.observed.frontier, Snapshot::from(entry.parents()?));
        assert_eq!(call.tools.len(), 1);
        assert_eq!(call.accepted_additions, call.tools);
        let (_, _, one_call) = Box::pin(at.accepted_selection(&input, &agent, key)).await?;
        assert_eq!(one_call, (i == 0).then(|| request.clone().into()));
        retry::assert_controls(call, &stub.requests[i], false, i == 0);
        let fact: FactId =
            serde_json::from_value(observation(entry)?["result"]["response"].clone())?;
        assert_eq!(
            history.response_transport(&fact).await?,
            Some((key, attempt.as_str(), 0))
        );
        facts.push(fact);
        let measured = history
            .transport_observation(key, &attempt, 0)
            .await?
            .context("missing transport measurement")?;
        assert_eq!(json!(measured), json!(stub.observations[i]));
        let evidence = accounting
            .iter()
            .find(|row| row.call.model_sequence == key.model_sequence)
            .context("missing accounting sequence")?;
        assert_eq!(evidence.invocation, attempt);
        assert_eq!(evidence.branch.as_deref(), Some(key.branch.as_str()));
        assert_eq!(json!(evidence.call), json!(measured));
    }
    assert_eq!(
        observation(&publication)?["completion"]["response"],
        json!(facts[1])
    );
    let first = history.recorded_call(&keys[0], &attempt).await?.unwrap();
    let last = history.recorded_call(&keys[1], &attempt).await?.unwrap();
    assert_eq!(first.tools, last.tools);
    assert_eq!(first.messages.len(), 2);
    assert_eq!(last.messages, slots);
    assert_eq!(last.messages[..2], first.messages);
    assert_eq!(last.messages.len(), 4);
    let txn = db.new_transaction_at(history.snapshot()).await?;
    let staged = Box::pin(Staging::at(&db, history.snapshot(), &txn, &keys[0].branch)).await?;
    assert_eq!(
        staged.payload(&first.tools[0])?,
        &Payload::ControlObservation {
            value: json!(AcceptedValue::Tool(definition()))
        }
    );
    assert_result(&result, &facts[0], &attempt, &slots[2..])?;
    Ok(())
}

fn assert_result(
    entry: &Entry,
    response: &FactId,
    attempt: &str,
    slots: &[CallMessageBinding],
) -> anyhow::Result<()> {
    let delta = atom::decode_doc(entry.data("conversation_v1")?)?;
    assert_eq!(delta.len(), 1);
    let (_, record) = delta.iter().next().unwrap();
    let op: Value = atom::decode(record.as_text().unwrap())?;
    let Payload::ToolOutcome {
        execution,
        executed_arguments,
        content,
        outcome,
    } = serde_json::from_value(op["facts"][0]["payload"].clone())?
    else {
        anyhow::bail!("not a native tool result")
    };
    assert_eq!(&execution.call.response, response);
    assert_eq!((execution.call.index, execution.ordinal), (0, 0));
    assert_eq!(execution.attempt, attempt);
    assert_eq!(executed_arguments, ARGS);
    assert_eq!(content, "4");
    assert_eq!(outcome, ToolResultOutcome::Success);
    let [
        CallMessageBinding::Representation(call),
        CallMessageBinding::Representation(result),
    ] = slots
    else {
        anyhow::bail!("missing exchange slots")
    };
    assert_eq!(call.operation, response.operation);
    assert_eq!(result.operation, op["op_id"]);
    Ok(())
}

fn assert_wire(requests: &[Value]) {
    assert_sent_input(Binding::OpenRouter, &requests[0], 0);
    assert_eq!(requests[0]["tools"], requests[1]["tools"]);
    assert_eq!(requests[0]["tools"][0]["function"], json!(definition()));
    let mut expected = requests[0]["messages"].as_array().unwrap().clone();
    expected.push(json!({"role":"assistant","tool_calls":[{"id":ID_WIRE,"type":"function","function":{"name":TOOL,"arguments":ARGS}}]}));
    expected.push(json!({"role":"tool","tool_call_id":ID_WIRE,"content":"<tool_output tool=\"fake_add\">\n4\n</tool_output>"}));
    assert_eq!(requests[1]["messages"], json!(expected));
}
