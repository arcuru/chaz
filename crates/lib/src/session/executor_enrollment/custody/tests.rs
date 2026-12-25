use super::*;
use crate::session::{
    executor_enrollment::{PURPOSE, tests::grant},
    test_helpers::{make_agent_entry, make_registry},
};
use eidetica::{auth::Permission, backend::database::InMemory};
use route::{Api, Egress};
use std::cell::{Cell, RefCell};

const TOKEN: &str = "synthetic-slot-value-only";
pub(in crate::session) const BASE: &str = "https://local.example.invalid:8443/v1";
pub(in crate::session) const UNLOCK: Unlock<'static> = Unlock {
    login: "synthetic-login-password",
    store: "synthetic-store-password",
};

#[derive(Default)]
pub(super) struct Recorder {
    lookups: Cell<usize>,
    headers: RefCell<Vec<String>>,
}

impl Recorder {
    pub(super) fn lookups(&self) -> usize {
        self.lookups.get()
    }
    pub(super) fn lookup(&self) {
        self.lookups.set(self.lookups.get() + 1);
    }
    pub(super) fn record(&self, token: &str) {
        self.headers.borrow_mut().push(format!("Bearer {token}"));
    }
}

fn route() -> Route {
    Route {
        backend: "local".into(),
        base: BASE.into(),
        api: Api::Chat,
        models: vec!["vendor/model".into()],
        egress: Egress::Direct,
    }
}

pub(in crate::session) async fn enrolled(
    path: &std::path::Path,
    agent: &Database,
    session: &Database,
    backend: &str,
    model: &str,
) -> anyhow::Result<Installation> {
    enrolled_models(path, agent, session, backend, Api::Chat, &[model]).await
}

pub(in crate::session) async fn enrolled_models(
    path: &std::path::Path,
    agent: &Database,
    session: &Database,
    backend: &str,
    api: Api,
    models: &[&str],
) -> anyhow::Result<Installation> {
    let route = Route {
        backend: backend.into(),
        api,
        models: models.iter().map(|s| s.to_string()).collect(),
        ..route()
    };
    let local = Installation::provision(path, &UNLOCK, agent.root_id(), route, TOKEN).await?;
    let key = local.executor();
    grant(agent, key, Some(PURPOSE), Permission::Read).await?;
    grant(session, key, None, Permission::Write(10)).await?;
    Ok(local)
}

impl Installation {
    pub(in crate::session) async fn fixture_writer(&self, session: &Database) -> Result<Database> {
        let (signer, _, _) = self.location.reopen(&UNLOCK).await?;
        Ok(session.clone().with_key(DatabaseKey::new(signer)))
    }
}

fn request() -> Request<'static> {
    Request {
        backend: "local",
        base: BASE,
        api: Api::Chat,
        model: "vendor/model",
        egress: Some(Egress::Direct),
        redirect: false,
        overrides: false,
    }
}

fn excludes(bytes: &[u8], private: &[u8]) {
    assert!(!bytes.windows(private.len()).any(|w| w == private));
}

#[tokio::test]
async fn failed_durable_readback_never_issues_an_installation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("executor");
    let agent = ID::from_bytes(b"fixture");
    let (location, binding) = Location::persist(&path, &UNLOCK, &agent, route(), TOKEN).await?;
    // Lose access after commit but before the independent readback. The
    // pending location has no check method and cannot reach the recorder.
    fs::rename(&path, dir.path().join("offline"))?;
    assert!(location.confirm(&UNLOCK, binding, TOKEN).await.is_err());
    assert!(!path.exists());
    Ok(())
}

