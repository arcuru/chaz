use anyhow::Result;
use chaz_core::{
    agent_db::{AgentDbConfig, AgentMeta, create_agent_db},
    db_kind::{KIND_SESSION, write_marker},
    hosted_index::build_from_user,
    role_db::RoleDb,
};
use eidetica::{
    AccountSession, Database, Instance, NewAccount, PublicKey,
    auth::types::{AuthKey, Permission, SigKey},
    backend::database::{InMemory, Sqlite},
    entry::ID,
    store::DocStore,
};

const PASSWORD: &str = "test-password";
const NAME: &str = "reviewer";
const FIRST: &str = "Review for correctness.";
const SECOND: &str = "Review for correctness and regressions.";
const THIRD: &str = "Review for regressions only.";

async fn account() -> Result<(Instance, AccountSession)> {
    Ok(Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("test", PASSWORD),
    )
    .await?)
}

async fn grant_signer(
    account: &mut AccountSession,
    admin: &Database,
    permission: Permission,
) -> Result<PublicKey> {
    let key = account.add_private_key(None).await?;
    let txn = admin.new_transaction().await?;
    txn.get_settings()?
        .set_auth_key(&key, AuthKey::active(None, permission))
        .await?;
    txn.commit().await?;
    account
        .map_key(&key, admin.root_id(), SigKey::from_pubkey(&key))
        .await?;
    let db = account
        .open_database_with_key(admin.root_id(), &key)
        .await?;
    assert_eq!(db.current_permission().await?, permission);
    Ok(key)
}

#[tokio::test]
async fn published_and_retired_roles_retain_history_across_sqlite_reopens() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("roles.db").display()
    );
    let (instance, mut account) = Instance::create_backend(
        Box::new(Sqlite::connect(&url).await?),
        NewAccount::with_password("test", PASSWORD),
    )
    .await?;
    let (role, key) = RoleDb::create(&mut account, NAME, FIRST).await?;
    let id = role.id().clone();
    let initial = role.read(None).await?;
    let first = initial.revision;
    assert!(!first.is_empty());
    assert_eq!(initial.current, first);
    assert_eq!(initial.display_name, NAME);
    assert_eq!(initial.instructions, FIRST);
    assert!(!initial.retired);

    let second = role.publish(&first, SECOND).await?;
    assert!(!second.is_empty());
    assert_ne!(first, second);
    drop((role, account, instance));

    let instance = Instance::open_backend(Box::new(Sqlite::connect(&url).await?)).await?;
    let account = instance.login_account("test", PASSWORD).await?;
    let role = RoleDb::open(&account, &id, &key).await?;
    assert_eq!(role.id(), &id);
    let latest = role.read(None).await?;
    assert_eq!(latest.revision, second);
    assert_eq!(latest.current, second);
    assert_eq!(latest.display_name, NAME);
    assert_eq!(latest.instructions, SECOND);
    assert!(!latest.retired);
    let historical = role.read(Some(&first)).await?;
    assert_eq!(historical.revision, first);
    assert_eq!(historical.current, second);
    assert_eq!(historical.instructions, FIRST);

    role.retire(&second).await?;
    drop((role, account, instance));

    let instance = Instance::open_backend(Box::new(Sqlite::connect(&url).await?)).await?;
    let account = instance.login_account("test", PASSWORD).await?;
    let role = RoleDb::open(&account, &id, &key).await?;
    let retired = role.read(None).await?;
    assert!(retired.retired);
    assert_eq!(retired.revision, second);
    assert_eq!(retired.current, second);
    assert_eq!(retired.instructions, SECOND);
    for (revision, instructions) in [(&first, FIRST), (&second, SECOND)] {
        let historical = role.read(Some(revision)).await?;
        assert_eq!(&historical.revision, revision);
        assert_eq!(historical.current, retired.current);
        assert_eq!(historical.display_name, NAME);
        assert_eq!(historical.instructions, instructions);
    }
    let admin = account.open_database_with_key(&id, &key).await?;
    let before = admin.snapshot().await?;
    assert!(role.publish(&retired.current, THIRD).await.is_err());
    assert!(role.retire(&retired.current).await.is_err());
    assert_eq!(admin.snapshot().await?, before);
    Ok(())
}

