use super::{super::super::*, *};
use anyhow::Result;
use chaz_core::{
    agent_db::{AgentDbConfig, AgentMeta},
    hosted_index::DbEntry,
    session::RecordRef,
};
use eidetica::{Database, Transaction, crdt::Doc};
use serde_json::json;
use std::time::Duration;

#[path = "../../../../../../lib/tests/support/session_descriptor.rs"]
mod wire;
use wire::{atom, wire_store};

wire_store!(DescriptorStore, "chaz/conversation-contract:v1");
wire_store!(PinStore, "chaz/conversation-agent-pins:v1");
wire_store!(ConversationStore, "chaz/conversation:v1");
wire_store!(IntentStore, "chaz/conversation-inference-intent:v1");

async fn stage_descriptor(txn: &Transaction, db: &Database, alias: bool) -> Result<()> {
    let (key, value) = wire::pinned_descriptor(db.root_id(), alias);
    txn.get_store::<DescriptorStore>("conversation_contract_v1")
        .await?
        .0
        .set(key, value)
        .await?;
    Ok(())
}

async fn stage_pin(txn: &Transaction, config: &RecordRef) -> Result<()> {
    let (key, value) = atom(json!({"version":1,"update":false,"config":config}).to_string());
    txn.get_store::<PinStore>("conversation_agent_pins_v1")
        .await?
        .0
        .set(key, value)
        .await?;
    Ok(())
}

async fn append(
    db: &Database,
    parents: &Snapshot,
    sequence: u64,
    operation: &str,
    text: &str,
    agent: &ID,
    intent: &str,
) -> Result<()> {
    let txn = db.new_transaction_at(parents).await?;
    let (key, value) = atom(
        json!({
            "version": 1, "op_id": operation, "branch_id": "fixture", "causal_seq": sequence,
            "observed": { "database": db.root_id(), "frontier": parents },
            "kind": "Append", "targets": [],
            "facts": [{ "payload_version": 1,
                "payload": { "kind": "Input", "sender": "user", "text": text } }],
            "outputs": [{ "fact": {"database": db.root_id(), "operation": operation, "index": 0},
                "view": {"Message": "User"}, "decoder_version": 1 }]
        })
        .to_string(),
    );
    txn.get_store::<ConversationStore>("conversation_v1")
        .await?
        .0
        .set(key, value)
        .await?;
    txn.get_store::<IntentStore>("conversation_inference_intent_v1")
        .await?
        .0
        .set(agent.to_string(), intent)
        .await?;
    txn.commit().await?;
    Ok(())
}

async fn wait_for_cut(app: &mut App, wake: &tokio::sync::Notify, cut: &Snapshot) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            presentation::apply_latest(app, |_, _| panic!("legacy derivation on a pinned tab"));
            if app.active().live.covered.as_ref() == Some(cut) {
                return;
            }
            assert!(
                app.active().live.error.is_none(),
                "{:?}",
                app.active().live.error
            );
            wake.notified().await;
        }
    })
    .await
    .expect("watched pinned projection");
}

async fn make_session(registry: &chaz_core::session::SessionRegistry) -> Result<Database> {
    let mut account = registry.user_lock().await;
    let key = account.get_default_key()?;
    Ok(account.create_database(Doc::new(), &key).await?)
}

pub(in crate::bridge::tui::inference) async fn watch_pinned(
    app: &mut App,
    notify: presentation::Sender,
) -> Result<()> {
    use crate::bridge::tui::Observation;

    let mut watch =
        presentation::SessionWatch::open(&app.active().session_db, notify, false).await?;
    watch.initial().await.map_err(anyhow::Error::msg)?;
    let tab = app.active_mut();
    tab.live.pinned_observer = true;
    tab.live.observation = Some(Observation {
        id: presentation::next_id(),
        active_tool: None,
        watch,
        _forwarder: None,
    });
    Ok(())
}