#[tokio::test]
async fn reopened_slot_requires_exact_route_and_current_enrollment() -> Result<()> {
    let (shared, registry) = make_registry().await;
    let (_, session) = registry.create_session(Some("room")).await?;
    let entry = make_agent_entry(&registry, "alpha").await;
    registry
        .attach_agent_to_session(&session.root_id().to_string(), &entry)
        .await?;
    let agent = registry
        .user
        .lock()
        .await
        .open_database(&entry.db_id)
        .await?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("executor");
    let local = Installation::provision(&path, &UNLOCK, agent.root_id(), route(), TOKEN).await?;
    let key = local.executor();
    let check = |r| local.check(&UNLOCK, &shared, agent.root_id(), session.root_id(), r);
    let allowed = request();
    assert!(check(&allowed).await.is_err());
    grant(&agent, key, Some(PURPOSE), Permission::Read).await?;
    grant(&session, key, None, Permission::Write(10)).await?;
    // The same public grants on another Agent do not transfer the binding.
    let other = make_agent_entry(&registry, "beta").await;
    registry
        .attach_agent_to_session(&session.root_id().to_string(), &other)
        .await?;
    let other_db = registry
        .user
        .lock()
        .await
        .open_database(&other.db_id)
        .await?;
    grant(&other_db, key, Some(PURPOSE), Permission::Read).await?;
    assert!(
        local
            .check(
                &UNLOCK,
                &shared,
                other_db.root_id(),
                session.root_id(),
                &allowed
            )
            .await
            .is_err()
    );
    for denied in [
        Request {
            base: "https://other.example.invalid:8443/v1",
            ..request()
        },
        Request {
            base: "https://local.example.invalid/v1",
            ..request()
        },
        Request {
            base: "https://local.example.invalid:8443/v2",
            ..request()
        },
        Request {
            backend: "other",
            ..request()
        },
        Request {
            api: Api::Responses,
            ..request()
        },
        Request {
            model: "vendor/other",
            ..request()
        },
        Request {
            egress: None,
            ..request()
        },
        Request {
            redirect: true,
            ..request()
        },
        Request {
            overrides: true,
            ..request()
        },
    ] {
        assert!(
            local
                .check(
                    &UNLOCK,
                    &shared,
                    agent.root_id(),
                    session.root_id(),
                    &denied
                )
                .await
                .is_err()
        );
    }
    let wrong = Unlock {
        store: "wrong-password",
        ..UNLOCK
    };
    assert!(
        local
            .check(
                &wrong,
                &shared,
                agent.root_id(),
                session.root_id(),
                &allowed
            )
            .await
            .is_err()
    );
    let mut wider = route();
    wider.models.push("vendor/other".into());
    assert!(
        Installation::provision(&path, &UNLOCK, agent.root_id(), wider, TOKEN)
            .await
            .is_err()
    );
    assert_eq!(local.lookups(), 0);
    assert!(local.stub.headers.borrow().is_empty());
    check(&allowed).await?;
    assert_eq!(*local.stub.headers.borrow(), [format!("Bearer {TOKEN}")]);
    let tx = agent.new_transaction().await?;
    tx.get_settings()?.revoke_auth_key(key).await?;
    tx.commit().await?;
    assert!(check(&allowed).await.is_err());
    assert_eq!(local.lookups(), 1);
    assert_eq!(local.stub.headers.borrow().len(), 1);
    Ok(())
}

#[tokio::test]
async fn shared_history_copy_has_public_grants_but_no_private_custody() -> Result<()> {
    let (shared, registry) = make_registry().await;
    let (_, session) = registry.create_session(Some("room")).await?;
    let entry = make_agent_entry(&registry, "alpha").await;
    registry
        .attach_agent_to_session(&session.root_id().to_string(), &entry)
        .await?;
    let agent = registry
        .user
        .lock()
        .await
        .open_database(&entry.db_id)
        .await?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("executor");
    let local = enrolled(&path, &agent, &session, "local", "vendor/model").await?;
    let key = local.executor();
    local
        .check(
            &UNLOCK,
            &shared,
            agent.root_id(),
            session.root_id(),
            &request(),
        )
        .await?;
    let (signer, tx, _) = local.location.reopen(&UNLOCK).await?;
    let raw_key = signer.to_bytes();
    let private = [
        BASE.as_bytes(),
        TOKEN.as_bytes(),
        UNLOCK.store.as_bytes(),
        UNLOCK.login.as_bytes(),
        raw_key.as_slice(),
    ];
    let mut scanned_db = false;
    for file in fs::read_dir(&path)? {
        let file = file?;
        if file.file_type()?.is_file() {
            let bytes = fs::read(file.path())?;
            for value in private {
                excludes(&bytes, value);
            }
            scanned_db |= file.file_name() == "private.db";
        }
    }
    assert!(scanned_db);
    // Keep SQLite open until all enumerated sidecars have been read.
    drop(tx);
    let (dst, recipient) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("recipient", "test-password"),
    )
    .await?;
    for db in [&agent, &session] {
        let entries = db.get_all_entries().await?;
        assert!(!entries.is_empty());
        for entry in entries {
            let bytes = entry.to_dagcbor()?;
            for value in private {
                excludes(&bytes, value);
            }
            excludes(&bytes, local.location.root.to_string().as_bytes());
            dst.backend().local_engine().unwrap().put(entry).await?;
        }
        let copy = Database::open(&dst, db.root_id()).await?;
        let report = copy.verify().await?;
        assert_eq!((report.failed, report.still_unverified), (0, 0));
        assert_eq!(copy.snapshot().await?, db.snapshot().await?);
        assert!(
            copy.get_settings()
                .await?
                .get_auth_key(key)
                .await?
                .is_active()
        );
    }
    for instance in [&shared, &dst] {
        assert!(
            matches!(instance.backend().local_engine().unwrap().get(&local.location.root).await, Err(e) if e.is_not_found())
        );
    }
    assert!(recipient.get_signing_key(key).is_err());
    assert!(registry.user.lock().await.get_signing_key(key).is_err());
    Ok(())
}
