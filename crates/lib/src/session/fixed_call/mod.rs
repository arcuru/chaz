//! Explicitly provisioned resource calls on a disposable root session.
//!
//! Opt-in callers register the tool and watcher; this carrier does not
//! enable writers on existing sessions. A wake is not execution admission.
//! The serving adapter owns resource-local authorization and safe output.

mod journal;

use super::{
    Session, TURN_ATTEMPTS_STORE, TURN_TRANSCRIPT_STORE, TurnCallIdentity, TurnRequestId,
    TurnRequestState, TurnTranscriptMessage, TurnTranscriptRecord, index_attempt_states,
    turn_transcript_key,
    wait_resume::{ExactWait, plan_exact_wait},
    worker_links::WorkerCallSite,
};
use crate::runtime::{RuntimeResume, ToolResultOutcome};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use eidetica::{
    AccountSession, Database, Entry, PublicKey, Snapshot, Transaction,
    auth::{
        crypto::verify_entry_signature,
        types::{AuthKey, Permission, SigKey},
    },
    crdt::Doc,
    entry::ID,
    service::protocol::ReadScope,
    store::{DocStore, SettingsStore, Table},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::Path,
};

const ROOT_MARKER: &str = "fixed_call_root_v1";
const SETTINGS: &str = "_settings";
const POLICY: &str = "fixed_call_binding_v1";
const CONTROL: &str = "fixed_call_control_v1";
const RECORD: &str = "record";
const MAX_WAIT_SECONDS: i64 = 60;
const MAX_ARGUMENT_BYTES: usize = 2048;
const MAX_RESULT_BYTES: usize = 16 * 1024;
// Includes JSON escaping of the bounded arguments/result and call metadata.
const MAX_RECORD_BYTES: usize = 128 * 1024;
pub(crate) const MATRIX_HISTORY_TOOL: &str = "matrix__history";

/// Exact placement, as configured independently on the requesting and serving
/// side. The model does not select a login, room, or fallback operator.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resource {
    pub transport: String,
    pub login: String,
    pub channel: String,
    pub operation: String,
}

/// Pin this on both peers during provisioning; do not learn a target or key
/// from a request or take the current settings as the local adapter config.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    session: ID,
    generation: String,
    resource: Resource,
    requester: PublicKey,
    fulfiller: PublicKey,
}

impl Binding {
    pub(crate) fn matrix_session(&self) -> Option<&ID> {
        self.permits_sequence().then_some(&self.session)
    }

    pub fn matrix_resource(&self) -> Option<&Resource> {
        self.permits_sequence().then_some(&self.resource)
    }

    /// Allocate a fresh private journal on the serving peer *before* enabling
    /// the binding. A lost journal may not be recreated at its old generation.
    pub fn provision(
        path: &Path,
        session: ID,
        resource: Resource,
        requester: PublicKey,
        fulfiller: PublicKey,
    ) -> Result<Self> {
        let binding = Self {
            session,
            generation: uuid::Uuid::new_v4().to_string(),
            resource,
            requester,
            fulfiller,
        };
        binding.validate()?;
        journal::provision(path, &binding)?;
        Ok(binding)
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.requester != self.fulfiller,
            "operators must be distinct"
        );
        uuid::Uuid::parse_str(&self.generation)?;
        let Resource {
            transport,
            login,
            channel,
            operation,
        } = &self.resource;
        for field in [transport, login, channel, operation] {
            ensure!(
                !field.trim().is_empty()
                    && field.len() <= 256
                    && !field.chars().any(char::is_control),
                "invalid fixed resource field"
            );
        }
        Ok(())
    }

    fn permits_sequence(&self) -> bool {
        self.resource.transport == "matrix" && self.resource.operation == MATRIX_HISTORY_TOOL
    }
}

/// A disposable session is allocated explicitly by its Admin. In particular,
/// a normal Worker, Agent job, or legacy session cannot be retrofitted by
/// setting a mutable `kind`/parent flag. The marker must be in genesis.
pub async fn allocate_root(user: &mut AccountSession, admin: &PublicKey) -> Result<Database> {
    let mut settings = Doc::new();
    // Marked-session provisioning (including Matrix clear) must be able to
    // read this root's name and rule it out as the replacement session.
    settings.set("name", "Fixed call root");
    settings.set(ROOT_MARKER, true);
    let db = user.create_database(settings, admin).await?;
    Session::initialize_turn_schema(&db).await?;
    Ok(db)
}

