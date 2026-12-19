use super::*;
use eidetica::backend::database::InMemory;
use eidetica::crdt::Doc;
use eidetica::{Instance, NewAccount};

async fn account() -> AccountSession {
    Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("test", "test-account"),
    )
    .await
    .unwrap()
    .1
}

fn config() -> MatrixBridgeConfig {
    serde_yaml::from_str(
        r#"
label: matrix.東京
unlock_password: test-unlock
logins:
  - agent: example
    type: matrix
    homeserver_url: https://example.invalid
    username: "@chaz:example"
    password: test-login
    allow_list: "^@operator:example$"
  - agent: other
    type: matrix
    homeserver_url: https://example.invalid
    username: "@other:example"
"#,
    )
    .unwrap()
}

async fn account_state(
    user: &AccountSession,
    cfg: &MatrixBridgeConfig,
) -> (Vec<ID>, Vec<PublicKey>, Option<ID>) {
    let mut ids: Vec<_> = user
        .databases()
        .await
        .unwrap()
        .into_iter()
        .map(|db| db.database_id)
        .collect();
    ids.sort();
    let mut keys = user.list_keys().unwrap();
    keys.sort_by_key(ToString::to_string);
    let reference = user
        .reference(REFERENCE_NAMESPACE, &alias(&cfg.label))
        .await
        .unwrap();
    (ids, keys, reference)
}

async fn tips(db: &BridgeDb) -> Vec<ID> {
    db.database().snapshot().await.unwrap().tips().to_vec()
}

#[tokio::test]
async fn first_use_requires_init_and_adopts_unique_legacy_root() {
    for legacy in [false, true] {
        let mut user = account().await;
        let cfg = config();
        // Unnamed tracked databases are not candidates and must not block setup.
        user.create_database(Doc::new(), &user.get_default_key().unwrap())
            .await
            .unwrap();
        let old = if legacy {
            let (db, _) = create_bridge_db(&mut user, &cfg.label).await.unwrap();
            cfg.seed_into(&db).await.unwrap();
            Some((db.id(), tips(&db).await))
        } else {
            None
        };
        let before = account_state(&user, &cfg).await;
        assert!(
            load(&user, &cfg)
                .await
                .unwrap_err()
                .to_string()
                .contains("not initialized")
        );
        assert_eq!(before, account_state(&user, &cfg).await);
        let id = initialize(&mut user, &cfg).await.unwrap();
        let db = referenced(&user, &cfg.label).await.unwrap().unwrap();
        let before = (account_state(&user, &cfg).await, tips(&db).await);
        if let Some((old_id, old_tips)) = old {
            assert_eq!(id, old_id);
            assert_eq!(before.1, old_tips);
        }
        let loaded = load(&user, &cfg).await.unwrap();
        assert_eq!(loaded.0, id);
        assert_ne!(Some(loaded.1), user.find_key(&id).unwrap());
        assert_eq!(
            loaded.2,
            resolve_logins(&cfg)
                .unwrap()
                .into_iter()
                .map(|(_, creds)| creds)
                .collect::<Vec<_>>()
        );
        assert_eq!(initialize(&mut user, &cfg).await.unwrap(), id);
        assert_eq!(before, (account_state(&user, &cfg).await, tips(&db).await));
    }
}

#[tokio::test]
async fn interrupted_creation_keeps_marker_in_genesis_and_reuses_exact_root() {
    let mut user = account().await;
    let cfg = config();
    // Crash after genesis, before seeding or publishing the reference.
    let (db, owner) = create_bridge_db(&mut user, &cfg.label).await.unwrap();
    assert_eq!(tips(&db).await, vec![db.id()]);
    assert!(
        finish_creation(&user, &cfg.label, &db.id(), &owner.to_string())
            .await
            .is_err()
    );
    assert!(load(&user, &cfg).await.is_err());
    assert_eq!(initialize(&mut user, &cfg).await.unwrap(), db.id());
    assert_eq!(load(&user, &cfg).await.unwrap().0, db.id());
}

#[tokio::test]
async fn legacy_unmarked_genesis_requires_explicit_owner_and_root() {
    let mut user = account().await;
    let cfg = config();
    let name = bridge_db_name(&cfg.label);
    let owner = user.add_private_key(Some(&name)).await.unwrap();
    let mut settings = Doc::new();
    settings.set("name", name.as_str());
    let db = user.create_database(settings, &owner).await.unwrap();
    let id = db.root_id();
    let before = account_state(&user, &cfg).await;
    assert!(initialize(&mut user, &cfg).await.is_err());
    assert!(repair(&user, &cfg.label, id).await.is_err());
    assert!(
        finish_creation(&user, &cfg.label, id, "wrong")
            .await
            .is_err()
    );
    assert_eq!(before, account_state(&user, &cfg).await);
    finish_creation(&user, &cfg.label, id, &owner.to_string())
        .await
        .unwrap();
    assert_eq!(before, account_state(&user, &cfg).await);
    assert_eq!(&initialize(&mut user, &cfg).await.unwrap(), id);
    assert_eq!(&load(&user, &cfg).await.unwrap().0, id);
}

#[tokio::test]
async fn duplicate_bridge_keys_require_a_verified_pin() {
    let mut user = account().await;
    let mut cfg = config();
    let id = initialize(&mut user, &cfg).await.unwrap();
    let original = load(&user, &cfg).await.unwrap().1;
    user.add_private_key(Some(BRIDGE_KEY_NAME)).await.unwrap();
    let before = account_state(&user, &cfg).await;
    assert!(initialize(&mut user, &cfg).await.is_err());
    assert!(load(&user, &cfg).await.is_err());
    cfg.matrix_bridge_key = Some(user.find_key(&id).unwrap().unwrap().to_string());
    assert!(initialize(&mut user, &cfg).await.is_err());
    cfg.matrix_bridge_key = Some(original.to_string());
    assert_eq!(initialize(&mut user, &cfg).await.unwrap(), id);
    assert_eq!(load(&user, &cfg).await.unwrap().1, original);
    assert_eq!(before, account_state(&user, &cfg).await);
}

