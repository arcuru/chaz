//! Pre-send observations only. Both synthetic routes are permitted for this
//! text-only fixture; neither installation has a transport.
use super::*;
use crate::{
    config::{ModelApi, ReasoningControl},
    db_kind::{KIND_SESSION, write_marker},
    inference::{Mode, Refusal, Resolved, RouteLimits, Selection},
    session::{
        AgentRef, CallId,
        executor_enrollment::custody::{
            Installation,
            route::{Api, Egress, Request},
            tests::{BASE, UNLOCK, enrolled},
        },
        update_meta_on_db,
    },
};
use eidetica::auth::{AuthKey, Permission};

mod chat;

fn route(c: &crate::inference::Candidate) -> anyhow::Result<Request<'_>> {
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
async fn require_current_home(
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
                    && agent.database().auth_identity()
                        == Some(&eidetica::auth::SigKey::from_pubkey(&key))
            }),
        "cannot verify current session home"
    );
    Ok(())
}

async fn observe<'a>(
    shared: &Instance,
    db: &Database,
    agent: &AgentDb,
    local: &Installation,
    pinned: &'a AgentDbConfig,
    selection: &Selection<'_>,
) -> anyhow::Result<Resolved<'a>> {
    Box::pin(observe_excluding(
        shared, db, agent, local, pinned, selection, None,
    ))
    .await
}

async fn observe_excluding<'a>(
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

#[tokio::test]
async fn pinned_fixture_checks_current_executor_for_each_candidate() -> anyhow::Result<()> {
    for mode in [Mode::Prefer, Mode::Require] {
        Box::pin(exercise(mode)).await?;
    }
    Ok(())
}

async fn attach(db: &Database, id: &ID, member: &eidetica::PublicKey) -> anyhow::Result<()> {
    write_marker(db, KIND_SESSION, "fixture").await?;
    let tx = db.new_transaction().await?;
    tx.get_settings()?
        .set_auth_key(member, AuthKey::active(None, Permission::Write(10)))
        .await?;
    tx.commit().await?;
    update_meta_on_db(db, |meta| {
        meta.agents.push(AgentRef {
            db_id: id.to_string(),
            display_name: AGENT.into(),
            home_pubkey: Some(member.to_string()),
        })
    })
    .await?;
    Ok(())
}

async fn exercise(mode: Mode) -> anyhow::Result<()> {
    let (shared, mut user, db) = crate::session::test_helpers::test_session_db().await;
    let mut cfg = config(A);
    cfg.inference = Some(profile("old"));
    let (agent, member) = create_agent_db(&mut user, AGENT, &cfg, &AgentMeta::default()).await?;
    let id = agent.id();
    let session = session(&db).await;
    Session::fixture_join_agent(&session, &agent).await?;
    attach(&db, &id, &member).await?;
    let dir = tempfile::tempdir()?;
    let x = Box::pin(enrolled(
        &dir.path().join("x"),
        agent.database(),
        &db,
        "router",
        "old",
    ))
    .await?;
    let y = Box::pin(enrolled(
        &dir.path().join("y"),
        agent.database(),
        &db,
        "private",
        "old",
    ))
    .await?;
    assert_ne!(x.executor(), y.executor());

    submit(&db, &db.snapshot().await?, &id, select("small"), true).await;
    let before = db.snapshot().await?;
    let (input, attempt, recorder) = Box::pin(Session::submit_pinned_fixture(
        session,
        agent.clone(),
        message("user", "answer"),
        AGENT.into(),
        TurnCancel::new(),
        intent::Submission::OneCall {
            observed: Box::pin(ObservedChoice::read_at(&db, &before, &id)).await?,
            request: AnswerRequest {
                mode,
                alias: Some("flash".into()),
                candidate: Some("o".into()),
                reasoning: Some(Effort(ReasoningEffort::High)),
            },
        },
    ))
    .await?;
    let call = CallId {
        request: attempt.request_id.as_str().into(),
        branch: recorder.identity.execution_id.unwrap(),
        model_sequence: 0,
    };
    // A sibling changes the inherited alias. A later pin changes both the
    // display name and wire model. Neither edits the accepted input.
    submit(&db, &before, &id, select("flash"), true).await;
    assert_eq!(
        agreed(&db, &db.snapshot().await?, &id)
            .await
            .alias
            .as_deref(),
        Some("flash")
    );
    let mut renamed = serde_json::to_value(profile("new"))?;
    renamed["aliases"][0]["display_name"] = json!("Renamed");
    cfg.inference = Some(serde_json::from_value(renamed)?);
    agent.write_config(&cfg).await?;
    assert!(Session::update_agent_pin(&db, &agent).await?.is_some());
    let at = db.snapshot().await?;
    let history = Session::history(&db).await?;
    let (pinned, defaults, request) =
        Box::pin(history.accepted_selection(&input, &agent, &call)).await?;
    let selection = Selection {
        intent: &defaults.intent(),
        request: Some(request.as_ref().unwrap().borrowed()),
        worker_or_preset: None,
        needs_tools: false,
        modalities: &[],
        required_input: None,
        requested_output: 4000,
        fallback_context: 8192,
    };
    let check = |local| Box::pin(observe(&shared, &db, &agent, local, &pinned, &selection));
    let exact = check(&x).await?;
    assert_eq!(exact.alias.display_name, "Flash");
    assert_eq!(exact.candidate.id, "o");
    assert_eq!(exact.candidate.wire_model, "old");
    assert_eq!(
        exact.reasoning,
        Some(ReasoningControl::Object(ReasoningEffort::High))
    );
    assert_eq!(exact.fallback, None);
    let tx = agent.database().new_transaction().await?;
    tx.get_settings()?.revoke_auth_key(x.executor()).await?;
    tx.commit().await?;
    assert_eq!(
        check(&x).await.unwrap_err().downcast::<Refusal>()?,
        Refusal::NoEligibleRoute
    );
    assert_eq!(x.lookups(), 1);
    let other = check(&y).await;
    match mode {
        Mode::Prefer => {
            let fallback = other?;
            assert_eq!(fallback.alias.id, "small");
            assert_eq!(fallback.candidate.id, "t");
            assert_eq!(fallback.candidate.wire_model, "old");
            assert_eq!(fallback.reasoning, None);
            assert_eq!(fallback.fallback, Some(Refusal::NoEligibleRoute));
            assert_eq!(y.lookups(), 1);
        }
        Mode::Require => {
            assert_eq!(
                other.unwrap_err().downcast::<Refusal>()?,
                Refusal::NoEligibleRoute
            );
            assert_eq!(y.lookups(), 0);
        }
    }
    assert_eq!(db.snapshot().await?, at);
    Ok(())
}
