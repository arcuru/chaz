use super::*;
use crate::session::{ConversationPathId, ConversationPoint, conversation::paths::ROOT};
use fenced::paths::{PathSelection, PathSubmit, PathWriter};
use uuid::Uuid;

const ECHO: &str = "path_fixture_echo";
const B_MARKERS: &[&str] = &[
    "B-only-input",
    "B-only-result",
    "B-only-reply",
    "B-only-native",
];

struct Echo(Arc<AtomicUsize>);
impl Tool for Echo {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: ECHO.into(),
            description: "Echo the fixture marker".into(),
            parameters: json!({"type":"object","properties":{"marker":{"type":"string"}}}),
        }
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        _: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { Ok(args["marker"].as_str().unwrap().into()) })
    }
}

fn path_response(request: &Request) -> ResponseTemplate {
    let body: Value = request.body_json().unwrap();
    let messages = body["messages"].as_array().unwrap();
    let input_index = messages
        .iter()
        .rposition(|message| message["role"] == "user")
        .unwrap();
    let input = messages[input_index]["content"].as_str().unwrap();
    let (label, tool) = match input {
        "A-input" => ("A", false),
        "B-only-input" => ("B-only", true),
        "B-follow-up" => ("B-follow-up", false),
        "B-interrupted" => ("B-interrupted", true),
        "C-input" => ("C", true),
        other => panic!("unexpected path input {other}"),
    };
    let id = format!("call-{label}");
    let (message, finish) = if tool
        && !messages[input_index + 1..]
            .iter()
            .any(|msg| msg["tool_call_id"] == id)
    {
        (
            json!({"role":"assistant", "content":null, "reasoning_content":format!("{label}-native"),
            "tool_calls":[{"id":id,"type":"function","function":{"name":ECHO,
                "arguments":json!({"marker":format!("{label}-result")}).to_string()}}]}),
            "tool_calls",
        )
    } else {
        (
            json!({"role":"assistant", "content":format!("{label}-reply")}),
            "stop",
        )
    };
    ResponseTemplate::new(200).set_body_json(json!({
        "id":format!("response-{label}"), "model":MODEL,
        "choices":[{"index":0,"message":message,"finish_reason":finish}],
        "usage":{"prompt_tokens":12,"completion_tokens":3,"total_tokens":15}
    }))
}

async fn select(
    db: &Database,
    path: &ConversationPathId,
    point: Option<&ConversationPoint>,
) -> PathSelection {
    let read = Session::history(db).await.unwrap();
    PathSelection {
        displayed_at: read.snapshot().clone(),
        path: path.clone(),
        point: point.cloned(),
    }
}

async fn start(
    writer: &PathWriter,
    id: Uuid,
    selection: &PathSelection,
    text: &str,
) -> Arc<FixtureRecorder> {
    match Box::pin(writer.submit(id, selection, message("user", text), TurnCancel::new()))
        .await
        .unwrap()
    {
        PathSubmit::Started(recorder) => Arc::from(recorder),
        PathSubmit::AlreadyAccepted(_) => panic!("not a new submission"),
    }
}

async fn latest(db: &Database, path: &ConversationPathId) -> ConversationPoint {
    let read = Session::history(db).await.unwrap();
    read.conversation_path(path)
        .await
        .unwrap()
        .settled_turns()
        .last()
        .unwrap()
        .clone()
}

async fn setup() -> (PathWriter, Fixture, ConversationPathId) {
    let disk = tempfile::tempdir().unwrap();
    let (instance, db) = sqlite_fixture_db(&disk).await;
    let root = ConversationPathId {
        database: db.root_id().clone(),
        store: ROOT.into(),
    };
    let session = Session::try_new(crate::types::ConversationId("paths".into()), db.clone())
        .await
        .unwrap();
    let writer = PathWriter::fresh(session, AGENT.into(), Some(ECHO.into()))
        .await
        .unwrap();
    let selection = select(&db, &root, None).await;
    let a = start(&writer, Uuid::new_v4(), &selection, "A-input").await;
    let mut fx = Fixture::with_recorder(
        instance,
        writer.session(),
        a,
        false,
        Some(disk),
        TurnCancel::new(),
        path_response,
    )
    .await;
    fx.tools.register(Echo(fx.tool.clone()));
    fx.policies = ToolPolicyRegistry::new(
        [(
            ECHO.into(),
            ToolPolicy {
                approval: ApprovalRequirement::Never,
                ..Default::default()
            }
            .into(),
        )]
        .into(),
    );
    (writer, fx, root)
}