/// Install the policy and the two direct non-Admin grants atomically. No
/// metadata-tree delegation, ambient/global access, or change to other keys.
/// Recovery can read back the same installed binding, never retarget it.
pub async fn install(db: &Database, binding: &Binding) -> Result<()> {
    binding.validate()?;
    let is_direct_admin = db.auth_identity().is_some_and(|identity| {
        matches!(identity, SigKey::Direct { .. })
            && identity
                .hint()
                .pubkey
                .as_ref()
                .is_some_and(|pk| *identity == SigKey::from_pubkey(pk))
    });
    ensure!(
        is_direct_admin && db.current_permission().await?.can_admin(),
        "binding requires current direct session Admin"
    );
    require_root(db, binding).await?;
    let (txn, _, _) = verified_transaction(db).await?;
    let settings = txn.get_settings()?;
    let auth = closed_auth(&settings).await?;
    if let Some(installed) = read_binding(&settings).await? {
        ensure!(
            installed == *binding,
            "cannot replace an existing fixed binding"
        );
        require_writers(&settings, binding).await?;
        return Ok(());
    }
    for key in [&binding.requester, &binding.fulfiller] {
        match auth.get_key_by_pubkey(key) {
            Ok(grant) => ensure!(is_writer(&grant), "would change an existing operator grant"),
            Err(eidetica::Error::Auth(error))
                if matches!(
                    error.as_ref(),
                    eidetica::auth::AuthError::KeyNotFound { .. }
                ) =>
            {
                settings
                    .set_auth_key(key, AuthKey::active(None, Permission::Write(10)))
                    .await?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    txn.get_store::<DocStore>(SETTINGS)
        .await?
        .set_string(POLICY, serde_json::to_string(binding)?)
        .await?;
    txn.commit().await?;
    Ok(())
}

/// Arguments must be safe to replicate to the session's readers. `context`
/// names the original context frontier; downtime counts against `deadline`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    binding: Binding,
    /// Exact retirement that precedes a later, separately admitted Matrix
    /// history read. Absent on the original request and all one-shot calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after: Option<ID>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_origin: Option<String>,
    call: WorkerCallSite,
    arguments: String,
    context: Snapshot,
    transcript_digest: String,
    issued_at: DateTime<Utc>,
    deadline: DateTime<Utc>,
}

impl Request {
    fn validate(&self) -> Result<()> {
        let window = self.deadline - self.issued_at;
        ensure!(
            self.issued_at <= Utc::now()
                && window > TimeDelta::zero()
                && window <= TimeDelta::seconds(MAX_WAIT_SECONDS),
            "invalid fixed call deadline"
        );
        ensure!(
            self.arguments.len() <= MAX_ARGUMENT_BYTES,
            "fixed call arguments exceed bound"
        );
        ensure!(
            serde_json::from_str::<serde_json::Value>(&self.arguments)?.is_object(),
            "fixed call arguments must be an object"
        );
        Ok(())
    }
}

/// Only a screened, bounded reply may reach the carrier. `Unknown` means
/// there is no provable completion after the durable start, not a retry cue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Answer {
    Reply(String),
    Unavailable,
    Unknown,
}

impl Answer {
    fn validate(&self) -> Result<()> {
        ensure!(
            !matches!(self, Self::Reply(body) if body.len() > MAX_RESULT_BYTES),
            "fixed result exceeds bound"
        );
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Record {
    // One native signed entry is both the issued request AND its wait intent.
    Request(Box<Request>),
    Answer {
        request: ID,
        answer: Answer,
    },
    MatrixAnswer {
        request: ID,
        answer: Answer,
        window: MatrixWindow,
    },
    MatrixWindowClosed {
        generation: String,
    },
    Cancel {
        request: ID,
    },
    Settled {
        request: ID,
    },
}

/// A result is tied to the bridge's accepted invalidation cut, not just its
/// publication time. `None` is the initial cut, with no invalidation yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MatrixWindow {
    invalidation: Option<ID>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Requester,
    Fulfiller,
}

/// Handle opened under one configured direct operator. Callers serialize
/// executor admission/resumption on the owning peer as for other turns.
#[derive(Clone)]
pub struct FixedCall {
    db: Database,
    binding: Binding,
    role: Role,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Wait {
    Pending { deadline: DateTime<Utc> },
    Paired(Answer),
    Expired,
    Cancelled,
    Settled,
}

/// A Matrix-only release candidate, not admission. The executor still has to
/// revalidate the exact attachment, turn context and release policy.
#[doc(hidden)]
pub struct PairedMatrixWait {
    pub(crate) prefix: RuntimeResume,
    pub(crate) record: TurnTranscriptRecord,
    pub(crate) release: Box<MatrixRelease>,
}

pub(crate) struct MatrixWaitPlan {
    pub(crate) site: WorkerCallSite,
    pub(crate) context: Snapshot,
    pub(crate) identity: TurnCallIdentity,
    pub(crate) model_origin: Option<String>,
    pub(crate) next_sequence: u64,
    pub(crate) runtime: RuntimeResume,
    pub(crate) paired: Option<PairedMatrixWait>,
}

impl MatrixWaitPlan {
    pub(crate) fn key(&self) -> String {
        format!(
            "matrix:{}:{:020}:{:010}",
            self.site.attempt_id, self.site.model_sequence, self.site.call_index
        )
    }
}

/// Recheck after projection and immediately at dispatch. A proved pair is
/// durable evidence, not a lease to keep sending its content after a clear.
pub(crate) struct MatrixRelease {
    endpoint: FixedCall,
    call: WorkerCallSite,
    retirement: ID,
    request: ID,
    context: Snapshot,
    deadline: DateTime<Utc>,
    window: MatrixWindow,
    contains_text: bool,
    record: TurnTranscriptRecord,
    pub(crate) model_origin: Option<String>,
}

impl MatrixRelease {
    pub(crate) async fn require_current(&self) -> Result<()> {
        let observation = self.endpoint.observe().await?;
        let (request, _) = observation.exact(&self.call)?;
        ensure!(
            request == &self.request
                && observation.settled.as_ref() == Some(&self.retirement)
                && !observation.cancelled,
            "exact Matrix history settlement is no longer selected"
        );
        self.endpoint
            .check_matrix_attachment(&observation, &self.context)
            .await?;
        // Unlike plan_exact_wait, this must also work just after recording
        // the model admission. It does not authorize restart after admission.
        let records = pending_records(&observation.txn, &self.call).await?;
        ensure!(
            records
                .iter()
                .filter(|row| row.sequence == self.record.sequence)
                .eq([&self.record]),
            "accepted Matrix transcript no longer contains the exact pair"
        );
        if self.contains_text {
            ensure!(
                Utc::now() < self.deadline,
                "paired history result is no longer fresh"
            );
            ensure!(
                observation.matrix_window == self.window,
                "paired history result is outside the current signed Matrix window"
            );
        }
        Ok(())
    }
}

struct Observation {
    txn: Transaction,
    snapshot: Snapshot,
    request: Option<(ID, Request)>,
    answer: Option<Answer>,
    answer_window: Option<MatrixWindow>,
    matrix_window: MatrixWindow,
    cancelled: bool,
    settled: Option<ID>,
    predecessors: HashSet<ID>,
    issued_sites: HashSet<IssuanceSite>,
    // Earlier pages in a reconstructed turn must still come from the same
    // signed Matrix cut, not just the just-paired page at the end.
    matrix_history: HashMap<IssuanceSite, MatrixSettlement>,
}

type IssuanceSite = (String, u64, usize);

struct MatrixSettlement {
    request: Request,
    retirement: ID,
    answer: Answer,
    window: MatrixWindow,
}

impl FixedCall {
    pub(crate) async fn open_matrix_requester(
        user: &AccountSession,
        binding: Binding,
    ) -> Result<Self> {
        let key = binding.requester.clone();
        ensure!(binding.permits_sequence(), "not a Matrix history binding");
        Self::open(user, binding, &key).await
    }

    pub(crate) fn requester_is(&self, key: &PublicKey) -> bool {
        &self.binding.requester == key && self.role == Role::Requester
    }

    pub fn matrix_history_resource(&self) -> Option<&Resource> {
        self.binding.matrix_resource()
    }

    pub async fn matrix_history_join_checkpoint(&self) -> Result<super::matrix_join::Checkpoint> {
        self.require_role(Role::Fulfiller)?;
        let resource = self
            .matrix_history_resource()
            .context("not a Matrix history binding")?;
        super::matrix_join::Checkpoint::read(&self.db, &resource.channel).await
    }

    pub async fn open_matrix_fulfiller(
        user: &AccountSession,
        binding: Binding,
        key: &PublicKey,
    ) -> Result<Self> {
        ensure!(
            binding.permits_sequence() && &binding.fulfiller == key,
            "configured Matrix history fulfiller differs from this bridge"
        );
        Self::open(user, binding, key).await
    }

    /// Coalesce session writes into untrusted wake hints for the one serving
    /// loop. Hold the native callback for exactly the life of that loop.
    pub async fn matrix_history_wakes(
        &self,
    ) -> Result<(eidetica::WriteCallback, tokio::sync::watch::Receiver<()>)> {
        self.require_role(Role::Fulfiller)?;
        ensure!(
            self.binding.permits_sequence(),
            "not a Matrix history binding"
        );
        let (wake, changed) = tokio::sync::watch::channel(());
        let handle = self
            .db
            .on_write(move |_, _| {
                wake.send_replace(());
                async { Ok(()) }
            })
            .await?;
        Ok((handle, changed))
    }

    /// Open as one exact account-held key. In service mode this binds the
    /// read channel as well as the signing key to the same native identity.
    /// Never fall back to the login key or a delegated writer.
    pub async fn open(user: &AccountSession, binding: Binding, key: &PublicKey) -> Result<Self> {
        ensure!(
            key == &binding.requester || key == &binding.fulfiller,
            "key is not a bound operator"
        );
        let db = user.open_database_with_key(&binding.session, key).await?;
        Self::open_bound(db, binding).await
    }

    async fn open_bound(db: Database, binding: Binding) -> Result<Self> {
        binding.validate()?;
        require_root(&db, &binding).await?;
        let role = if db.auth_identity() == Some(&SigKey::from_pubkey(&binding.requester)) {
            Role::Requester
        } else if db.auth_identity() == Some(&SigKey::from_pubkey(&binding.fulfiller)) {
            Role::Fulfiller
        } else {
            bail!("handle is not a bound direct operator");
        };
        let endpoint = Self { db, binding, role };
        endpoint.transaction().await?;
        Ok(endpoint)
    }

    /// Publish only an already admitted, final pending call, with its original
    /// effective arguments. On uncertain publication, observe; do not reissue.
    pub async fn issue(
        &mut self,
        call: WorkerCallSite,
        arguments: String,
        context: Snapshot,
        deadline: DateTime<Utc>,
    ) -> Result<ID> {
        self.issue_with_model_origin(call, arguments, context, deadline, None)
            .await
    }

    pub(crate) async fn issue_with_model_origin(
        &self,
        call: WorkerCallSite,
        arguments: String,
        context: Snapshot,
        deadline: DateTime<Utc>,
        model_origin: Option<String>,
    ) -> Result<ID> {
        self.require_role(Role::Requester)?;
        let observation = self.observe().await?;
        ensure!(
            observation.request.is_none()
                || (self.binding.permits_sequence() && observation.settled.is_some()),
            "binding already issued a call"
        );
        ensure!(
            !observation.issued_sites.contains(&issuance_site(&call)),
            "fixed history invocation was already issued"
        );
        ensure!(!context.is_empty(), "missing original context frontier");
        Session::require_accepted_history_frontier(&self.db, &context).await?;
        self.check_matrix_attachment(&observation, &context).await?;
        let mut request = Request {
            binding: self.binding.clone(),
            after: observation.settled,
            model_origin,
            call,
            arguments,
            context,
            transcript_digest: String::new(),
            issued_at: Utc::now(),
            deadline,
        };
        request.validate()?;
        let records = pending_records(&observation.txn, &request.call).await?;
        plan_prefix(&request, &records)?;
        request.transcript_digest = digest(&records)?;
        ensure!(
            Utc::now() < deadline,
            "fixed call expired before publication"
        );
        write_record(&observation.txn, &Record::Request(Box::new(request))).await?;
        Ok(observation.txn.commit().await?)
    }

    /// One verified reconciliation on the serving peer. The adapter callback
    /// must use only this resource, enforce its local permissions and limits,
    /// and screen the reply before returning it. Never pass a raw tool host.
    /// Returns `None` for no runnable call, including duplicate deliveries of
    /// an already-published result. Journal ownership is peer-local, not a lease.
    pub async fn fulfill<F, Fut>(&self, journal_path: &Path, effect: F) -> Result<Option<Answer>>
    where
        F: FnOnce(String) -> Fut,
        Fut: Future<Output = Answer>,
    {
        ensure!(
            !self.binding.permits_sequence(),
            "Matrix history requires a publication freshness check"
        );
        self.fulfill_checked(
            journal_path,
            |_, args| effect(args),
            |_| async { true },
            || true,
        )
        .await
    }

    /// Serve Matrix only with an independent resource-local freshness check
    /// on the exact invocation. The guard runs before publishing both newly
    /// fetched and saved replies. A lost guard never repeats the history fetch.
    pub async fn fulfill_matrix_history<F, Fut, C, Check>(
        &self,
        journal_path: &Path,
        effect: F,
        still_current: C,
        can_publish: impl FnOnce() -> bool + Send,
    ) -> Result<Option<Answer>>
    where
        F: FnOnce(ID, String) -> Fut,
        Fut: Future<Output = Answer>,
        C: FnOnce(ID) -> Check,
        Check: Future<Output = bool>,
    {
        ensure!(
            self.binding.permits_sequence(),
            "not a Matrix history binding"
        );
        self.fulfill_checked(journal_path, effect, still_current, can_publish)
            .await
    }

    /// Publish a locally observed clear or join/leave transition, without
    /// starting a turn or exposing Matrix event bodies to the session.
    pub async fn invalidate_matrix_history_window(&self) -> Result<()> {
        self.require_role(Role::Fulfiller)?;
        ensure!(
            self.binding.permits_sequence(),
            "not a Matrix history binding"
        );
        let (txn, _, _) = self.transaction().await?;
        write_record(
            &txn,
            &Record::MatrixWindowClosed {
                generation: self.binding.generation.clone(),
            },
        )
        .await?;
        txn.commit().await?;
        Ok(())
    }

    async fn fulfill_checked<F, Fut, C, Check>(
        &self,
        journal_path: &Path,
        effect: F,
        still_current: C,
        can_publish: impl FnOnce() -> bool + Send,
    ) -> Result<Option<Answer>>
    where
        F: FnOnce(ID, String) -> Fut,
        Fut: Future<Output = Answer>,
        C: FnOnce(ID) -> Check,
        Check: Future<Output = bool>,
    {
        self.require_role(Role::Fulfiller)?;
        let mut journal = journal::Journal::open(journal_path, &self.binding)?;
        let current = self.observe().await?;
        let Some((id, request)) = current.request.as_ref() else {
            return Ok(None);
        };
        if current.cancelled
            || current.settled.is_some()
            || current.answer.is_some()
            || Utc::now() >= request.deadline
        {
            return Ok(None);
        }
        self.check_matrix_attachment(&current, &request.context)
            .await?;
        let state = journal.state(id, &current.predecessors)?;
        let (answer, window) = match state {
            journal::State::Saved(answer, window) => (answer, window),
            journal::State::Started => {
                let answer = Answer::Unknown;
                journal.save_with_window(id, &answer, None)?;
                (answer, None)
            }
            journal::State::Empty => {
                validate_pending(&current.txn, request).await?;
                journal.start(id)?;
                // Starting is a durable, conservative fence. Even if authority
                // changes before we reach the effect, restart cannot clear it.
                let before = self.observe().await?;
                if !before.is_pending(id) || Utc::now() >= request.deadline {
                    return Ok(None);
                }
                self.check_matrix_attachment(&before, &request.context)
                    .await?;
                validate_pending(&before.txn, request).await?;
                let remaining = (request.deadline - Utc::now()).to_std().unwrap_or_default();
                if remaining.is_zero() {
                    return Ok(None);
                }
                let answer = tokio::time::timeout(remaining, async {
                    effect(id.clone(), request.arguments.clone()).await
                })
                .await
                .unwrap_or(Answer::Unknown);
                // Oversized output is never put in either journal or session.
                let answer = if answer.validate().is_ok() {
                    answer
                } else {
                    Answer::Unavailable
                };
                let window = self
                    .binding
                    .permits_sequence()
                    .then_some(before.matrix_window);
                journal.save_with_window(id, &answer, window.as_ref())?;
                (answer, window)
            }
        };
        let answer = if matches!(answer, Answer::Reply(_)) {
            let remaining = (request.deadline - Utc::now()).to_std().unwrap_or_default();
            if remaining.is_zero() {
                return Ok(None);
            }
            if tokio::time::timeout(remaining, still_current(id.clone()))
                .await
                .is_ok_and(|fresh| fresh)
            {
                answer
            } else {
                tracing::warn!(
                    "Fixed Matrix history result is unavailable: cannot verify freshness"
                );
                Answer::Unavailable
            }
        } else {
            answer
        };
        let fresh = self.observe().await?;
        if !fresh.is_pending(id) || Utc::now() >= request.deadline {
            return Ok(None);
        }
        self.check_matrix_attachment(&fresh, &request.context)
            .await?;
        validate_pending(&fresh.txn, request).await?;
        let answer = if self.binding.permits_sequence()
            && matches!(answer, Answer::Reply(_))
            && window.as_ref() != Some(&fresh.matrix_window)
        {
            tracing::warn!(
                "Fixed Matrix history result is unavailable: window changed before publication"
            );
            Answer::Unavailable
        } else {
            answer
        };
        if Utc::now() >= request.deadline {
            return Ok(None);
        }
        let record = if self.binding.permits_sequence() {
            Record::MatrixAnswer {
                request: id.clone(),
                answer: answer.clone(),
                window: fresh.matrix_window,
            }
        } else {
            Record::Answer {
                request: id.clone(),
                answer: answer.clone(),
            }
        };
        write_record(&fresh.txn, &record).await?;
        // The adapter's local cut may have closed during the awaited reads
        // or transaction preparation. No publication starts on a closed cut.
        if !can_publish() {
            tracing::warn!("Fixed Matrix history result is unavailable: local window closed");
            return Ok(None);
        }
        fresh.txn.commit().await?;
        Ok(Some(answer))
    }

    pub async fn cancel(&mut self, call: &WorkerCallSite) -> Result<()> {
        self.require_role(Role::Requester)?;
        let observation = self.observe().await?;
        let (id, _) = observation.exact(call)?;
        if !observation.cancelled && observation.settled.is_none() {
            write_record(
                &observation.txn,
                &Record::Cancel {
                    request: id.clone(),
                },
            )
            .await?;
            observation.txn.commit().await?;
        }
        Ok(())
    }

    /// Recover the exact call of an already-selected interrupted attempt.
    /// This read does not grant execution admission or publish a request.
    pub async fn pending_call(
        &self,
        request_id: &TurnRequestId,
        attempt_id: &str,
    ) -> Result<Option<WorkerCallSite>> {
        self.require_role(Role::Requester)?;
        let observation = self.observe().await?;
        let Some((_, request)) = observation.request.as_ref() else {
            return Ok(None);
        };
        if observation.settled.is_some()
            || &request.call.request_id != request_id
            || request.call.attempt_id != attempt_id
        {
            return Ok(None);
        }
        self.check_matrix_attachment(&observation, &request.context)
            .await?;
        validate_pending(&observation.txn, request).await?;
        Ok(Some(request.call.clone()))
    }

    pub(crate) async fn matrix_wait_plan(
        &self,
        request_id: &TurnRequestId,
        attempt_id: &str,
    ) -> Result<Option<MatrixWaitPlan>> {
        self.require_role(Role::Requester)?;
        ensure!(
            self.binding.permits_sequence(),
            "not a Matrix history binding"
        );
        let observation = self.observe().await?;
        let Some((_, request)) = &observation.request else {
            return Ok(None);
        };
        let site = &request.call;
        if &site.request_id != request_id || site.attempt_id != attempt_id {
            return Ok(None);
        }
        ensure!(
            site.execution_id.is_none(),
            "Matrix history cannot restore an execution branch"
        );
        let (runtime, next_sequence, identity, paired) = if observation.settled.is_some() {
            let proof = self
                .paired_matrix_wait(request_id, attempt_id)
                .await?
                .context("selected Matrix history pair changed")?;
            ensure!(
                proof.release.call == *site && proof.release.context == request.context,
                "selected Matrix history invocation changed"
            );
            let seq = proof
                .record
                .sequence
                .checked_add(1)
                .context("Matrix transcript sequence overflow")?;
            let identity = proof
                .record
                .identity
                .clone()
                .context("missing Matrix recorder identity")?;
            (proof.prefix.clone(), seq, identity, Some(proof))
        } else {
            Session::require_accepted_history_frontier(&self.db, &request.context).await?;
            self.check_matrix_attachment(&observation, &request.context)
                .await?;
            let records = pending_records(&observation.txn, site).await?;
            let (runtime, seq, identity) = validate_prefix(request, &records)?;
            (runtime, seq, identity, None)
        };
        Ok(Some(MatrixWaitPlan {
            site: site.clone(),
            context: request.context.clone(),
            identity,
            model_origin: request.model_origin.clone(),
            next_sequence,
            runtime,
            paired,
        }))
    }

    /// Recover the narrow crash boundary after pairing but before the next
    /// logical model request. Never fall back to re-entering the pending wait.
    pub(crate) async fn paired_matrix_wait(
        &self,
        request_id: &TurnRequestId,
        attempt_id: &str,
    ) -> Result<Option<PairedMatrixWait>> {
        self.require_role(Role::Requester)?;
        ensure!(
            self.binding.permits_sequence(),
            "not a Matrix history binding"
        );
        let observation = self.observe().await?;
        let Some((request_entry, request)) = observation.request.as_ref() else {
            return Ok(None);
        };
        let Some(retirement) = observation.settled.as_ref() else {
            return Ok(None);
        };
        let call = &request.call;
        if &call.request_id != request_id || call.attempt_id != attempt_id {
            return Ok(None);
        }
        ensure!(!observation.cancelled, "fixed history wait was cancelled");
        Session::require_accepted_history_frontier(&self.db, &request.context).await?;
        self.check_matrix_attachment(&observation, &request.context)
            .await?;
        let mut records = pending_records(&observation.txn, call).await?;
        let record = records.pop().context("missing paired history result")?;
        let (prefix, sequence, identity) = validate_prefix(request, &records)?;
        ensure!(
            record.sequence == sequence
                && &record.request_id == request_id
                && record.identity.as_ref() == Some(&identity),
            "paired history result identity changed"
        );
        let TurnTranscriptMessage::ToolResult {
            model_sequence,
            call_index,
            call_id,
            name,
            output,
            outcome,
            ..
        } = &record.message
        else {
            bail!("transcript advanced past the paired history wait");
        };
        ensure!(
            *model_sequence == call.model_sequence
                && *call_index == call.call_index
                && call_id == &call.call_id
                && name == MATRIX_HISTORY_TOOL
                && !matches!(
                    outcome,
                    ToolResultOutcome::Cancelled | ToolResultOutcome::Unknown { .. }
                ),
            "history result is not paired with the original call"
        );
        ensure!(
            *outcome != ToolResultOutcome::Success || Utc::now() < request.deadline,
            "paired history result is no longer fresh"
        );
        if *outcome == ToolResultOutcome::Success {
            ensure!(
                observation.answer_window.as_ref() == Some(&observation.matrix_window)
                    && matches!(observation.answer.as_ref(), Some(Answer::Reply(reply)) if reply == output),
                "paired history result is outside the current signed Matrix window"
            );
        }
        // The retirement ID came from verified, requester-signed control
        // entries. Read its actual delta, not the merged table value at its
        // frontier: the latter can also see a separately written result.
        self.require_matrix_retirement(retirement, &record).await?;
        ensure!(
            !super::usage::has_admission_after(&observation.txn, attempt_id, call.model_sequence)
                .await?,
            "next model round was already admitted"
        );
        let mut deadline = request.deadline;
        let mut contains_text = *outcome == ToolResultOutcome::Success;
        for previous in &records {
            let TurnTranscriptMessage::ToolResult {
                model_sequence,
                call_index,
                call_id,
                name,
                output,
                outcome: ToolResultOutcome::Success,
            } = &previous.message
            else {
                continue;
            };
            if name != MATRIX_HISTORY_TOOL {
                continue;
            }
            let MatrixSettlement {
                request: earlier,
                retirement,
                answer,
                window,
            } = observation
                .matrix_history
                .get(&(attempt_id.to_owned(), *model_sequence, *call_index))
                .context("prior history has no exact signed settlement")?;
            ensure!(
                earlier.model_origin == request.model_origin
                    && earlier.call.call_id == *call_id
                    && earlier.call.request_id == *request_id
                    && earlier.context == request.context
                    && Utc::now() < earlier.deadline
                    && window == &observation.matrix_window
                    && matches!(answer, Answer::Reply(reply) if reply == output),
                "prior history is outside the current signed Matrix window"
            );
            self.require_matrix_retirement(retirement, previous).await?;
            contains_text = true;
            deadline = deadline.min(earlier.deadline);
        }
        Ok(Some(PairedMatrixWait {
            prefix,
            release: Box::new(MatrixRelease {
                endpoint: self.clone(),
                call: call.clone(),
                request: request_entry.clone(),
                retirement: retirement.clone(),
                context: request.context.clone(),
                deadline,
                window: observation.matrix_window,
                contains_text,
                record: record.clone(),
                model_origin: request.model_origin.clone(),
            }),
            record,
        }))
    }

    async fn require_matrix_retirement(
        &self,
        retirement: &ID,
        record: &TurnTranscriptRecord,
    ) -> Result<()> {
        let entry = self.db.get_entry(retirement).await?;
        let delta: Doc = serde_json::from_slice(entry.data(TURN_TRANSCRIPT_STORE)?)?;
        let raw = delta
            .get_as::<&str>(&turn_transcript_key(record))
            .context("retirement does not commit its history result")?;
        ensure!(
            serde_json::from_str::<TurnTranscriptRecord>(raw)? == *record,
            "paired history result differs from its signed retirement"
        );
        Ok(())
    }

    /// Reload only the original wait. A wrong invocation, missing checkpoint
    /// or advanced/changed transcript holds; none of these paths submits work.
    /// Pair the native result and retire the wait in the same transaction. This
    /// pilot has no result hooks or automatic next-model dispatch.
    pub async fn resume(&mut self, call: &WorkerCallSite) -> Result<Wait> {
        Ok(self.resume_checked(call, |_| true).await?.0)
    }

    pub(crate) async fn resume_checked(
        &self,
        call: &WorkerCallSite,
        accepts_output: impl FnOnce(&str) -> bool + Send,
    ) -> Result<(Wait, Option<TurnTranscriptRecord>)> {
        self.require_role(Role::Requester)?;
        let observation = self.observe().await?;
        let (id, request) = observation.exact(call)?;
        let id = id.clone();
        if observation.settled.is_some() {
            return Ok((Wait::Settled, None));
        }
        Session::require_accepted_history_frontier(&self.db, &request.context).await?;
        self.check_matrix_attachment(&observation, &request.context)
            .await?;
        let (sequence, identity) = validate_pending(&observation.txn, request).await?;
        let (wait, outcome, mut output) = if observation.cancelled {
            (
                Wait::Cancelled,
                ToolResultOutcome::Cancelled,
                "Fixed resource wait cancelled".into(),
            )
        } else if Utc::now() >= request.deadline {
            (
                Wait::Expired,
                ToolResultOutcome::TimedOut,
                "Fixed resource deadline expired; execution is not confirmed".into(),
            )
        } else {
            let Some(mut answer) = observation.answer else {
                return Ok((
                    Wait::Pending {
                        deadline: request.deadline,
                    },
                    None,
                ));
            };
            if self.binding.permits_sequence()
                && matches!(&answer, Answer::Reply(output) if
                    observation.answer_window.as_ref() != Some(&observation.matrix_window)
                    || !accepts_output(output))
            {
                answer = Answer::Unavailable;
            }
            let (outcome, output) = match &answer {
                Answer::Reply(result) => (ToolResultOutcome::Success, result.clone()),
                Answer::Unavailable => (
                    ToolResultOutcome::Unavailable,
                    "Fixed resource unavailable".into(),
                ),
                Answer::Unknown => (
                    ToolResultOutcome::Error,
                    "Fixed resource outcome unknown".into(),
                ),
            };
            (Wait::Paired(answer), outcome, output)
        };
        if self.binding.permits_sequence() && outcome != ToolResultOutcome::Success {
            tracing::warn!(?outcome, "Fixed Matrix history query unavailable");
            output = serde_json::json!({"status": "unavailable", "reason": output}).to_string();
        }
        let record = TurnTranscriptRecord {
            request_id: call.request_id.clone(),
            attempt_id: call.attempt_id.clone(),
            sequence,
            timestamp: Utc::now(),
            identity: Some(identity),
            message: TurnTranscriptMessage::ToolResult {
                model_sequence: call.model_sequence,
                call_index: call.call_index,
                call_id: call.call_id.clone(),
                name: self.binding.resource.operation.clone(),
                output,
                outcome,
            },
        };
        observation
            .txn
            .get_store::<Table<TurnTranscriptRecord>>(TURN_TRANSCRIPT_STORE)
            .await?
            .set(turn_transcript_key(&record), record.clone())
            .await?;
        write_record(&observation.txn, &Record::Settled { request: id }).await?;
        if matches!(wait, Wait::Paired(_)) {
            super::mark_content_in_txn(&observation.txn).await?;
        }
        observation.txn.commit().await?;
        Ok((wait, Some(record)))
    }

    fn require_role(&self, role: Role) -> Result<()> {
        ensure!(self.role == role, "wrong fixed call role");
        Ok(())
    }

    /// Value equality is not enough: a detach and reattach can restore the
    /// same tuple without preserving the original authorization window.
    async fn check_matrix_attachment(
        &self,
        current: &Observation,
        context: &Snapshot,
    ) -> Result<()> {
        if !self.binding.permits_sequence() {
            return Ok(());
        }
        let resource = &self.binding.resource;
        ensure!(
            super::transport::session_attachment_in(&current.txn)
                .await?
                .is_some_and(|a| {
                    a.transport == resource.transport
                        && a.login_id == resource.login
                        && a.channel == resource.channel
                }),
            "fixed Matrix attachment no longer matches the pinned room/login"
        );
        let pinned = self.attachment_writes(context).await?;
        ensure!(
            !pinned.is_empty() && pinned == self.attachment_writes(&current.snapshot).await?,
            "fixed Matrix attachment changed since the original context"
        );
        Ok(())
    }

    async fn attachment_writes(&self, snapshot: &Snapshot) -> Result<HashSet<ID>> {
        use super::transport::STORE_TRANSPORT_BINDINGS as STORE;
        Ok(
            super::execution::store_entries_at(&self.db, STORE, snapshot)
                .await?
                .into_iter()
                .filter(|entry| entry.data(STORE).is_ok())
                .map(|entry| entry.id())
                .collect(),
        )
    }

    async fn transaction(&self) -> Result<(Transaction, Vec<ID>, Snapshot)> {
        // Current native verdict on this actual signing handle, separate from
        // historical Entry validation and direct grants of the other operator.
        ensure!(
            matches!(self.db.current_permission().await?, Permission::Write(_)),
            "native operator Write is not current"
        );
        let (txn, tips, snapshot) = verified_transaction(&self.db).await?;
        let settings = txn.get_settings()?;
        ensure!(
            read_binding(&settings).await?.as_ref() == Some(&self.binding),
            "fixed binding is absent or changed"
        );
        require_writers(&settings, &self.binding).await?;
        Ok((txn, tips, snapshot))
    }

    async fn observe(&self) -> Result<Observation> {
        let (txn, tips, snapshot) = self.transaction().await?;
        let entries = self
            .db
            .get_store_entries(CONTROL, &tips, ReadScope::Verified)
            .await?;
        let mut observation = Observation {
            txn,
            snapshot,
            request: None,
            answer: None,
            answer_window: None,
            matrix_window: MatrixWindow { invalidation: None },
            cancelled: false,
            settled: None,
            predecessors: HashSet::new(),
            issued_sites: HashSet::new(),
            matrix_history: HashMap::new(),
        };
        let mut requests = HashMap::new();
        let mut parents = HashMap::new();
        let mut retirements = HashMap::new();
        let mut others = Vec::new();
        let mut invalidations = HashSet::new();
        for entry in entries {
            let id = entry.id();
            if self.binding.permits_sequence() {
                parents.insert(id.clone(), entry.subtree_parents(CONTROL)?);
            }
            let Ok(record) = decode_record(&entry) else {
                continue;
            };
            let role = if matches!(
                record,
                Record::Answer { .. }
                    | Record::MatrixAnswer { .. }
                    | Record::MatrixWindowClosed { .. }
            ) {
                Role::Fulfiller
            } else {
                Role::Requester
            };
            if !self.issued_by(&entry, role).await? {
                continue;
            }
            match record {
                Record::Request(request) => {
                    if request.binding != self.binding || request.validate().is_err() {
                        continue;
                    }
                    let at_issue = self
                        .db
                        .new_transaction_at(&Snapshot::from(entry.parents()?))
                        .await?;
                    let settings = at_issue.get_settings()?;
                    ensure!(
                        read_binding(&settings).await?.as_ref() == Some(&self.binding),
                        "request was not issued under its binding"
                    );
                    require_writers(&settings, &self.binding).await?;
                    if self.binding.permits_sequence() {
                        ensure!(
                            observation
                                .issued_sites
                                .insert(issuance_site(&request.call)),
                            "fixed history invocation was issued more than once"
                        );
                    }
                    requests.insert(id, *request);
                }
                Record::Settled { request } => {
                    retirements.insert(id, request);
                }
                Record::MatrixWindowClosed { generation }
                    if self.binding.permits_sequence() && generation == self.binding.generation =>
                {
                    invalidations.insert(id);
                }
                other => others.push((id, other)),
            }
        }
        // An ambiguous cut never authorizes a release. Compare ancestry,
        // not wall clocks or arrival order on the two peers.
        let ancestors = control_ancestors(
            &parents,
            invalidations
                .iter()
                .flat_map(|id| parents.get(id).into_iter().flatten()),
        );
        for id in invalidations.difference(&ancestors) {
            ensure!(
                observation.matrix_window.invalidation.is_none(),
                "ambiguous signed Matrix window"
            );
            observation.matrix_window.invalidation = Some(id.clone());
        }
        for (id, request) in &requests {
            if let Some(after) = &request.after {
                let previous = retirements.get(after).context("missing fixed retirement")?;
                ensure!(
                    self.binding.permits_sequence()
                        && requests.contains_key(previous)
                        && control_contains(&parents, after, previous)
                        && control_contains(&parents, id, after)
                        && observation.predecessors.insert(previous.clone()),
                    "fixed history request does not extend one retired invocation"
                );
            }
        }
        let mut matrix_answers = HashMap::new();
        if self.binding.permits_sequence() {
            for (source, record) in &others {
                let Record::MatrixAnswer {
                    request,
                    answer,
                    window,
                } = record
                else {
                    continue;
                };
                if !requests.contains_key(request) || answer.validate().is_err() {
                    continue;
                }
                ensure!(
                    control_contains(&parents, source, request),
                    "Matrix answer is not after its request"
                );
                ensure!(
                    window.invalidation.as_ref().is_none_or(|cut| {
                        invalidations.contains(cut) && control_contains(&parents, source, cut)
                    }),
                    "Matrix answer has no signed window at its publication cut"
                );
                ensure!(
                    matrix_answers.insert(request, (answer, window)).is_none(),
                    "conflicting Matrix answers"
                );
            }
            for (retirement, id) in &retirements {
                if !observation.predecessors.contains(id) {
                    continue;
                }
                let (Some(request), Some((answer, window))) =
                    (requests.get(id), matrix_answers.get(id))
                else {
                    continue;
                };
                ensure!(
                    control_contains(&parents, retirement, id),
                    "Matrix retirement is not after its request"
                );
                ensure!(
                    observation
                        .matrix_history
                        .insert(
                            issuance_site(&request.call),
                            MatrixSettlement {
                                request: request.clone(),
                                retirement: retirement.clone(),
                                answer: (*answer).clone(),
                                window: (*window).clone(),
                            }
                        )
                        .is_none(),
                    "conflicting prior history retirements"
                );
            }
        }
        let mut current = requests
            .into_iter()
            .filter(|(id, _)| !observation.predecessors.contains(id));
        observation.request = current.next();
        ensure!(
            current.next().is_none(),
            "multiple requests for the same fixed binding"
        );
        if let Some((id, _)) = &observation.request {
            for (retirement, request) in retirements {
                if request == *id {
                    ensure!(
                        !self.binding.permits_sequence()
                            || (observation.settled.is_none()
                                && control_contains(&parents, &retirement, id)),
                        "conflicting fixed retirements"
                    );
                    observation.settled = Some(retirement);
                }
            }
            if let Some((answer, window)) = matrix_answers.get(id) {
                observation.answer = Some((*answer).clone());
                observation.answer_window = Some((*window).clone());
            }
            for (_, record) in others {
                match record {
                    Record::Answer { request, answer }
                        if !self.binding.permits_sequence()
                            && request == *id
                            && answer.validate().is_ok() =>
                    {
                        ensure!(
                            observation
                                .answer
                                .as_ref()
                                .is_none_or(|previous| *previous == answer),
                            "conflicting fixed results"
                        );
                        observation.answer = Some(answer);
                    }
                    Record::Cancel { request } if request == *id => observation.cancelled = true,
                    _ => {}
                }
            }
        }
        Ok(observation)
    }

    async fn issued_by(&self, entry: &Entry, role: Role) -> Result<bool> {
        let expected = match role {
            Role::Requester => &self.binding.requester,
            Role::Fulfiller => &self.binding.fulfiller,
        };
        // Native verification is historical. Match the concrete public key
        // as well: a valid signature by an ordinary session writer is not it.
        Ok(entry.root().as_ref() == Some(&self.binding.session)
            && entry.auth().key == SigKey::from_pubkey(expected)
            && verify_entry_signature(entry, expected).is_ok()
            && self.db.verify_entry_signature(entry.id()).await?)
    }
}

fn issuance_site(call: &WorkerCallSite) -> IssuanceSite {
    (
        call.attempt_id.clone(),
        call.model_sequence,
        call.call_index,
    )
}

impl Observation {
    fn exact(&self, call: &WorkerCallSite) -> Result<(&ID, &Request)> {
        let (id, request) = self
            .request
            .as_ref()
            .context("exact fixed request/checkpoint unavailable")?;
        ensure!(
            request.call == *call,
            "fixed wait belongs to a different invocation"
        );
        Ok((id, request))
    }

    fn is_pending(&self, id: &ID) -> bool {
        self.request.as_ref().is_some_and(|(seen, _)| seen == id)
            && self.answer.is_none()
            && !self.cancelled
            && self.settled.is_none()
    }
}

/// The verified control frontier includes foreign and undecodable entries;
/// they can sit between two valid records but do not authorize a successor.
fn control_contains(parents: &HashMap<ID, Vec<ID>>, tip: &ID, ancestor: &ID) -> bool {
    let mut pending: Vec<_> = parents.get(tip).into_iter().flatten().collect();
    let mut seen = HashSet::new();
    while let Some(id) = pending.pop() {
        if id == ancestor {
            return true;
        }
        if seen.insert(id) {
            pending.extend(parents.get(id).into_iter().flatten());
        }
    }
    false
}

fn control_ancestors<'a>(
    parents: &'a HashMap<ID, Vec<ID>>,
    seeds: impl IntoIterator<Item = &'a ID>,
) -> HashSet<ID> {
    let mut pending: Vec<_> = seeds.into_iter().collect();
    let mut seen = HashSet::new();
    while let Some(id) = pending.pop() {
        if seen.insert(id.clone()) {
            pending.extend(parents.get(id).into_iter().flatten());
        }
    }
    seen
}

async fn verified_transaction(db: &Database) -> Result<(Transaction, Vec<ID>, Snapshot)> {
    // As in the native Provider-record proof: ReadScope does NOT sanitize
    // caller-provided store tips. Get both frontiers from a verified read.
    let context = db
        .transaction_context(&[CONTROL.into()], ReadScope::Verified)
        .await?;
    let tips = context.subtree_parents[CONTROL]
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    let parents = Snapshot::from(
        context
            .main_parents
            .into_iter()
            .map(|(id, _)| id)
            .collect::<Vec<_>>(),
    );
    Session::history_at(db, &parents).await?.require_legacy()?;
    Ok((db.new_transaction_at(&parents).await?, tips, parents))
}

async fn require_root(db: &Database, binding: &Binding) -> Result<()> {
    ensure!(*db.root_id() == binding.session, "wrong session root");
    let root = db.get_entry(db.root_id()).await?;
    let genesis: Doc = serde_json::from_slice(root.data(SETTINGS)?)?;
    ensure!(
        root.is_root()
            && genesis.get_as::<bool>(ROOT_MARKER) == Some(true)
            && db.verify_entry_signature(root.id()).await?,
        "not a provisioned fixed-call root"
    );
    Ok(())
}

pub(super) async fn has_matrix_binding(db: &Database) -> Result<bool> {
    let txn = db.new_transaction().await?;
    Ok(read_binding(&txn.get_settings()?)
        .await?
        .is_some_and(|b| b.permits_sequence()))
}

async fn read_binding(settings: &SettingsStore) -> Result<Option<Binding>> {
    match settings.get_string(POLICY).await {
        Ok(raw) if raw.len() <= MAX_RECORD_BYTES => Ok(Some(serde_json::from_str(&raw)?)),
        Ok(_) => bail!("fixed binding exceeds bound"),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn closed_auth(settings: &SettingsStore) -> Result<eidetica::auth::settings::AuthSettings> {
    let doc = settings.get_all().await?;
    ensure!(
        doc.get("auth.global").is_none() && doc.get("auth.delegations").is_none(),
        "global/delegated session authority is outside the fixed-call proof"
    );
    Ok(settings.auth_snapshot().await?)
}

fn is_writer(key: &AuthKey) -> bool {
    key.is_active() && matches!(key.permissions(), Permission::Write(_))
}

async fn require_writers(settings: &SettingsStore, binding: &Binding) -> Result<()> {
    let auth = closed_auth(settings).await?;
    for key in [&binding.requester, &binding.fulfiller] {
        ensure!(
            auth.get_key_by_pubkey(key)
                .is_ok_and(|grant| is_writer(&grant)),
            "fixed operator lacks current direct Write"
        );
    }
    Ok(())
}

fn decode_record(entry: &Entry) -> Result<Record> {
    let data = entry.data(CONTROL)?;
    ensure!(
        data.len() <= 2 * MAX_RECORD_BYTES,
        "fixed call entry exceeds bound"
    );
    let doc: Doc = serde_json::from_slice(data)?;
    let raw = doc.get_as::<&str>(RECORD).context("no fixed call record")?;
    ensure!(
        raw.len() <= MAX_RECORD_BYTES,
        "fixed call record exceeds bound"
    );
    Ok(serde_json::from_str(raw)?)
}

async fn write_record(txn: &Transaction, record: &Record) -> Result<()> {
    let raw = serde_json::to_string(record)?;
    ensure!(
        raw.len() <= MAX_RECORD_BYTES,
        "fixed call record exceeds bound"
    );
    txn.get_store::<DocStore>(CONTROL)
        .await?
        .set_string(RECORD, raw)
        .await?;
    Ok(())
}

async fn pending_records(
    txn: &Transaction,
    call: &WorkerCallSite,
) -> Result<Vec<TurnTranscriptRecord>> {
    let attempts = txn
        .get_store::<Table<super::TurnAttempt>>(TURN_ATTEMPTS_STORE)
        .await?
        .search(|a| a.request_id == call.request_id)
        .await?;
    ensure!(
        matches!(index_attempt_states(attempts, &HashSet::new()).remove(&call.request_id),
        Some(TurnRequestState::Interrupted { attempt_id }) if attempt_id == call.attempt_id),
        "the original attempt is no longer pending"
    );
    let mut records: Vec<_> = txn
        .get_store::<Table<TurnTranscriptRecord>>(TURN_TRANSCRIPT_STORE)
        .await?
        .search(|record| record.attempt_id == call.attempt_id)
        .await?
        .into_iter()
        .map(|(_, record)| record)
        .collect();
    records.sort_by_key(|r| r.sequence);
    ensure!(
        records.iter().all(|r| r
            .identity
            .as_ref()
            .is_some_and(|i| i.agent == call.agent && i.execution_id == call.execution_id)),
        "fixed wait execution branch changed"
    );
    Ok(records)
}

fn plan_prefix(
    request: &Request,
    records: &[TurnTranscriptRecord],
) -> Result<(RuntimeResume, u64, TurnCallIdentity)> {
    let call = &request.call;
    let (runtime, sequence) = plan_exact_wait(
        ExactWait {
            request_id: &call.request_id,
            attempt_id: &call.attempt_id,
            model_sequence: call.model_sequence,
            call_index: call.call_index,
            call_id: &call.call_id,
            tool: &request.binding.resource.operation,
            arguments: &request.arguments,
            checkpointed_at: request.issued_at,
            deadline: request.deadline,
            policy_deadline: request.deadline,
            policy_timeout_seconds: MAX_WAIT_SECONDS as u64,
        },
        records,
    )
    .map_err(anyhow::Error::msg)?;
    let identity = records
        .last()
        .and_then(|r| r.identity.clone())
        .context("no pending call identity")?;
    Ok((runtime, sequence, identity))
}

fn digest(records: &[TurnTranscriptRecord]) -> Result<String> {
    Ok(blake3::hash(&serde_json::to_vec(records)?)
        .to_hex()
        .to_string())
}

fn validate_prefix(
    request: &Request,
    records: &[TurnTranscriptRecord],
) -> Result<(RuntimeResume, u64, TurnCallIdentity)> {
    ensure!(
        digest(records)? == request.transcript_digest,
        "checkpointed transcript changed"
    );
    plan_prefix(request, records)
}

async fn validate_pending(txn: &Transaction, request: &Request) -> Result<(u64, TurnCallIdentity)> {
    let records = pending_records(txn, &request.call).await?;
    let (_, sequence, identity) = validate_prefix(request, &records)?;
    Ok((sequence, identity))
}

#[cfg(test)]
mod tests;
