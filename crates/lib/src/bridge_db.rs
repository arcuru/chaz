//! Bridge settings DB primitive.
//!
//! A `BridgeDb` is a standalone eidetica `Database` owned by a bridge's own
//! key, holding transport-login *credentials* encrypted in a
//! `PasswordStore<DocStore>`. It is the secret-bearing counterpart to the
//! agent DB's unencrypted `logins` registry ([`crate::agent_db::LoginRef`]):
//! the registry records that a login exists and which bridge DB manages it;
//! this DB holds the homeserver/username/password|token/allow_list the bridge
//! needs to actually authenticate. Created and fully owned by the bridge
//! process — its key is `Admin` here.
//!
//! Encrypted at rest: the credentials store syncs only as opaque ciphertext.
//! The unlock password lives in the bridge's own config, never in any synced
//! DB. A wrong password makes the store refuse to open, so reads error rather
//! than leaking plaintext. Losing the password makes the stored credentials
//! unrecoverable — re-seed from the bridge config.

// Read-side helpers are exercised by the bridge binary / tests, not the chaz
// daemon; keep the API surface stable without per-item churn.
#![allow(dead_code)]

use eidetica::AccountSession;
use eidetica::Database;
use eidetica::auth::crypto::PublicKey;
use eidetica::crdt::Doc;
use eidetica::entry::ID;
use eidetica::store::{DocStore, PasswordStore};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tracing::info;

/// Encrypted store of a bridge's own details: a `PasswordStore<DocStore>`
/// keyed by `login_id`, each value a JSON blob whose **shape is the bridge's
/// own business**. chaz-core imposes no credential schema — a Matrix bridge
/// stores homeserver/user/password, a Discord bridge stores token/allowed
/// users; this layer only encrypts, keys, and round-trips opaque serializable
/// values. Created lazily on the first seed (it can't exist before the unlock
/// password initializes its encryption) and unlocked with a password that
/// never syncs.
pub const CREDENTIALS_STORE: &str = "credentials";

/// Durable, unencrypted bridge settings, separate from [`CREDENTIALS_STORE`]
/// and from session context. Keys and values are opaque to chaz-core; the
/// Matrix bridge stores per-room modes here. Do not store secrets here.
pub const SETTINGS_STORE: &str = "settings";

/// Handle over the eidetica `Database` a bridge fully owns and manages. Holds
/// the bridge's encrypted, transport-specific details; the only thing that
/// crosses into the shared world is the [`LoginRef`](crate::agent_db::LoginRef)
/// pointer the bridge drops into its agent's DB (`kind` / `identifier` / this
/// DB's id).
#[derive(Clone, Debug)]
pub struct BridgeDb {
    database: Database,
}

impl BridgeDb {
    /// Wrap an existing database as a `BridgeDb`. Use when the caller already
    /// opened the DB (e.g. via `AccountSession::open_database`).
    pub fn from_database(database: Database) -> Self {
        Self { database }
    }

    /// Eidetica root ID of this bridge DB — the value an agent DB's
    /// [`LoginRef::bridge_db_id`](crate::agent_db::LoginRef::bridge_db_id)
    /// points at.
    pub fn id(&self) -> ID {
        self.database.root_id().clone()
    }

    pub fn database(&self) -> &Database {
        &self.database
    }

