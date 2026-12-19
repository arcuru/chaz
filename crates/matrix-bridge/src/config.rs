//! The Matrix bridge's own config file + idempotent credential seeding.
//!
//! Distinct from chaz's runtime config: the bridge owns its eidetica key, its
//! state dir, and the credentials chaz deliberately no longer holds.
//! [`MatrixBridgeConfig`] is that file's shape. Secret fields are given as
//! `${ENV}` references (or literals) and resolved via
//! [`SecretStore::resolve_env`](chaz_core::security::SecretStore::resolve_env)
//! at seed time. Literal secrets in broadly accessible files warn at startup.
//!
//! [`MatrixBridgeConfig::seed_into`] resolves every reference and writes each
//! login's [`MatrixCredentials`] into the bridge settings DB; it's idempotent,
//! so a direct owner can run it on every boot. Service clients use
//! [`crate::service_settings`] instead. Standing up the bridge's eidetica
//! `AccountSession`, bootstrapping access, and registering the public `LoginRef` pointer
//! are the binary's job (chaz-core `bridge_identity`); this module stops at
//! "the encrypted creds are in the bridge DB".

use crate::credentials::MatrixCredentials;
use chaz_core::bridge_db::BridgeDb;
use chaz_core::config::{LoginConfig, TransportConfig};
use chaz_core::security::SecretStore;
use serde::Deserialize;

/// The Matrix bridge's own config file.
/// `Debug` is hand-written to redact `unlock_password` (a literal value is a
/// valid config, so it can be a plaintext secret).
#[derive(Clone, Deserialize)]
pub struct MatrixBridgeConfig {
    /// State directory for the bridge's eidetica DB + key material. When unset
    /// the binary falls back to a platform default.
    #[serde(default)]
    pub state_dir: Option<String>,

    /// Label for this bridge's settings DB — the `bridge:<label>` name passed
    /// to [`create_bridge_db`](chaz_core::bridge_db::create_bridge_db).
    #[serde(default = "default_label")]
    pub label: String,

    /// Verified public identity for service accounts with duplicate bridge keys.
    pub matrix_bridge_key: Option<String>,

    /// Password that unlocks the bridge settings DB's encrypted credentials
    /// store. A `${ENV}` reference is resolved at seed time.
    pub unlock_password: String,

    /// The per-agent logins this bridge manages. Login ids must be non-empty
    /// and address distinct, non-overlapping credential paths.
    #[serde(default, deserialize_with = "validated_logins")]
    pub logins: Vec<MatrixLoginConfig>,
    /// One explicitly provisioned fixed room on a direct bridge peer.
    pub matrix_history_serving: Option<MatrixHistoryServing>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatrixHistoryServing {
    pub binding: chaz_core::session::fixed_call::Binding,
    pub journal: std::path::PathBuf,
}

impl std::fmt::Debug for MatrixBridgeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MatrixBridgeConfig")
            .field("state_dir", &self.state_dir)
            .field("label", &self.label)
            .field("unlock_password", &"<redacted>")
            .field("logins", &self.logins)
            .finish()
    }
}

/// One login a Matrix bridge manages, tying Matrix credentials to the agent
/// that owns them. Reuses chaz-core's [`LoginConfig`] verbatim (the same
/// `type:`-tagged shape agents used to carry inline) so there's a single
/// transport schema.
#[derive(Debug, Clone, Deserialize)]
pub struct MatrixLoginConfig {
    /// Display name of the agent this login belongs to. Its AgentDb is where
    /// the public `LoginRef` pointer gets registered.
    pub agent: String,

    /// Access ticket for this agent's DB — produced by the executor's
    /// `/agent share` (an `eidetica:?db=…&pr=…` string). A direct Eidetica
    /// owner requires it: the bridge bootstraps Write access through it and
    /// registers the login pointer on the agent DB it points at. A service
    /// client shares the daemon's login and already holds the agent DB, so
    /// the ticket is owner-only there and must be omitted.
    #[serde(default)]
    pub ticket: Option<String>,