#[tokio::test]
async fn stale_config_and_bad_unlock_do_not_write() {
    let mut user = account().await;
    let mut cfg = config();
    initialize(&mut user, &cfg).await.unwrap();
    let db = referenced(&user, &cfg.label).await.unwrap().unwrap();
    let before = (account_state(&user, &cfg).await, tips(&db).await);
    let chaz_core::config::TransportConfig::Matrix(login) = &mut cfg.logins[0].login.transport;
    login.allow_list = Some("^@different:example$".to_owned());
    let err = load(&user, &cfg).await.unwrap_err().to_string();
    assert!(err.contains("differ from config"));
    assert!(!err.contains("different"));
    cfg.unlock_password = "wrong-unlock".to_owned();
    assert!(initialize(&mut user, &cfg).await.is_err());
    assert!(load(&user, &cfg).await.is_err());
    assert_eq!(before, (account_state(&user, &cfg).await, tips(&db).await));
    cfg.unlock_password = "test-unlock".to_owned();
    assert_eq!(initialize(&mut user, &cfg).await.unwrap(), db.id());
    assert_eq!(
        load(&user, &cfg).await.unwrap().2[0].allow_list.as_deref(),
        Some("^@different:example$")
    );
}

#[tokio::test]
async fn later_credential_read_failure_leaves_earlier_login_unchanged() {
    let mut user = account().await;
    let cfg = config();
    let (db, _) = create_bridge_db(&mut user, &cfg.label).await.unwrap();
    let unlock = cfg.resolve_unlock_password().unwrap();
    db.seed_credentials("@other:example", &"synthetic-invalid-credential", &unlock)
        .await
        .unwrap();
    let before = (account_state(&user, &cfg).await, tips(&db).await);
    let err = format!("{:#}", initialize(&mut user, &cfg).await.unwrap_err());
    assert!(err.contains("cannot read Matrix settings credentials for login \"@other:example\""));
    assert!(!err.contains("synthetic-invalid-credential"));
    assert_eq!(before, (account_state(&user, &cfg).await, tips(&db).await));
    assert!(
        db.read_credentials::<MatrixCredentials>("@chaz:example", &unlock)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn discovery_refuses_failed_name_read_and_duplicate_candidates() {
    for duplicate in [false, true] {
        let mut user = account().await;
        let cfg = config();
        let (original, _) = create_bridge_db(&mut user, &cfg.label).await.unwrap();
        let other = if duplicate {
            create_bridge_db(&mut user, &cfg.label).await.unwrap().0
        } else {
            let mut settings = Doc::new();
            settings.set("name", 42);
            BridgeDb::from_database(
                user.create_database(settings, &user.get_default_key().unwrap())
                    .await
                    .unwrap(),
            )
        };
        let before = (
            account_state(&user, &cfg).await,
            tips(&original).await,
            tips(&other).await,
        );
        let err = initialize(&mut user, &cfg).await.unwrap_err().to_string();
        assert!(
            err.contains(if duplicate {
                "multiple settings databases"
            } else {
                "cannot inspect tracked database"
            }),
            "{err}"
        );
        assert_eq!(
            before,
            (
                account_state(&user, &cfg).await,
                tips(&original).await,
                tips(&other).await
            )
        );
        // Exact recovery bypasses discovery, but does not seed or create an identity.
        repair(&user, &cfg.label, &original.id()).await.unwrap();
        let after = account_state(&user, &cfg).await;
        assert_eq!(
            (after.0, after.1, after.2),
            (before.0.0, before.0.1, Some(original.id()))
        );
        assert_eq!(tips(&original).await, before.1);
        assert_eq!(tips(&other).await, before.2);
    }
}

#[tokio::test]
async fn invalid_references_never_fall_back_to_a_valid_legacy_root() {
    let mut user = account().await;
    let cfg = config();
    let (original, _) = create_bridge_db(&mut user, &cfg.label).await.unwrap();
    let (wrong_name, _) = create_bridge_db(&mut user, "not-matrix").await.unwrap();
    let (wrong_marker, _) = create_bridge_db(&mut user, &cfg.label).await.unwrap();
    db_kind::write_marker(wrong_marker.database(), db_kind::KIND_AGENT, &cfg.label)
        .await
        .unwrap();
    for id in [
        ID::from_bytes(b"unavailable"),
        wrong_name.id(),
        wrong_marker.id(),
    ] {
        user.set_reference(REFERENCE_NAMESPACE, &alias(&cfg.label), &id)
            .await
            .unwrap();
        let before = (
            account_state(&user, &cfg).await,
            tips(&original).await,
            tips(&wrong_marker).await,
            tips(&wrong_name).await,
        );
        assert!(load(&user, &cfg).await.is_err());
        assert!(initialize(&mut user, &cfg).await.is_err());
        assert!(repair(&user, &cfg.label, &id).await.is_err());
        assert_eq!(
            before,
            (
                account_state(&user, &cfg).await,
                tips(&original).await,
                tips(&wrong_marker).await,
                tips(&wrong_name).await
            )
        );
    }
    repair(&user, &cfg.label, &original.id()).await.unwrap();
    assert_eq!(initialize(&mut user, &cfg).await.unwrap(), original.id());
    assert_eq!(load(&user, &cfg).await.unwrap().0, original.id());
}