async fn finish(fx: &Fixture, recorder: &Arc<FixtureRecorder>, expected: &str) {
    let body = Box::pin(fx.run_with(recorder, &fx.input, None))
        .await
        .unwrap()
        .body;
    assert_eq!(body, expected);
    Box::pin(fx.settle(recorder, &body)).await.unwrap();
}

async fn refusal(writer: &PathWriter, selection: &PathSelection, expected: &str) {
    let res = Box::pin(writer.submit(
        Uuid::new_v4(),
        selection,
        message("user", "not-accepted"),
        TurnCancel::new(),
    ))
    .await;
    let error = res.err().expect("submission must refuse");
    assert!(format!("{error:#}").contains(expected), "{error:#}");
}

#[tokio::test]
async fn path_turns_keep_sibling_history_out_of_serialized_requests() {
    let (writer, fx, root) = Box::pin(setup()).await;
    Box::pin(finish(&fx, &fx.recorder, "A-reply")).await;
    let a = latest(&fx.db, &root).await;
    let at_a = select(&fx.db, &root, Some(&a)).await;
    let b_id = Uuid::new_v4();
    let b = start(&writer, b_id, &at_a, "B-only-input").await;
    let live = select(&fx.db, &root, Some(&a)).await;
    refusal(&writer, &live, "busy").await;
    assert_eq!(fx.db.snapshot().await.unwrap(), live.displayed_at);
    fx.assert_effects(1, 0, 0).await;
    assert!(matches!(
        Box::pin(writer.submit(b_id, &at_a, message("user", "B-only-input"), TurnCancel::new())).await.unwrap(),
        PathSubmit::AlreadyAccepted(id) if id == b.attempt.request_id
    ));
    // The pending turn cannot be re-entered from an old continuation.
    assert!(runtime::RuntimeRecorder::begin_turn(&*b, true).is_err());
    Box::pin(finish(&fx, &b, "B-only-reply")).await;
    refusal(&writer, &at_a, "stale path selection").await;
    let b_point = latest(&fx.db, &root).await;

    let at_b = select(&fx.db, &root, Some(&b_point)).await;
    let follow = start(&writer, Uuid::new_v4(), &at_b, "B-follow-up").await;
    Box::pin(finish(&fx, &follow, "B-follow-up-reply")).await;
    let b_tip = latest(&fx.db, &root).await;
    let at_b = select(&fx.db, &root, Some(&b_tip)).await;
    let interrupted = start(&writer, Uuid::new_v4(), &at_b, "B-interrupted").await;
    let body = Box::pin(fx.run_with(&interrupted, &fx.input, None))
        .await
        .unwrap()
        .body;
    assert_eq!(body, "B-interrupted-reply");
    let old_attempt = interrupted.attempt.clone();
    drop(interrupted); // Model and tool ran, but publication and completion did not.

    // An observed wait checkpoint is not a dormant start. No path turn can
    // resume it or steal its slot; once retired, the same start is dormant.
    let now = Utc::now();
    let checkpoint = crate::session::wait_resume::JobWaitCheckpoint::new(
        old_attempt.request_id.clone(),
        old_attempt.attempt_id.clone(),
        AGENT.into(),
        fx.db.snapshot().await.unwrap(),
        runtime::JobWaitIntent {
            model_sequence: 0,
            call_index: 0,
            call_id: "unobserved-child".into(),
            arguments: "{}".into(),
            child_session_db_id: "no-child-execution".into(),
            checkpointed_at: now,
            deadline: now + chrono::Duration::seconds(30),
            policy_timeout_seconds: 30,
        },
    );
    fx.session
        .lock()
        .await
        .record_job_wait_checkpoint(&checkpoint)
        .await
        .unwrap();
    let waiting = select(&fx.db, &root, Some(&a)).await;
    refusal(&writer, &waiting, "unsettled wait checkpoint").await;
    assert_eq!(fx.db.snapshot().await.unwrap(), waiting.displayed_at);
    fx.assert_effects(6, 2, 0).await;
    fx.session
        .lock()
        .await
        .finish_job_wait_checkpoint(&old_attempt.attempt_id, 0, 0)
        .await
        .unwrap();

    let at_a = select(&fx.db, &root, Some(&a)).await;
    let c_id = Uuid::new_v4();
    let c = start(&writer, c_id, &at_a, "C-input").await;
    let child = c.path.as_ref().unwrap().id.clone();
    assert_ne!(child, root);
    let cut = fx.db.snapshot().await.unwrap();
    let entry = fx.db.get_entry(&cut.tips()[0]).await.unwrap();
    assert!(entry.in_subtree(&child.store));
    assert!(entry.in_subtree(super::super::super::TURN_ATTEMPTS_STORE));
    assert!(!entry.in_subtree("entries"));
    let child_start = Session::history(&fx.db)
        .await
        .unwrap()
        .conversation_path(&child)
        .await
        .unwrap();
    assert_eq!(child_start.settled_turns(), std::slice::from_ref(&a));
    Box::pin(finish(&fx, &c, "C-reply")).await;
    let after_c = fx.db.snapshot().await.unwrap();
    assert_ne!(after_c, at_a.displayed_at);
    let retransmit = async |selection: &PathSelection, sender, text| {
        Box::pin(writer.submit(c_id, selection, message(sender, text), TurnCancel::new())).await
    };
    assert!(matches!(
        retransmit(&at_a, "user", "C-input").await.unwrap(),
        PathSubmit::AlreadyAccepted(id) if id == c.attempt.request_id
    ));

    // The same inherited reply can appear on a different path. Neither that
    // path, a different point at the same frontier, nor changed input is C's send.
    for (selection, sender, text) in [
        (&at_a, "user", "changed input"),
        (&at_a, "other user", "C-input"),
        (
            &PathSelection {
                path: child.clone(),
                point: Some(a.clone()),
                displayed_at: at_a.displayed_at.clone(),
            },
            "user",
            "C-input",
        ),
        (
            &PathSelection {
                path: root.clone(),
                point: Some(b_point),
                displayed_at: at_a.displayed_at.clone(),
            },
            "user",
            "C-input",
        ),
        (&select(&fx.db, &root, Some(&a)).await, "user", "C-input"),
    ] {
        let error = retransmit(selection, sender, text)
            .await
            .err()
            .expect("changed submission must not acknowledge C");
        assert!(
            error.to_string().contains("submission identity collision"),
            "{error:#}"
        );
    }
    assert_eq!(fx.db.snapshot().await.unwrap(), after_c);
    let wrong_path = select(&fx.db, &child, Some(&b_tip)).await;
    refusal(&writer, &wrong_path, "not on the displayed path").await;
    assert_eq!(fx.db.snapshot().await.unwrap(), wrong_path.displayed_at);

    let wire = fx.assert_effects(8, 3, 0).await;
    let b_follow = wire[3]["messages"].to_string();
    for marker in ["A-reply", "B-follow-up"]
        .into_iter()
        .chain(B_MARKERS.iter().copied())
    {
        assert!(
            b_follow.contains(marker),
            "positive control lost {marker}: {b_follow}"
        );
    }
    let b_replay = wire[3]["messages"].as_array().unwrap();
    assert!(
        b_replay
            .windows(2)
            .any(|pair| pair[0]["tool_calls"][0]["id"] == "call-B-only"
                && pair[1]["tool_call_id"] == "call-B-only"
                && pair[1]["role"] == "tool")
    );
    for request in &wire[6..] {
        let sent = request["messages"].to_string();
        assert!(sent.contains("A-reply") && sent.contains("C-input"));
        for marker in
            B_MARKERS
                .iter()
                .copied()
                .chain(["B-follow-up", "B-interrupted", "call-B-only"])
        {
            assert!(!sent.contains(marker), "leaked {marker}: {sent}");
        }
    }
    assert!(!wire[6]["messages"].to_string().contains("C-result"));
    assert!(
        wire[7]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|msg| msg["tool_call_id"] == "call-C"
                && msg["content"].as_str().unwrap().contains("C-result"))
    );

    let reopened = fx.reopened().await;
    let history = Session::history(&reopened).await.unwrap();
    let choices = history.conversation_paths().await.unwrap();
    assert_eq!(choices.len(), 2);
    assert_eq!(latest(&reopened, &root).await, b_tip);
    assert_eq!(
        history
            .conversation_path(&child)
            .await
            .unwrap()
            .settled_turns()
            .len(),
        2
    );
    let writer_session = writer.session();
    let session = writer_session.lock().await;
    assert_eq!(
        session
            .read_turn_attempt(&old_attempt.attempt_id)
            .await
            .unwrap(),
        Some(old_attempt)
    );

    // Supported resident catch-up refuses at its legacy format gate. Even
    // a reader missing that gate has no flat request row/command to adopt.
    let err = Session::resident_work_at(&reopened, history.snapshot(), None, None, |s| s == AGENT)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("requires legacy session history"));
    let txn = reopened
        .new_transaction_at(history.snapshot())
        .await
        .unwrap();
    assert!(
        txn.get_store::<Table<SessionEntry>>("entries")
            .await
            .unwrap()
            .search(|_| true)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        txn.get_store::<Table<crate::session::SessionCommandRequest>>(
            crate::session::SESSION_COMMANDS_STORE
        )
        .await
        .unwrap()
        .search(|_| true)
        .await
        .unwrap()
        .is_empty()
    );
}