    /// Transport identity + credentials (`type: matrix`, homeserver, username,
    /// password, allow_list, …). Secret fields may be `${ENV}` references.
    #[serde(flatten)]
    pub login: LoginConfig,
}

fn validated_logins<'de, D>(deserializer: D) -> Result<Vec<MatrixLoginConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let logins = Vec::<MatrixLoginConfig>::deserialize(deserializer)?;
    validate_login_ids(&logins).map_err(serde::de::Error::custom)?;
    Ok(logins)
}

pub(crate) fn validate_login_ids(logins: &[MatrixLoginConfig]) -> anyhow::Result<()> {
    BridgeDb::validate_credential_login_ids(logins.iter().map(|entry| entry.login.login_id()))
}

fn default_label() -> String {
    "matrix".to_string()
}

impl MatrixLoginConfig {
    /// Map this entry to its `(login_id, credentials)`, resolving any `${ENV}`
    /// reference in the password. The returned `login_id` is the key the
    /// credentials are stored under and matches the public `LoginRef`
    /// identifier.
    pub fn to_credentials(&self) -> anyhow::Result<(String, MatrixCredentials)> {
        let login_id = self.login.login_id().to_string();
        let password = match self.login.secret() {
            Some(raw) => Some(SecretStore::resolve_env(raw).map_err(|e| anyhow::anyhow!(e))?),
            None => None,
        };
        let creds = match &self.login.transport {
            TransportConfig::Matrix(m) => MatrixCredentials {
                homeserver_url: m.homeserver_url.clone(),
                username: m.username.clone(),
                password,
                allow_list: m.allow_list.clone(),
                room_size_limit: m.room_size_limit,
                workspace_manager: m.workspace_manager.clone(),
            },
        };
        Ok((login_id, creds))
    }
}

impl MatrixBridgeConfig {
    /// Emit at most one permission warning for this file at startup.
    pub fn warn_literal_secret_permissions(&self, path: &std::path::Path) {
        chaz_core::security::secrets::warn_literal_secret_permissions(
            path,
            std::iter::once(self.unlock_password.as_str())
                .chain(self.logins.iter().filter_map(|entry| entry.login.secret())),
        );
    }

    /// Resolve every configured login's per-login state directory, in
    /// `logins` order, through the one resolver both the runtime and `keys`
    /// maintenance use. Read-only: any ambiguity refuses the whole set.
    pub fn login_state_dirs(&self) -> anyhow::Result<Vec<crate::login_state::Resolution>> {
        let base = crate::login_state::state_base(self.state_dir.as_deref())?;
        let claimants: Vec<_> = self
            .logins
            .iter()
            .map(|entry| {
                let TransportConfig::Matrix(m) = &entry.login.transport;
                crate::login_state::Claimant {
                    id: entry.login.login_id(),
                    username: &m.username,
                    homeserver_url: &m.homeserver_url,
                }
            })
            .collect();
        crate::login_state::resolve_logins(&base, &claimants)
    }

    /// Resolve the settings-DB unlock password (expanding a `${ENV}` ref).
    pub fn resolve_unlock_password(&self) -> anyhow::Result<String> {
        SecretStore::resolve_env(&self.unlock_password).map_err(|e| anyhow::anyhow!(e))
    }