#[tokio::test]
async fn pinned_status_labels_one_answer_and_hides_stale_transport() -> Result<()> {
    use super::super::tests::{fixture_snapshot, recorded, screen};
    use crate::bridge::tui::session_picker_tests::test_tab_with_instance;

    let (_instance, tab) = test_tab_with_instance().await;
    let mut app = App::new(HashSet::new(), tab);
    let (notify, wake) = presentation::channel();
    watch_pinned(&mut app, notify.clone()).await?;

    let agent = ID::from_bytes("addressed-agent");
    let mut snapshot = fixture_snapshot(&app, agent.clone());
    let mut sent = recorded(&snapshot.defaults.binding);
    sent.call.model_sequence = 0;
    sent.one_call = Some(chaz_core::inference::AnswerRequest {
        mode: Mode::Prefer,
        alias: Some("second".into()),
        candidate: None,
        reasoning: Some(Reasoning::Effort(chaz_core::config::ReasoningEffort::None)),
    });
    // Equal display sender and body cannot identify the answered row.
    let mut earlier = fixture_snapshot(&app, agent).rows.remove(0);
    earlier.representation_id.as_mut().unwrap().operation = "earlier".into();
    snapshot.rows.insert(0, earlier);
    let apply_projection = |app: &mut App, snapshot| {
        apply(
            app.active_mut(),
            Ok(Projection::new(snapshot, None, "chaz".into())),
        );
    };
    snapshot.published_send = Some(sent.clone());
    apply_projection(&mut app, snapshot);
    let drawn = screen(&mut app);
    assert!(drawn.contains("chaz (answer #2):"), "{drawn}");
    assert!(drawn.contains("Actually sent: answer #2 · reasoning.effort=none · requested-old (old-candidate) · transport 1"), "{drawn}");
    assert!(
        drawn.contains("Provider-reported model: reported-other"),
        "{drawn}"
    );
    assert!(drawn.contains("Next default: reasoning high"), "{drawn}");
    assert!(
        drawn.contains("Accepted request (prefer): answer #2 · reasoning none · alias second"),
        "{drawn}"
    );

    let held = notify.hold_reads().await;
    let db = &app.active().session_db;
    chaz_core::session::update_meta_on_db(db, |meta| meta.name = Some("new cut".into())).await?;
    let next = db.snapshot().await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while app.active().live.snapshot_started().is_none() {
            wake.notified().await;
        }
    })
    .await?;
    assert!(app.active().live.covered.is_some());
    let waiting = screen(&mut app);
    assert!(
        waiting.contains("waiting for pinned observation"),
        "{waiting}"
    );
    assert!(waiting.contains("Actually sent: unavailable"), "{waiting}");
    assert!(
        waiting.contains("Accepted request: unavailable"),
        "{waiting}"
    );
    assert!(!waiting.contains("alias second") && !waiting.contains("Fallback reason:"));
    assert!(!waiting.contains("requested-old") && !waiting.contains("reported-other"));
    drop(held);
    let watch = &app.active().live.observation.as_ref().unwrap().watch;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !watch.has_snapshot(&next) {
            wake.notified().await;
        }
    })
    .await?;
    assert!(app.active().live.snapshot_started().is_none());
    let unapplied = screen(&mut app);
    assert!(
        unapplied.contains("Actually sent: unavailable"),
        "{unapplied}"
    );
    assert!(
        unapplied.contains("Accepted request: unavailable"),
        "{unapplied}"
    );
    // The test injects the next typed projection in place of this watch result.
    app.active()
        .live
        .observation
        .as_ref()
        .unwrap()
        .watch
        .take()
        .unwrap();

    let mut snapshot = fixture_snapshot(&app, sent.agent.clone());
    snapshot.published_send = Some(RecordedSend {
        reasoning: None,
        provider_model: None,
        ..sent.clone()
    });
    apply_projection(&mut app, snapshot);
    let omitted = screen(&mut app);
    assert!(
        omitted.contains("Actually sent: answer #1 · reasoning omitted"),
        "{omitted}"
    );
    assert!(
        omitted.contains("Provider-reported model: unavailable"),
        "{omitted}"
    );

    let mut snapshot = fixture_snapshot(&app, sent.agent.clone());
    snapshot.published_send = Some(RecordedSend {
        agent: ID::from_bytes("foreign"),
        ..sent
    });
    apply_projection(&mut app, snapshot);
    let foreign = screen(&mut app);
    assert!(foreign.contains("Actually sent: unavailable"), "{foreign}");
    assert!(
        foreign.contains("Accepted request: unavailable"),
        "{foreign}"
    );
    assert!(!foreign.contains("(answer #1)") && !foreign.contains("requested-old"));

    // Restore a real projection shape before injecting a blocked refresh.
    let mut snapshot = fixture_snapshot(&app, ID::from_bytes("addressed-agent"));
    snapshot.published_send = Some(recorded(&snapshot.defaults.binding));
    apply_projection(&mut app, snapshot);
    apply(app.active_mut(), Err("fixture blocked refresh".into()));
    let blocked = screen(&mut app);
    assert!(blocked.contains("pinned observation blocked"), "{blocked}");
    assert!(blocked.contains("Actually sent: unavailable"), "{blocked}");
    assert!(
        blocked.contains("Accepted request: unavailable"),
        "{blocked}"
    );
    assert!(!blocked.contains("requested-old") && !blocked.contains("reported-other"));
    Ok(())
}