#[tokio::test]
async fn path_execution_refuses_unscoped_context_before_dispatch() {
    let (writer, mut fx, root) = Box::pin(setup()).await;
    Box::pin(finish(&fx, &fx.recorder, "A-reply")).await;
    let a = latest(&fx.db, &root).await;
    let b = start(
        &writer,
        Uuid::new_v4(),
        &select(&fx.db, &root, Some(&a)).await,
        "B-only-input",
    )
    .await;
    Box::pin(finish(&fx, &b, "B-only-reply")).await;
    let c = start(
        &writer,
        Uuid::new_v4(),
        &select(&fx.db, &root, Some(&a)).await,
        "C-input",
    )
    .await;
    let at = fx.db.snapshot().await.unwrap();
    let mut ctx = fx.context.clone();
    ctx.turn_request_id = Some(c.attempt.request_id.clone());
    ctx.active_extensions
        .insert(crate::extensions::autocompact::NAME.into());
    let error = Box::pin(fx.run_ctx(&c, &at, None, &ctx)).await.unwrap_err();
    assert!(error.contains("compaction"), "{error}");
    ctx.active_extensions.clear();
    fx.hub
        .set_durable_context_grants(&[crate::extension::durable_context::DurableContextGrant {
            extension: "fixture-timetable".into(),
            required: true,
        }])
        .unwrap();
    let error = Box::pin(fx.run_ctx(&c, &at, None, &ctx)).await.unwrap_err();
    assert!(error.contains("durable context"), "{error}");
    assert_eq!(fx.db.snapshot().await.unwrap(), at);
    fx.assert_effects(3, 1, 0).await;
    drop(c);

    // Simulate an incompatible writer preloading a bus-only summary. This
    // format cannot select its coverage, so it refuses rather than flattening.
    let txn = fx.db.new_transaction().await.unwrap();
    let mut summary = message(AGENT, "B-only-cached-summary");
    summary.entry_type = EntryType::Summary;
    txn.get_store::<Table<SessionEntry>>("entries")
        .await
        .unwrap()
        .insert(summary)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let unsupported = select(&fx.db, &root, Some(&a)).await;
    refusal(&writer, &unsupported, "legacy").await;
    fx.assert_effects(3, 1, 0).await;
}