    /// Validate login IDs against the dotted paths used by the credentials store.
    /// Different IDs must not address the same path or a parent and child.
    pub fn validate_credential_login_ids<'a>(
        ids: impl IntoIterator<Item = &'a str>,
    ) -> anyhow::Result<()> {
        use std::collections::BTreeMap;

        let mut paths = BTreeMap::new();
        for (index, id) in ids.into_iter().enumerate() {
            let path = eidetica::crdt::doc::path::normalize_path(id);
            anyhow::ensure!(
                !path.is_empty(),
                "logins[{index}] has an empty login id or credential path; set a non-empty `id:` or `username:`"
            );
            if let Some(prior) = paths.insert(path, id) {
                if prior == id {
                    anyhow::bail!(
                        "logins[{index}] repeats login id {id:?}; every login needs a distinct id"
                    );
                }
                anyhow::bail!("login ids {prior:?} and {id:?} share the same credential path");
            }
        }
        for (path, id) in &paths {
            for (end, _) in path.match_indices('.') {
                if let Some(ancestor) = paths.get(&path[..end]) {
                    anyhow::bail!(
                        "login id {ancestor:?} is an ancestor of {id:?} in the credentials store"
                    );
                }
            }
        }
        Ok(())
    }

    /// Write (or overwrite) the `creds` value for `login_id`, encrypting it
    /// under `unlock_password`. `T` is whatever the bridge wants to persist —
    /// chaz-core never inspects it. Initializes the store on first use; opens
    /// it with the password thereafter (a wrong password errors). Idempotent —
    /// re-seeding a `login_id` replaces the prior value, so the bridge's
    /// first-boot seeding can run on every start.
    pub async fn seed_credentials<T: Serialize>(
        &self,
        login_id: &str,
        creds: &T,
        unlock_password: &str,
    ) -> anyhow::Result<()> {
        self.seed_credentials_batch(&[(login_id, creds)], unlock_password)
            .await
    }

    /// Seed a batch in one transaction. An empty batch does not open or
    /// initialize the store. Existing dotted paths keep their on-disk layout;
    /// an existing leaf records no original spelling of its normalized path.
    pub async fn seed_credentials_batch<T: Serialize>(
        &self,
        credentials: &[(impl AsRef<str>, T)],
        unlock_password: &str,
    ) -> anyhow::Result<()> {
        use eidetica::crdt::doc::Value;

        if credentials.is_empty() {
            return Ok(());
        }
        Self::validate_credential_login_ids(credentials.iter().map(|(id, _)| id.as_ref()))?;
        let txn = self.database.new_transaction().await?;
        let mut store = txn
            .get_store::<PasswordStore<DocStore>>(CREDENTIALS_STORE)
            .await?;
        if store.is_initialized() {
            store.open(unlock_password)?;
            let existing = store.inner().await?.get_all().await?;
            for (id, _) in credentials {
                let id = id.as_ref();
                let path = eidetica::crdt::doc::path::normalize_path(id);
                // A scalar at a proper prefix would be replaced by a Doc;
                // a Doc at the target would be replaced by the new scalar.
                for (end, _) in path.match_indices('.') {
                    let ancestor = &path[..end];
                    anyhow::ensure!(
                        matches!(existing.get(ancestor), None | Some(Value::Doc(_))),
                        "stored credential path {ancestor:?} is an ancestor of login id {id:?}"
                    );
                }
                anyhow::ensure!(
                    matches!(existing.get(&path), None | Some(Value::Text(_))),
                    "credential path for login id {id:?} conflicts with a stored subtree or non-credential value"
                );
            }
        } else {
            store.initialize(unlock_password, Doc::new()).await?;
        }
        let inner = store.inner().await?;
        for (id, creds) in credentials {
            let json = serde_json::to_string(creds)?;
            inner.set_string(id.as_ref(), json).await?;
        }
        txn.commit().await?;
        Ok(())
    }

    /// Read and decrypt the value for `login_id`, deserializing it as `T` (the
    /// same type the bridge seeded). `Ok(None)` when the store has never been
    /// initialized or the login is absent; errors when `unlock_password` is
    /// wrong (the store refuses to open) or the stored blob isn't a `T`.
    pub async fn read_credentials<T: DeserializeOwned>(
        &self,
        login_id: &str,
        unlock_password: &str,
    ) -> anyhow::Result<Option<T>> {
        let txn = self.database.new_transaction().await?;
        let mut store = txn
            .get_store::<PasswordStore<DocStore>>(CREDENTIALS_STORE)
            .await?;
        if !store.is_initialized() {
            return Ok(None);
        }
        store.open(unlock_password)?;
        match store.inner().await?.get_string(login_id).await {
            Ok(json) => Ok(Some(serde_json::from_str(&json)?)),
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Write (or overwrite) an unencrypted operator setting in
    /// [`SETTINGS_STORE`]. Idempotent; `key` and `value` are opaque to
    /// chaz-core.
    pub async fn set_setting(&self, key: &str, value: &str) -> anyhow::Result<()> {
        let txn = self.database.new_transaction().await?;
        let store = txn.get_store::<DocStore>(SETTINGS_STORE).await?;
        store.set_string(key, value).await?;
        txn.commit().await?;
        Ok(())
    }

    /// Read an unencrypted operator setting. `Ok(None)` when the key was never
    /// written; a read error is a real failure (a broken store), which callers
    /// must not silently read as "unset".
    pub async fn get_setting(&self, key: &str) -> anyhow::Result<Option<String>> {
        let txn = self.database.new_transaction().await?;
        let store = txn.get_store::<DocStore>(SETTINGS_STORE).await?;
        match store.get_string(key).await {
            Ok(value) => Ok(Some(value)),
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

/// DB name used in eidetica settings — the idempotency key for
/// [`find_bridge_db`] (parallel to `agent:<name>` / `memory:<name>`).
pub fn bridge_db_name(label: &str) -> String {
    format!("bridge:{label}")
}

/// Create a new bridge settings DB, owned by a fresh key on `user` (the
/// bridge's own key → `Admin`). Writes the db-kind marker; the credentials
/// store is created lazily on the first [`BridgeDb::seed_credentials`] (it
/// can't exist until the unlock password initializes its encryption). Returns
/// the DB handle alongside the owning pubkey.
pub async fn create_bridge_db(
    user: &mut AccountSession,
    label: &str,
) -> anyhow::Result<(BridgeDb, PublicKey)> {
    let key = user
        .add_private_key(Some(&format!("bridge:{label}")))
        .await?;
    let mut settings = Doc::new();
    settings.set("name", bridge_db_name(label).as_str());
    // Never publish a named root without its marker. Account key creation
    // precedes genesis; a lost reply may mean the key already owns a DB.
    let database = user.create_database_with_init(settings, &key, async |txn| {
        crate::db_kind::stage_marker(txn, crate::db_kind::KIND_BRIDGE, label).await
    }).await.map_err(|error| anyhow::Error::new(error).context(format!(
        "bridge database creation failed after allocating key {key}; check account tracking before retrying"
    )))?;
    info!(
        bridge = label,
        db_id = %database.root_id(),
        key = %key,
        "Created bridge settings DB"
    );

    Ok((BridgeDb::from_database(database), key))
}

/// Look up an existing bridge settings DB by label on this peer's `AccountSession`.
/// Returns `(BridgeDb, pubkey)` where pubkey is the key this user holds for
/// the DB. `None` if no bridge DB with that label is tracked.
pub async fn find_bridge_db(user: &AccountSession, label: &str) -> Option<(BridgeDb, PublicKey)> {
    let name = bridge_db_name(label);
    let database = user.find_database(&name).await.ok()?.into_iter().next()?;
    let pubkey = user.find_key(database.root_id()).ok().flatten()?;
    Some((BridgeDb::from_database(database), pubkey))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    use eidetica::backend::database::InMemory;
    use eidetica::{Instance, NewAccount};

    /// Stand-in for whatever shape a real bridge stores — chaz-core is
    /// schema-agnostic, so the test brings its own type.
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct TestCreds {
        identifier: String,
        secret: String,
    }

    async fn test_user() -> AccountSession {
        let backend = InMemory::new();
        let (_instance, user) = Instance::create_backend(
            Box::new(backend),
            NewAccount::with_password("test", "test-password"),
        )
        .await
        .unwrap();
        user
    }

    fn matrix_creds(identifier: &str, secret: &str) -> TestCreds {
        TestCreds {
            identifier: identifier.to_string(),
            secret: secret.to_string(),
        }
    }

    /// Build a fresh peer + create one bridge DB. The `user` must outlive the
    /// `db` (eidetica's Instance drops with it).
    async fn peer_with_bridge_db() -> (AccountSession, BridgeDb) {
        let mut user = test_user().await;
        let (db, _) = create_bridge_db(&mut user, "matrix").await.unwrap();
        (user, db)
    }

    #[tokio::test]
    async fn create_and_find_by_label() {
        let mut user = test_user().await;
        let (db, pubkey) = create_bridge_db(&mut user, "matrix").await.unwrap();
        let id = db.id();

        // Marker identifies it as a bridge DB.
        assert_eq!(
            crate::db_kind::read_marker(db.database()).await,
            Some((
                crate::db_kind::KIND_BRIDGE.to_string(),
                "matrix".to_string()
            ))
        );
        // Returned pubkey is really the one the user holds for this DB.
        assert_eq!(user.find_key(&id).unwrap(), Some(pubkey));

        let (found, _) = find_bridge_db(&user, "matrix").await.expect("found");
        assert_eq!(found.id(), id);
        assert!(find_bridge_db(&user, "nope").await.is_none());
    }

    #[tokio::test]
    async fn credentials_absent_before_any_seed() {
        let (_user, db) = peer_with_bridge_db().await;
        let got = db
            .read_credentials::<TestCreds>("@chaz:example", "unlock-pw")
            .await
            .unwrap();
        assert_eq!(got, None);
    }

    #[tokio::test]
    async fn seed_and_read_round_trips_encrypted() {
        let (_user, db) = peer_with_bridge_db().await;
        let creds = matrix_creds("@chaz:example", "hunter2");
        db.seed_credentials("@chaz:example", &creds, "unlock-pw")
            .await
            .unwrap();

        let got = db
            .read_credentials::<TestCreds>("@chaz:example", "unlock-pw")
            .await
            .unwrap();
        assert_eq!(got, Some(creds));
    }

    #[tokio::test]
    async fn wrong_password_fails() {
        let (_user, db) = peer_with_bridge_db().await;
        db.seed_credentials(
            "@chaz:example",
            &matrix_creds("@chaz:example", "hunter2"),
            "correct-pw",
        )
        .await
        .unwrap();
        assert!(
            db.read_credentials::<TestCreds>("@chaz:example", "wrong-pw")
                .await
                .is_err(),
            "wrong unlock password must not decrypt the credentials"
        );
    }

    #[tokio::test]
    async fn reseed_overwrites_value() {
        let (_user, db) = peer_with_bridge_db().await;
        db.seed_credentials("@chaz:example", &matrix_creds("@chaz:example", "old"), "pw")
            .await
            .unwrap();
        db.seed_credentials("@chaz:example", &matrix_creds("@chaz:example", "new"), "pw")
            .await
            .unwrap();

        let got: TestCreds = db
            .read_credentials("@chaz:example", "pw")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.secret, "new");
    }

    #[tokio::test]
    async fn settings_round_trip_unencrypted_and_default_to_absent() {
        let (_user, db) = peer_with_bridge_db().await;
        assert_eq!(db.get_setting("room_mode:!r:s").await.unwrap(), None);

        db.set_setting("room_mode:!r:s", "threaded-sessions")
            .await
            .unwrap();
        assert_eq!(
            db.get_setting("room_mode:!r:s").await.unwrap(),
            Some("threaded-sessions".to_string())
        );

        // Overwriting is the documented way to change a setting, and an
        // unrelated key is unaffected.
        db.set_setting("room_mode:!r:s", "normal").await.unwrap();
        db.set_setting("room_mode:!other:s", "threaded-sessions")
            .await
            .unwrap();
        assert_eq!(
            db.get_setting("room_mode:!r:s").await.unwrap(),
            Some("normal".to_string())
        );
        assert_eq!(
            db.get_setting("room_mode:!other:s").await.unwrap(),
            Some("threaded-sessions".to_string())
        );

        // Settings need no unlock password — they are not in the credentials
        // store, and a bridge reads them on the inbound message path.
        assert_eq!(
            db.read_credentials::<TestCreds>("room_mode:!r:s", "any-pw")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn distinct_logins_coexist_in_one_bridge_db() {
        let (_user, db) = peer_with_bridge_db().await;
        let batch = [
            ("@chaz:example.org", matrix_creds("@chaz:example.org", "a")),
            ("@chaz:example.net", matrix_creds("@chaz:example.net", "b")),
        ];
        db.seed_credentials_batch(&batch, "pw").await.unwrap();
        db.seed_credentials(
            "@chaz:example.org",
            &matrix_creds("@chaz:example.org", "c"),
            "pw",
        )
        .await
        .unwrap();

        assert_eq!(
            db.read_credentials::<TestCreds>("@chaz:example.org", "pw")
                .await
                .unwrap()
                .map(|c| c.secret),
            Some("c".to_string())
        );
        assert_eq!(
            db.read_credentials::<TestCreds>("@chaz:example.net", "pw")
                .await
                .unwrap()
                .map(|c| c.secret),
            Some("b".to_string())
        );
    }

    struct FallibleCredential(Option<&'static str>);

    impl Serialize for FallibleCredential {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            match self.0 {
                Some(value) => serializer.serialize_str(value),
                None => Err(serde::ser::Error::custom("fixture serialization failure")),
            }
        }
    }

    #[tokio::test]
    async fn later_serialization_failure_rolls_back_earlier_credential() {
        let (_user, db) = peer_with_bridge_db().await;
        db.seed_credentials("first", &"original", "pw")
            .await
            .unwrap();
        let before = db.database().snapshot().await.unwrap();
        let error = db
            .seed_credentials_batch(
                &[
                    ("first", FallibleCredential(Some("replacement"))),
                    ("second", FallibleCredential(None)),
                ],
                "pw",
            )
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "fixture serialization failure");
        assert_eq!(
            db.database().snapshot().await.unwrap().tips(),
            before.tips()
        );
        assert_eq!(
            db.read_credentials::<String>("first", "pw")
                .await
                .unwrap()
                .as_deref(),
            Some("original")
        );
    }

    #[tokio::test]
    async fn batch_rejects_conflicts_before_serializing_or_writing() {
        let (_user, db) = peer_with_bridge_db().await;
        let before = db.database().snapshot().await.unwrap();
        for (first, second) in [("a.b", "a"), ("a", "a.b")] {
            let error = db
                .seed_credentials_batch(
                    &[
                        (first, FallibleCredential(None)),
                        (second, FallibleCredential(None)),
                    ],
                    "pw",
                )
                .await
                .unwrap_err();
            assert!(error.to_string().contains("ancestor"), "{error}");
        }
        assert_eq!(
            db.database().snapshot().await.unwrap().tips(),
            before.tips()
        );
    }

    #[tokio::test]
    async fn batch_protects_stored_credentials_not_in_the_batch() {
        let (_user, db) = peer_with_bridge_db().await;
        for (stored, incoming) in [("a", "a.b"), ("x.y", "x")] {
            db.seed_credentials(stored, &"original", "pw")
                .await
                .unwrap();
            let before = db.database().snapshot().await.unwrap();
            let error = db
                .seed_credentials_batch(
                    &[
                        ("other", FallibleCredential(None)),
                        (incoming, FallibleCredential(None)),
                    ],
                    "pw",
                )
                .await
                .unwrap_err();
            assert!(error.to_string().contains("stored"), "{error}");
            assert_eq!(
                db.database().snapshot().await.unwrap().tips(),
                before.tips()
            );
            assert_eq!(
                db.read_credentials::<String>(stored, "pw")
                    .await
                    .unwrap()
                    .as_deref(),
                Some("original")
            );
        }
    }
}