#[tokio::test]
async fn pinned_tab_opens_refreshes_and_rebinds_without_legacy_writes() -> Result<()> {
    // No configured model backend, extension, or live service; all DBs are disposable.
    let (_instance, server, backend, fixture_app) = view::list_tests::fixture().await;
    let registry = server.registry();
    let db = make_session(registry).await?;
    let profile = serde_json::from_value(json!({
        "version": 2,
        "default_alias": "quick",
        "aliases": [{"id":"quick","display_name":"Quick",
            "default_reasoning":{"effort":"low"},"candidates":["route"]}],
        "candidates": [{"id":"route","backend_id":"fixture","wire_model":"pinned-model",
            "api":"chat-completions","reasoning_dialect":"object","supported_efforts":["low"]}]
    }))?;
    let (agent, pubkey) = registry
        .create_new_agent_db(
            "addressed",
            &AgentDbConfig {
                inference: Some(profile),
                ..Default::default()
            },
            &AgentMeta::default(),
        )
        .await?;
    let agent_id = agent.id();
    let agent_cut = agent.database().snapshot().await?;
    let (_, config) = agent.read_config_bound(&agent_cut).await?;
    server.agent_index().register(DbEntry {
        db_id: agent_id.clone(),
        display_name: "addressed".into(),
        pubkey: pubkey.clone(),
    });
    // A label lookup would select this root instead of the signed pin.
    server.agent_index().register(DbEntry {
        db_id: ID::from_bytes("unrelated-root"),
        display_name: "addressed".into(),
        pubkey,
    });
    let root = db.new_transaction().await?;
    stage_descriptor(&root, &db, true).await?;
    stage_pin(&root, &config).await?;
    let pin = Snapshot::from([root.commit().await?]);
    let first = "c52f9d5a-b2be-42e1-8123-16c927f621a6";
    append(&db, &pin, 1, first, "signed question", &agent_id, "{}").await?;
    let first_cut = db.snapshot().await?;
    let before = server.registered_session_ids().await;
    let group_cut = registry.chaz_group().snapshot().await?;
    let peer_cut = registry.chaz_peer().snapshot().await?;
    let (notify, wake) = presentation::channel();
    let (approval_tx, mut approvals) = mpsc::channel(1);
    let (models_tx, _) = mpsc::channel(1);
    let secrets = SecretStore::new(registry.chaz_peer().clone()).await;
    let tab = open_live_tab(
        server.clone(),
        backend.clone(),
        db.clone(),
        approval_tx.clone(),
        notify.clone(),
    )
    .await
    .map_err(anyhow::Error::msg)?;
    assert!(tab.live.pinned_observer);
    let mut app = App::new(HashSet::new(), tab);
    app.input = "draft from this Session".into();
    app.cursor = app.input.len();
    wait_for_cut(&mut app, &wake, &first_cut).await;
    assert_eq!(app.active().current_agent, "addressed");
    let row = &app.active().live.pinned_view.as_ref().unwrap().rows()[0];
    assert_eq!(row.representation_id.as_ref().unwrap().operation, first);
    assert!(app.active().entries.is_empty() && app.active().live.entry_ids.is_empty());
    let text = super::super::tests::screen(&mut app);
    assert!(text.contains("signed question"), "{text}");
    assert!(
        text.contains("Next default: reasoning low · alias quick"),
        "{text}"
    );
    assert!(text.contains("Actually sent: unavailable"), "{text}");
    assert!(text.contains("Pinned Session · read-only"), "{text}");
    assert_eq!(db.snapshot().await?, first_cut);

    let left = "4427e7ad-b5a7-45d7-897c-6370da5fd1d0";
    append(
        &db,
        &first_cut,
        2,
        left,
        "another native row",
        &agent_id,
        r#"{"by_alias":{"quick":{"reasoning":"provider_default"}}}"#,
    )
    .await?;
    let left_cut = db.snapshot().await?;
    wait_for_cut(&mut app, &wake, &left_cut).await;
    let screen = super::super::tests::screen(&mut app);
    assert!(
        screen.contains("another native row") && screen.contains("reasoning provider default"),
        "{screen}"
    );

    let right = "615f1881-6fea-49ed-8859-6a1c32555509";
    append(
        &db,
        &first_cut,
        2,
        right,
        "concurrent native row",
        &agent_id,
        r#"{"by_alias":{"quick":{"reasoning":{"effort":"low"}}}}"#,
    )
    .await?;
    let merged = db.snapshot().await?;
    let watch = &app.active().live.observation.as_ref().unwrap().watch;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !watch.has_snapshot(&merged) {
            wake.notified().await;
        }
    })
    .await?;
    let held = notify.hold_reads().await;

    // A same-name lookalike cannot replace the addressed root. An explicit
    // host outside the signed pins blocks defaults rather than falling back.
    chaz_core::session::update_meta_on_db(&db, |meta| {
        meta.host_agent_db_id = Some(ID::from_bytes("unrelated-root").to_string());
    })
    .await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while app.active().live.snapshot_started().is_none() {
            wake.notified().await;
        }
    })
    .await?;
    // The newer request has started but cannot finish yet. Even a complete
    // buffered result at the previous cut must not be installed now.
    assert!(!presentation::apply_latest(&mut app, |_, _| panic!(
        "ordinary fallback"
    )));
    assert_eq!(app.active().live.covered.as_ref(), Some(&left_cut));
    drop(held);
    tokio::time::timeout(Duration::from_secs(10), async {
        while app.active().live.error.is_none() {
            presentation::apply_latest(&mut app, |_, _| panic!("ordinary fallback"));
            if app.active().live.error.is_none() {
                wake.notified().await;
            }
        }
    })
    .await?;
    assert!(
        app.active()
            .live
            .error
            .as_deref()
            .unwrap()
            .contains("no pinned Agent")
    );
    let screen = super::super::tests::screen(&mut app);
    assert!(
        screen.contains("pinned observation blocked") && screen.contains("another native row"),
        "{screen}"
    );
    assert!(
        !screen.contains("concurrent native row"),
        "superseded projection reached the UI"
    );
    let (rebind_tx, mut rebind_rx) = mpsc::channel(1);
    reconnect::request_tabs(
        &mut app,
        &server,
        &backend,
        &approval_tx,
        &notify,
        &rebind_tx,
    );
    assert!(
        app.active().live.rebind_task.is_none(),
        "snapshot errors do not poll/reopen"
    );
    chaz_core::session::update_meta_on_db(&db, |meta| {
        meta.host_agent_db_id = Some(agent_id.to_string());
    })
    .await?;
    let recovered = db.snapshot().await?;
    // The installed stream, not a newly registered runtime, recovers.
    tokio::time::timeout(Duration::from_secs(10), async {
        while app.active().live.error.is_some() {
            wake.notified().await;
            presentation::apply_latest(&mut app, |_, _| panic!("ordinary fallback"));
        }
    })
    .await?;
    wait_for_cut(&mut app, &wake, &recovered).await;
    let screen = super::super::tests::screen(&mut app);
    assert!(
        screen.contains("divergent pinned choices") && screen.contains("concurrent native row"),
        "{screen}"
    );
    assert!(!screen.contains("reasoning provider default"), "{screen}");

    // Exercise the command boundary while the watch isn't available, not
    // just the protected keyboard path while the tab is healthy.
    reconnect::suspend_tab(app.active_mut());
    assert!(super::super::tests::screen(&mut app).contains("pinned observation blocked"));
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    assert!(input::handle_chat_key(&mut app, enter).is_none());
    input::handle_paste(&mut app, "unexpected paste".into());
    for action in [
        ChatAction::SendMessage("unexpected submit".into()),
        ChatAction::Dispatch(Command::Model(Some("legacy override".into()))),
        ChatAction::OpenSettings(SettingsScope::Session),
    ] {
        app.operations.notice = None;
        handle_chat_action(
            action,
            &mut app,
            &server,
            &backend,
            &secrets,
            &approval_tx,
            &notify,
            &models_tx,
        );
        assert!(
            app.operations
                .notice
                .as_deref()
                .is_some_and(|s| s.contains("read-only"))
        );
    }
    assert_eq!(app.mode, TuiMode::Chat);
    assert_eq!(app.input, "draft from this Session");

    let mut rebind = async |app: &mut App| {
        reconnect::request_tabs(app, &server, &backend, &approval_tx, &notify, &rebind_tx);
        let Some(reconnect::ResultMessage::Tab { ticket, reopened }) =
            tokio::time::timeout(Duration::from_secs(10), rebind_rx.recv())
                .await
                .unwrap()
        else {
            panic!("reopened observation")
        };
        (ticket, reopened)
    };
    let (stale_ticket, stale) = rebind(&mut app).await;
    reconnect::suspend_tab(app.active_mut());
    let (ticket, reopened) = rebind(&mut app).await;
    assert!(reconnect::apply_retry(&mut app, ticket, *reopened).is_some());
    wait_for_cut(&mut app, &wake, &recovered).await;
    let stale_error = reconnect::Reopened {
        id: stale.id.clone(),
        incarnation: stale.incarnation,
        result: Err("stale failure".into()),
    };
    assert!(reconnect::apply_retry(&mut app, stale_ticket, *stale).is_none());
    assert!(reconnect::apply_retry(&mut app, stale_ticket, stale_error).is_none());
    assert_eq!(app.active().live.covered.as_ref(), Some(&recovered));
    assert!(app.active().live.error.is_none());
    assert_eq!(app.input, "draft from this Session");

    assert_eq!(server.registered_session_ids().await, before);
    assert!(!server.is_watching_session(&db.root_id().to_string()).await);
    assert!(approvals.try_recv().is_err());
    assert_eq!(db.snapshot().await?, recovered);
    assert_eq!(agent.database().snapshot().await?, agent_cut);
    assert_eq!(registry.chaz_group().snapshot().await?, group_cut);
    assert_eq!(registry.chaz_peer().snapshot().await?, peer_cut);

    // The renderer receives the validated reply cue separately from the
    // body; a synthetic cue needs no fabricated legacy entry or routing ID.
    let tab = app.active_mut();
    tab.live
        .pinned_view
        .as_mut()
        .unwrap()
        .snapshot
        .rows
        .last_mut()
        .unwrap()
        .reply_to = Some("signed question".into());
    tab.touch_transcript();
    assert!(super::super::tests::screen(&mut app).contains("Reply to: signed question"));
    assert!(app.active().live.entry_ids.is_empty());

    // Linear legacy opens as an ordinary tab. A v1 pinned contract is not promoted.
    let legacy = open_live_tab(
        server.clone(),
        backend.clone(),
        fixture_app.active().session_db.clone(),
        approval_tx.clone(),
        notify.clone(),
    )
    .await
    .map_err(anyhow::Error::msg)?;
    assert!(!legacy.live.pinned_observer);
    let v1 = make_session(registry).await?;
    let tx = v1.new_transaction().await?;
    stage_descriptor(&tx, &v1, false).await?;
    tx.commit().await?;
    assert!(
        !Session::history(&v1)
            .await?
            .has_pinned_client_descriptor()
            .await?
    );
    drop((app, legacy));
    notify.drain().await;
    server.shutdown().await;
    Ok(())
}
