use super::*;
use crate::{
    agent_db::AgentMeta,
    hosted_index::DbEntry,
    inference::import_preview::tests::{fixture, review, selection},
    session::{
        executor_enrollment::{custody::route::Request, enroll_fixture},
        test_helpers::make_registry,
    },
};
use eidetica::entry::ID;
use std::cell::Cell;

const BASE: &str = "https://private-import.example.invalid:8443/api/v1";
const OTHER_BASE: &str = "https://private-import.example.invalid:8443/api/v2";
const SLOT: &str = "private-source-slot-one";
const OTHER_SLOT: &str = "private-source-slot-two";
const TOKEN: &str = "private-import-synthetic-token";
const DIR: &str = "private-import-custody-path";
const UNLOCK: Unlock<'static> = Unlock {
    login: "private-import-login-password",
    store: "private-import-store-password",
};

fn set_endpoint(config: &mut Config, base: &str) {
    config.backends.as_mut().unwrap()[1].api_base = Some(base.into());
}

fn assert_private_absent(bytes: &[u8]) {
    for value in [
        BASE,
        OTHER_BASE,
        SLOT,
        OTHER_SLOT,
        TOKEN,
        DIR,
        UNLOCK.login,
        UNLOCK.store,
        "endpoint-password-sentinel",
        "query-sentinel",
        "private-key-ref-sentinel",
    ] {
        assert!(
            !bytes
                .windows(value.len())
                .any(|part| part == value.as_bytes())
        );
    }
}

async fn assert_refused_before_lookup(
    source: Source<'_>,
    confirmation: Option<&Confirmation>,
    expected: ImportRefusal,
) -> anyhow::Result<()> {
    let parent = tempfile::tempdir()?;
    let path = parent.path().join(DIR);
    let lookups = Cell::new(0);
    let result = source
        .provision(confirmation, &path, &UNLOCK, |_| {
            lookups.set(lookups.get() + 1);
            // The source would return a token for either slot. Denial must
            // come from confirmation, not the secret being unavailable.
            Some(TOKEN)
        })
        .await;
    assert_eq!(lookups.get(), 0, "source slot was queried before refusal");
    assert!(!path.exists(), "custody was provisioned before refusal");
    let Err(error) = result else {
        panic!("private import unexpectedly succeeded");
    };
    assert_eq!(error, expected);
    assert_private_absent(format!("{error:?}").as_bytes());
    Ok(())
}

#[tokio::test]
async fn portable_and_local_approval_are_separate() -> anyhow::Result<()> {
    let (mut config, agent, root) = fixture();
    let selection = selection(&root);
    let reviewed = review(&config, &agent, &selection);
    let source = Source {
        config: &config,
        agent: &agent,
        selection: &selection,
        reviewed: Some(&reviewed),
        slot: SLOT,
    };
    // The portable preview accepts this synthetic userinfo/query endpoint,
    // but it cannot become a local custody route.
    assert_refused_before_lookup(source, None, ImportRefusal::InvalidLocalBinding).await?;
    set_endpoint(&mut config, BASE);
    let source = Source {
        config: &config,
        agent: &agent,
        selection: &selection,
        reviewed: Some(&reviewed),
        slot: SLOT,
    };
    let confirmation = source.local_binding().unwrap().confirm();
    assert_refused_before_lookup(
        Source {
            reviewed: None,
            ..source
        },
        Some(&confirmation),
        ImportRefusal::PortableApprovalRequired,
    )
    .await?;
    assert_refused_before_lookup(source, None, ImportRefusal::ConfirmationRequired).await
}

async fn refuse_drift(base: &str, slot: &str) -> anyhow::Result<()> {
    let (mut config, agent, root) = fixture();
    set_endpoint(&mut config, BASE);
    let selection = selection(&root);
    let reviewed = review(&config, &agent, &selection);
    let confirmation = Source {
        config: &config,
        agent: &agent,
        selection: &selection,
        reviewed: Some(&reviewed),
        slot: SLOT,
    }
    .local_binding()
    .unwrap()
    .confirm();
    set_endpoint(&mut config, base);
    assert_refused_before_lookup(
        Source {
            config: &config,
            agent: &agent,
            selection: &selection,
            reviewed: Some(&reviewed),
            slot,
        },
        Some(&confirmation),
        ImportRefusal::ConfirmationChanged,
    )
    .await
}

#[tokio::test]
async fn same_backend_endpoint_drift_refuses_before_lookup() -> anyhow::Result<()> {
    refuse_drift(OTHER_BASE, SLOT).await
}