#[tokio::test]
async fn rejects_stale_blank_and_duplicate_publications_without_writing() -> Result<()> {
    let (_instance, mut account) = account().await?;
    let (role, key) = RoleDb::create(&mut account, NAME, FIRST).await?;
    let first = role.read(None).await?.revision;
    let second = role.publish(&first, SECOND).await?;
    let admin = account.open_database_with_key(role.id(), &key).await?;
    let before = admin.snapshot().await?;

    assert!(role.read(Some("missing")).await.is_err());
    assert!(role.publish(&second, FIRST).await.is_err());
    assert!(role.publish(&first, THIRD).await.is_err(), "stale publish");
    assert!(role.retire(&first).await.is_err(), "stale retirement");
    assert!(role.publish(&second, " \t\n").await.is_err(), "blank text");
    assert!(
        role.publish(&second, SECOND).await.is_err(),
        "duplicate text"
    );
    assert_eq!(admin.snapshot().await?, before);
    let latest = role.read(None).await?;
    assert_eq!(latest.revision, second);
    assert_eq!(latest.instructions, SECOND);
    assert!(!latest.retired);
    Ok(())
}

#[tokio::test]
async fn malformed_records_are_not_disclosed_or_repaired() -> Result<()> {
    let (_instance, mut account) = account().await?;
    let count = account.databases().await?.len();
    assert!(RoleDb::create(&mut account, NAME, " ").await.is_err());
    assert_eq!(account.databases().await?.len(), count);
    let rev = blake3::hash(FIRST.as_bytes()).to_hex().to_string();
    let valid = role_record(1, &rev, FIRST, false);
    let fields = valid.strip_suffix('}').unwrap();
    for (raw, expected) in [
        (
            serde_json::json!([1, NAME, rev, FIRST, false]).to_string(),
            "invalid Role record",
        ),
        (
            format!(r#"{fields},"retired":false}}"#),
            "invalid Role record",
        ),
        (
            format!(r#"{fields},"private-field":true}}"#),
            "invalid Role record",
        ),
        (
            role_record(2, &rev, FIRST, false),
            "unsupported Role version",
        ),
        (
            role_record(1, "missing", FIRST, false),
            "invalid Role revision",
        ),
        (role_record(1, &rev, SECOND, false), "invalid Role revision"),
    ] {
        let (role, key) = RoleDb::create(&mut account, NAME, FIRST).await?;
        let first = role.read(None).await?.revision;
        let db = account.open_database_with_key(role.id(), &key).await?;
        commit_role_record(&db, raw).await?;
        let before = db.snapshot().await?;
        let err = role.read(None).await.err().expect("invalid record");
        assert_eq!(format!("{err:#}"), expected);
        assert!(RoleDb::open(&account, role.id(), &key).await.is_err());
        assert!(role.read(Some(&first)).await.is_err());
        assert!(role.publish(&first, THIRD).await.is_err());
        assert!(role.retire(&first).await.is_err());
        assert_eq!(db.snapshot().await?, before);
    }
    Ok(())
}

fn role_record(version: u32, current: &str, instructions: &str, retired: bool) -> String {
    serde_json::json!({
        "schema_version": version,
        "display_name": NAME,
        "current": current,
        "instructions": instructions,
        "retired": retired,
    })
    .to_string()
}

async fn commit_role_record(db: &Database, raw: String) -> Result<()> {
    let tx = db.new_transaction().await?;
    tx.get_store::<DocStore>("role")
        .await?
        .set_string("value", raw)
        .await?;
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
async fn valid_tip_cannot_hide_reactivation_in_native_history() -> Result<()> {
    let (_instance, mut account) = account().await?;
    let (role, key) = RoleDb::create(&mut account, NAME, FIRST).await?;
    let id = role.id();
    let first = role.read(None).await?.revision;
    role.retire(&first).await?;

    let db = account.open_database_with_key(id, &key).await?;
    commit_role_record(&db, role_record(1, &first, FIRST, false)).await?;
    let second = blake3::hash(SECOND.as_bytes()).to_hex().to_string();
    commit_role_record(&db, role_record(1, &second, SECOND, false)).await?;
    let before = db.snapshot().await?;
    assert_eq!(before.tips().len(), 1);

    let err = RoleDb::open(&account, id, &key)
        .await
        .err()
        .expect("invalid history");
    assert_eq!(err.to_string(), "invalid Role transition");
    assert!(role.read(Some(&first)).await.is_err());
    assert!(role.publish(&second, THIRD).await.is_err());
    assert!(role.retire(&second).await.is_err());
    assert_eq!(db.snapshot().await?, before);
    Ok(())
}

#[tokio::test]
async fn racing_edits_have_one_winner_and_native_forks_fail_closed() -> Result<()> {
    let (_instance, mut account) = account().await?;
    let (role, key) = RoleDb::create(&mut account, NAME, FIRST).await?;
    let db = account.open_database_with_key(role.id(), &key).await?;
    let sibling = db.new_transaction().await?;
    let first = role.read(None).await?.current;
    let (a, b) = tokio::join!(role.publish(&first, SECOND), role.publish(&first, THIRD));
    assert_ne!(a.is_ok(), b.is_ok());
    let current = role.read(None).await?.current;
    sibling
        .get_store::<DocStore>("meta")
        .await?
        .set_string("display_name", NAME)
        .await?;
    sibling.commit().await?;
    assert_eq!(db.snapshot().await?.tips().len(), 2);
    assert!(role.read(None).await.is_err());
    assert!(role.retire(&current).await.is_err());
    Ok(())
}

#[tokio::test]
async fn operations_use_the_selected_signers_current_native_permission() -> Result<()> {
    let (_instance, mut account) = account().await?;
    let (role, admin_key) = RoleDb::create(&mut account, NAME, FIRST).await?;
    let id = role.id();
    let admin = account.open_database_with_key(id, &admin_key).await?;
    assert_eq!(admin.current_permission().await?, Permission::Admin(0));
    let reader_key = grant_signer(&mut account, &admin, Permission::Read).await?;
    let writer_key = grant_signer(&mut account, &admin, Permission::Write(10)).await?;
    let reader = RoleDb::open(&account, id, &reader_key).await?;
    let writer = RoleDb::open(&account, id, &writer_key).await?;

    let initial = reader.read(None).await?;
    assert_eq!(initial.instructions, FIRST);
    let first = initial.revision;
    let before = admin.snapshot().await?;
    assert!(reader.publish(&first, SECOND).await.is_err());
    assert!(reader.retire(&first).await.is_err());
    assert_eq!(admin.snapshot().await?, before);
    let second = writer.publish(&first, SECOND).await?;
    assert_eq!(reader.read(None).await?.revision, second);

    // Keep both the original writer handle and the account's Admin key. A
    // revoked signer must not retain access or fall back to the Admin signer.
    let txn = admin.new_transaction().await?;
    txn.get_settings()?.revoke_auth_key(&writer_key).await?;
    txn.commit().await?;
    let before = admin.snapshot().await?;
    assert!(RoleDb::open(&account, id, &writer_key).await.is_err());
    assert!(writer.read(None).await.is_err());
    assert!(writer.read(Some(&first)).await.is_err());
    assert!(writer.publish(&second, THIRD).await.is_err());
    assert!(writer.retire(&second).await.is_err());
    assert_eq!(admin.snapshot().await?, before);
    assert_eq!(reader.read(None).await?.instructions, SECOND);

    let active_key = grant_signer(&mut account, &admin, Permission::Write(10)).await?;
    let active_writer = RoleDb::open(&account, id, &active_key).await?;
    active_writer.retire(&second).await?;
    let historical = reader.read(Some(&first)).await?;
    assert!(historical.retired);
    assert_eq!(historical.current, second);
    assert_eq!(historical.instructions, FIRST);
    Ok(())
}

#[tokio::test]
async fn role_roots_are_distinct_and_open_never_creates_or_registers_agents() -> Result<()> {
    let (_instance, mut account) = account().await?;
    let (role, key) = RoleDb::create(&mut account, NAME, FIRST).await?;
    let (other, other_key) = RoleDb::create(&mut account, NAME, FIRST).await?;
    assert_ne!(role.id(), other.id());
    let (agent, _) = create_agent_db(
        &mut account,
        "actual-agent",
        &AgentDbConfig::default(),
        &AgentMeta::default(),
    )
    .await?;
    let (agents, banks, skills) = build_from_user(&account).await?;
    assert!(banks.is_empty());
    assert!(skills.is_empty());
    assert!(agents.find_by_id(&agent.id()).is_some());
    assert!(agents.find_by_id(role.id()).is_none());
    assert!(agents.find_by_id(other.id()).is_none());
    assert!(agents.find_by_name(NAME).is_none());

    // Preserve the valid Role payload and change only its entity kind.
    let opened = RoleDb::open(&account, other.id(), &other_key).await?;
    assert_eq!(opened.id(), other.id());
    assert_eq!(opened.read(None).await?.display_name, NAME);
    let wrong_kind = account
        .open_database_with_key(other.id(), &other_key)
        .await?;
    write_marker(&wrong_kind, KIND_SESSION, NAME).await?;
    let before = wrong_kind.snapshot().await?;
    let db_count = account.databases().await?.len();
    let key_count = account.list_keys()?.len();
    let missing = ID::from_dagcbor_bytes(b"missing role root");
    assert!(RoleDb::open(&account, &missing, &key).await.is_err());
    assert!(
        RoleDb::open(&account, other.id(), &other_key)
            .await
            .is_err()
    );
    assert_eq!(account.databases().await?.len(), db_count);
    assert_eq!(account.list_keys()?.len(), key_count);
    assert_eq!(wrong_kind.snapshot().await?, before);
    Ok(())
}