    /// Seed every configured login's credentials into `bridge_db`, encrypting
    /// them under the resolved unlock password. Idempotent — re-seeding a
    /// `login_id` replaces its prior value — so this is safe to run on every
    /// direct-owner boot. Resolve all `${ENV}` references before writing
    /// credentials together in one transaction.
    pub async fn seed_into(&self, bridge_db: &BridgeDb) -> anyhow::Result<()> {
        let unlock = self.resolve_unlock_password()?;
        let credentials = self
            .logins
            .iter()
            .map(MatrixLoginConfig::to_credentials)
            .collect::<anyhow::Result<Vec<_>>>()?;
        bridge_db
            .seed_credentials_batch(&credentials, &unlock)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chaz_core::bridge_db::{BridgeDb, create_bridge_db};
    use eidetica::AccountSession;
    use eidetica::backend::database::InMemory;
    use eidetica::{Instance, NewAccount};

    async fn test_bridge_db() -> (AccountSession, BridgeDb) {
        let backend = InMemory::new();
        let (_instance, mut user) = Instance::create_backend(
            Box::new(backend),
            NewAccount::with_password("test", "test-password"),
        )
        .await
        .unwrap();
        let (db, _) = create_bridge_db(&mut user, "matrix").await.unwrap();
        (user, db)
    }

    /// Build a sample config whose unlock-password and login-password env refs
    /// use the given (test-unique) var names. Keeps tests from racing on a
    /// shared process-global env var, mirroring `security::secrets` tests.
    fn sample_with(unlock_var: &str, pw_var: &str) -> String {
        format!(
            r#"
state_dir: /var/lib/chaz-matrix
label: matrix
unlock_password: ${{{unlock_var}}}
logins:
  - agent: chaz
    ticket: "eidetica:?db=sha256:agentdbid&pr=iroh:peeraddr"
    type: matrix
    homeserver_url: https://matrix.example
    username: "@chaz:example"
    password: ${{{pw_var}}}
    allow_list: "@patrick:example"
"#
        )
    }

    #[cfg(unix)]
    #[test]
    fn literal_secret_permission_warning() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        for (mode, unlock, password, warnings) in [
            (0o644, "fixture-unlock", "fixture-password", 1),
            (0o600, "fixture-unlock", "fixture-password", 0),
            (0o644, "${MISSING_UNLOCK}", "${MISSING_PASSWORD}", 0),
            (0o644, " $MISSING_UNLOCK ", "$MISSING_PASSWORD", 0),
            (0o644, "${PATH}", "$PATH", 0),
            (0o644, "${MISSING_UNLOCK}", "fixture-password", 1),
            (0o644, "fixture-unlock", "${MISSING_PASSWORD}", 1),
            (0o610, "fixture-unlock", "${MISSING_PASSWORD}", 1),
            (0o602, "fixture-unlock", "${MISSING_PASSWORD}", 1),
            (0o601, "fixture-unlock", "${MISSING_PASSWORD}", 1),
            (0o644, "$", "${MISSING_PASSWORD}", 1),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("bridge.yaml");
            let yaml = sample_with("MISSING_UNLOCK", "MISSING_PASSWORD")
                .replace("${MISSING_UNLOCK}", &format!("\"{unlock}\""))
                .replace("${MISSING_PASSWORD}", &format!("\"{password}\""));
            std::fs::write(&path, &yaml).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let cfg: MatrixBridgeConfig =
                serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let source = dir.path().join("config-link.yaml");
            symlink(&path, &source).unwrap();
            let log = tempfile::NamedTempFile::new().unwrap();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(log.reopen().unwrap())
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                cfg.warn_literal_secret_permissions(&source);
                cfg.warn_literal_secret_permissions(&dir.path().join("missing.yaml"));
                // Resolution is independent of the load-time warning. Even
                // repeated secret use must not emit it again or leak values.
                for _ in 0..2 {
                    let _ = cfg.resolve_unlock_password();
                    let _ = cfg.logins[0].to_credentials();
                }
            });
            let output = std::fs::read_to_string(log.path()).unwrap();
            assert_eq!(output.lines().count(), warnings, "{mode:04o}: {output}");
            if warnings == 1 {
                assert!(output.contains(&source.display().to_string()));
                assert!(output.contains(&format!("mode={mode:04o}")));
            }
            for secret in [
                "fixture-unlock",
                "fixture-password",
                "MISSING_UNLOCK",
                "MISSING_PASSWORD",
            ] {
                assert!(!output.contains(secret), "{output}");
            }
            assert!(!output.contains(&std::env::var("PATH").unwrap()));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), yaml);
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
                mode
            );
        }
    }

    #[test]
    fn parses_full_config() {
        let cfg: MatrixBridgeConfig = serde_yaml::from_str(&sample_with("UNLOCK", "PW")).unwrap();
        assert_eq!(cfg.state_dir.as_deref(), Some("/var/lib/chaz-matrix"));
        assert_eq!(cfg.label, "matrix");
        assert_eq!(cfg.logins.len(), 1);
        let entry = &cfg.logins[0];
        assert_eq!(entry.agent, "chaz");
        assert_eq!(
            entry.ticket.as_deref(),
            Some("eidetica:?db=sha256:agentdbid&pr=iroh:peeraddr")
        );
        assert_eq!(entry.login.login_id(), "@chaz:example");
        assert_eq!(entry.login.transport_kind(), "matrix");
    }

    fn with_logins(entries: &[(&str, Option<&str>)]) -> String {
        let mut yaml = String::from("unlock_password: literal-pw\nlogins:\n");
        for (username, id) in entries {
            yaml.push_str("  - agent: chaz\n    type: matrix\n");
            yaml.push_str("    homeserver_url: https://matrix.example\n");
            yaml.push_str(&format!("    username: {username:?}\n"));
            if let Some(id) = id {
                yaml.push_str(&format!("    id: {id:?}\n"));
            }
        }
        yaml
    }

    #[test]
    fn empty_and_conflicting_login_ids_are_rejected_at_load() {
        for (entries, needle) in [
            (vec![("@a:hs", Some(""))], "empty login id"),
            (vec![("", None)], "empty login id"),
            (vec![("@a:hs", None), ("@a:hs", None)], "repeats login id"),
            (
                vec![("@a:hs", None), ("@b:hs", Some("@a:hs"))],
                "repeats login id",
            ),
            (vec![("@a:hs.org", None), ("@a:hs", None)], "ancestor"),
            (
                vec![("@a:hs.org", None), ("@b:hs", Some("@a:hs..org"))],
                "same credential path",
            ),
        ] {
            let error = serde_yaml::from_str::<MatrixBridgeConfig>(&with_logins(&entries))
                .unwrap_err()
                .to_string();
            assert!(error.contains(needle), "{entries:?}: {error}");
            assert!(!error.contains("literal-pw"), "{error}");
        }
        // Raw bytes: case and whitespace variants are distinct ids, and a
        // shared account under distinct ids is still loadable.
        for entries in [
            vec![("@a:hs", None), ("@A:hs", None)],
            vec![("@a:hs", None), ("@a:hs", Some(" @a:hs"))],
            vec![("@a:hs", None), ("@a:hs", Some("alias"))],
            vec![("@a:hs.org", None), ("@a:hs.net", None)],
        ] {
            let cfg: MatrixBridgeConfig = serde_yaml::from_str(&with_logins(&entries)).unwrap();
            assert_eq!(cfg.logins.len(), 2);
        }
    }

    #[test]
    fn runtime_and_maintenance_share_one_tilde_expanded_login_dir() {
        let base = tempfile::tempdir().unwrap();
        let home = dirs::home_dir().unwrap();
        for (state_dir, expected) in [
            (base.path().display().to_string(), base.path().to_path_buf()),
            (
                "~/chaz-matrix-fixture".to_string(),
                home.join("chaz-matrix-fixture"),
            ),
        ] {
            let yaml = format!(
                "state_dir: {state_dir:?}\n{}",
                with_logins(&[("@a:hs", None)])
            );
            let cfg: MatrixBridgeConfig = serde_yaml::from_str(&yaml).unwrap();
            let dirs = cfg.login_state_dirs().unwrap();
            let want = expected
                .join("matrix")
                .join(crate::login_state::login_dir_name("@a:hs"));
            assert_eq!(dirs, vec![crate::login_state::Resolution::New(want)]);
            // Resolution never creates anything.
            assert!(!expected.join("matrix").exists());
        }
    }

    #[test]
    fn label_defaults_when_omitted() {
        let cfg: MatrixBridgeConfig =
            serde_yaml::from_str("unlock_password: literal-pw\n").unwrap();
        assert_eq!(cfg.label, "matrix");
        assert!(cfg.logins.is_empty());
    }

    #[test]
    fn to_credentials_resolves_env_secret() {
        // SAFETY: single-threaded per #[test]; var name scoped to this test.
        unsafe { std::env::set_var("CHAZ_MATRIX_PW_RESOLVE", "from-env-pw") };
        let cfg: MatrixBridgeConfig = serde_yaml::from_str(&sample_with(
            "CHAZ_MATRIX_UNLOCK_RESOLVE",
            "CHAZ_MATRIX_PW_RESOLVE",
        ))
        .unwrap();
        let (login_id, creds) = cfg.logins[0].to_credentials().unwrap();
        unsafe { std::env::remove_var("CHAZ_MATRIX_PW_RESOLVE") };

        assert_eq!(login_id, "@chaz:example");
        assert_eq!(creds.homeserver_url, "https://matrix.example");
        assert_eq!(creds.username, "@chaz:example");
        assert_eq!(creds.password.as_deref(), Some("from-env-pw"));
        assert_eq!(creds.allow_list.as_deref(), Some("@patrick:example"));
    }

    #[test]
    fn missing_env_secret_errors() {
        // This var is never set → resolution fails.
        let cfg: MatrixBridgeConfig =
            serde_yaml::from_str(&sample_with("UNLOCK", "CHAZ_MATRIX_NEVER_SET_XYZ")).unwrap();
        assert!(cfg.logins[0].to_credentials().is_err());
    }

    #[tokio::test]
    async fn seed_into_resolves_all_login_secrets_before_writing() {
        let yaml = with_logins(&[("@a:hs", None), ("@b:hs", None)])
            + "    password: ${CHAZ_MATRIX_NEVER_SET_BATCH_XYZ}\n";
        let cfg: MatrixBridgeConfig = serde_yaml::from_str(&yaml).unwrap();
        let (_user, db) = test_bridge_db().await;
        let before = db.database().snapshot().await.unwrap();
        assert!(cfg.seed_into(&db).await.is_err());
        assert_eq!(
            db.database().snapshot().await.unwrap().tips(),
            before.tips()
        );
    }

    #[tokio::test]
    async fn seed_into_writes_then_reads_back() {
        // SAFETY: single-threaded per #[test]; var names scoped to this test.
        unsafe {
            std::env::set_var("CHAZ_MATRIX_UNLOCK_SEED", "unlock-pw");
            std::env::set_var("CHAZ_MATRIX_PW_SEED", "hunter2");
        }
        let cfg: MatrixBridgeConfig = serde_yaml::from_str(&sample_with(
            "CHAZ_MATRIX_UNLOCK_SEED",
            "CHAZ_MATRIX_PW_SEED",
        ))
        .unwrap();
        let (_user, db) = test_bridge_db().await;

        // Idempotent: seeding twice leaves a single, current value.
        cfg.seed_into(&db).await.unwrap();
        cfg.seed_into(&db).await.unwrap();

        let got: MatrixCredentials = db
            .read_credentials("@chaz:example", "unlock-pw")
            .await
            .unwrap()
            .expect("seeded");
        unsafe {
            std::env::remove_var("CHAZ_MATRIX_UNLOCK_SEED");
            std::env::remove_var("CHAZ_MATRIX_PW_SEED");
        }
        assert_eq!(got.password.as_deref(), Some("hunter2"));
        assert_eq!(got.username, "@chaz:example");
        assert_eq!(got.homeserver_url, "https://matrix.example");
    }
}