#[tokio::test]
async fn same_endpoint_slot_drift_refuses_before_lookup() -> anyhow::Result<()> {
    refuse_drift(BASE, OTHER_SLOT).await
}

#[tokio::test]
async fn local_confirmation_cannot_move_to_a_different_reviewed_source() -> anyhow::Result<()> {
    let (mut config, agent, root) = fixture();
    set_endpoint(&mut config, BASE);
    let selection = selection(&root);
    let reviewed = review(&config, &agent, &selection);
    let source = Source {
        config: &config,
        agent: &agent,
        selection: &selection,
        reviewed: Some(&reviewed),
        slot: SLOT,
    };
    let confirmation = source.local_binding().unwrap().confirm();
    let other_root = ID::from_bytes(b"another-test-agent");
    for selected in [
        Selection {
            source_peer: "another-peer",
            ..selection
        },
        Selection {
            agent_root: &other_root,
            ..selection
        },
    ] {
        let newly_reviewed = review(&config, &agent, &selected);
        assert_refused_before_lookup(
            Source {
                selection: &selected,
                reviewed: Some(&newly_reviewed),
                ..source
            },
            Some(&confirmation),
            ImportRefusal::ConfirmationChanged,
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn exact_approval_provisions_and_reopens_only_the_selected_route() -> anyhow::Result<()> {
    let (shared, registry) = make_registry().await;
    let (_, session) = registry.create_session(Some("room")).await?;
    let (mut config, legacy, _) = fixture();
    let (agent_db, pubkey) = registry
        .create_new_agent_db("alpha", &legacy, &AgentMeta::default())
        .await?;
    let entry = DbEntry {
        db_id: agent_db.id(),
        display_name: "alpha".into(),
        pubkey,
    };
    registry
        .attach_agent_to_session(&session.root_id().to_string(), &entry)
        .await?;
    let agent = agent_db.database();
    let legacy = agent_db.read_config().await?;
    let cuts_before = (agent.snapshot().await?, session.snapshot().await?);
    set_endpoint(&mut config, BASE);
    let selection = selection(agent.root_id());
    let reviewed = review(&config, &legacy, &selection);
    let source = Source {
        config: &config,
        agent: &legacy,
        selection: &selection,
        reviewed: Some(&reviewed),
        slot: SLOT,
    };
    let confirmation = source.local_binding().unwrap().confirm();
    let mut unchanged = legacy.clone();
    unchanged.inference = Some(reviewed.profile.clone());
    assert!(
        Source {
            agent: &unchanged,
            ..source
        }
        .local_binding()
        .unwrap()
            == confirmation.0
    );

    let parent = tempfile::tempdir()?;
    let path = parent.path().join(DIR);
    let lookups = Cell::new(0);
    let install = source
        .provision(Some(&confirmation), &path, &UNLOCK, |slot| {
            lookups.set(lookups.get() + 1);
            (slot == SLOT).then_some(TOKEN)
        })
        .await
        .unwrap();
    assert_eq!(lookups.get(), 1);
    assert!(path.join("private.db").is_file());
    assert_eq!(
        (agent.snapshot().await?, session.snapshot().await?),
        cuts_before
    );
    let request = Request {
        backend: "portable-backend",
        base: BASE,
        api: Api::Chat,
        model: "fixture/example:v2",
        egress: Some(Egress::Direct),
        redirect: false,
        overrides: false,
    };
    let wrong_model = Request {
        model: "unselected-same-backend-sentinel",
        ..request
    };
    let wrong_api = Request {
        api: Api::Responses,
        ..request
    };
    let check = |request| {
        install.check(
            &UNLOCK,
            &shared,
            agent.root_id(),
            session.root_id(),
            request,
        )
    };
    assert!(check(&request).await.is_err());
    enroll_fixture(agent, &session, &install).await?;
    assert!(check(&wrong_model).await.is_err());
    assert!(check(&wrong_api).await.is_err());
    assert_eq!(install.lookups(), 0);
    check(&request).await?;
    assert_eq!(install.lookups(), 1);
    assert_eq!(agent_db.read_config().await?, legacy);

    assert_private_absent(&serde_json::to_vec(&reviewed)?);
    assert_private_absent(format!("{reviewed:?}").as_bytes());
    for db in [agent, &session] {
        let entries = db.get_all_entries().await?;
        assert!(!entries.is_empty());
        for entry in entries {
            assert_private_absent(&entry.to_dagcbor()?);
        }
    }
    Ok(())
}