#[tokio::test]
async fn path_submission_refuses_unscoped_durable_timetable_state() {
    use crate::extension::durable_context::{
        CommittedContribution, ContextContribution, ContributionIdentity, read_at,
        stage_contribution,
    };
    let (writer, fx, root) = Box::pin(setup()).await;
    Box::pin(finish(&fx, &fx.recorder, "A-reply")).await;
    let a = latest(&fx.db, &root).await;
    let b = start(
        &writer,
        Uuid::new_v4(),
        &select(&fx.db, &root, Some(&a)).await,
        "B-only-input",
    )
    .await;
    Box::pin(finish(&fx, &b, "B-only-reply")).await;
    // Exercise the real durable contribution record, including the strategy
    // state. This simulates a writer persisting state without path scope.
    let txn = fx.db.new_transaction().await.unwrap();
    let contribution = CommittedContribution {
        identity: ContributionIdentity {
            version: 1,
            session_db_id: fx.db.root_id().to_string(),
            agent_name: AGENT.into(),
            scope: "session".into(),
            extension: "fixture-timetable".into(),
            request_id: b.attempt.request_id.clone(),
        },
        contribution: ContextContribution {
            messages: vec!["B-only-timetable".into()],
            state: Some(json!({"timetable":"B-only-timetable"})),
        },
    };
    stage_contribution(&txn, contribution.clone())
        .await
        .unwrap();
    let saved = Snapshot::from([txn.commit().await.unwrap()]);
    assert_eq!(read_at(&fx.db, &saved).await.unwrap(), [contribution]);
    let selection = select(&fx.db, &root, Some(&a)).await;
    refusal(&writer, &selection, "context_contributions").await;
    assert_eq!(fx.db.snapshot().await.unwrap(), saved);
    fx.assert_effects(3, 1, 0).await;
}
