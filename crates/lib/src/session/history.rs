//! Read-only history at one accepted main frontier. This is the format boundary.
use super::conversation::{self, CallId, CallInput, ConversationInspection, RepresentationId};
use super::{
    EntryType, META_STORE, SESSION_COMMAND_RESULTS_STORE, SESSION_COMMANDS_STORE, Session,
    SessionCommand, SessionCommandOutcome, SessionCommandRequest, SessionCommandResult,
    SessionEntry, TURN_ATTEMPTS_STORE, TURN_TRANSCRIPT_STORE, TurnRequestId, TurnRequestState,
    TurnTranscriptRecord, index_attempt_states, is_turn_request, read_turn_baseline_from,
};
use crate::config::ReasoningControl;
use crate::extension::durable_context::{self, CommittedContribution};
#[cfg(all(test, unix))]
use anyhow::Context;
use conversation::paths::{
    ConversationPath, ConversationPathHistory, ConversationPathId, ConversationPoint, Paths,
};
use eidetica::backend::Reachability;
use eidetica::store::{DocStore, Table};
use eidetica::{Database, Snapshot, Transaction, entry::ID};
use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
};
use tokio::sync::OnceCell;
use tracing::warn;

mod preflight;

/// A Session history read using the caller's database handle (and therefore
/// its native read scope). Never hands out a transaction or installs a writer.
pub struct HistoryRead<'a> {
    database: &'a Database,
    snapshot: Snapshot,
    txn: Transaction,
    format: Format,
    paths: Box<OnceCell<Option<Paths>>>,
}

pub(crate) struct FoldedMessage {
    pub bytes: String,
    pub tools: Vec<String>,
}

enum Format {
    Legacy,
    ConversationV1(Box<OnceCell<conversation::ConversationRead>>),
}

/// Defaults for the next ordinary answer, not an accepted input or a claim
/// about executor availability.
#[derive(Debug, PartialEq, Eq)]
pub struct PinnedDefaults {
    pub binding: crate::inference::ComposerBinding,
    pub frontier: Snapshot,
    pub profile: crate::inference::AgentInference,
    pub intent: DefaultIntent,
}

/// Display, next-answer defaults, and historical answering transport at the
/// same verified Session cut. Rows retain native identity and reply cues.
#[derive(Debug)]
pub struct PinnedClientSnapshot {
    pub rows: Vec<DisplayRow>,
    pub defaults: PinnedDefaults,
    /// Evidence for the last visible publication by the addressed Agent in
    /// transcript order, not the last call or most recent provider response.
    pub published_send: Option<PublishedSend>,
}

/// Signed observation of the transport that produced a displayed answer.
/// `None` reasoning records wire omission, not the current default or zero
/// provider reasoning. Provider-reported model is separate from the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedSend {
    pub answer: RepresentationId,
    pub agent: ID,
    pub accepted_pin: ID,
    pub call: CallId,
    /// Sparse request from the signed input, only for its addressed call.
    pub one_call: Option<crate::inference::AnswerRequest>,
    pub attempt: String,
    pub ordinal: u8,
    pub candidate: String,
    pub requested_model: String,
    pub reasoning: Option<ReasoningControl>,
    pub provider_model: Option<String>,
}

/// Divergent signed heads have no implicit winner.
#[derive(Debug, PartialEq, Eq)]
pub enum DefaultIntent {
    Agreed(conversation::intent::Value),
    Divergent(std::collections::BTreeMap<ID, conversation::intent::Value>),
}

/// Origin of a context row. A virtual summary refers to the compact command
/// result, not an invented entry row or an equal-looking historical message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HistoryOrigin {
    Entry(TurnRequestId),
    CompactCommand(String),
}

/// A native transcript row and its immutable table key. Member coordinates
/// (model sequence, call index, steering input IDs, etc.) remain in the record.
#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptRow {
    // Only ad hoc, non-persisted inputs to ContextBuilder lack a native key.
    pub id: Option<String>,
    pub record: TurnTranscriptRecord,
}

/// A timeline row and the selected attempt's native records, in sequence order.
#[derive(Clone, Debug)]
pub struct ContextGroup {
    pub origin: Option<HistoryOrigin>,
    pub entry: SessionEntry,
    pub protected: bool,
    pub transcript: Vec<TranscriptRow>,
}

impl ContextGroup {
    pub fn entry_id(&self) -> Option<&TurnRequestId> {
        match &self.origin {
            Some(HistoryOrigin::Entry(id)) => Some(id),
            _ => None,
        }
    }
}

/// One context selection unit. Each timeline uses this same ordered list;
/// a native v1 call and its results occupy one indivisible unit.
#[derive(Clone, Debug)]
pub struct HistoryGroup {
    pub(crate) body: HistoryBody,
    pub(crate) representation: Option<RepresentationId>,
}

#[derive(Clone, Debug)]
pub(crate) enum HistoryBody {
    Entry(Box<ContextGroup>),
    Recorded {
        kind: EntryType,
        messages: Vec<(crate::runtime::RuntimeMessage, RepresentationId)>,
    },
}

impl HistoryGroup {
    pub(crate) fn legacy(group: ContextGroup) -> Self {
        Self {
            body: HistoryBody::Entry(Box::new(group)),
            representation: None,
        }
    }

    pub fn entry_group(&self) -> Option<&ContextGroup> {
        match &self.body {
            HistoryBody::Entry(group) => Some(group),
            HistoryBody::Recorded { .. } => None,
        }
    }

    pub fn entry_id(&self) -> Option<&TurnRequestId> {
        self.entry_group()?.entry_id()
    }

    /// The Store representation for this timeline group's first member.
    pub fn representation_id(&self) -> Option<&RepresentationId> {
        self.representation.as_ref()
    }

    pub(crate) fn kind(&self) -> Option<&EntryType> {
        match &self.body {
            HistoryBody::Entry(group) if crate::context::is_context_entry(&group.entry) => {
                Some(&group.entry.entry_type)
            }
            HistoryBody::Entry(_) => None,
            HistoryBody::Recorded { kind, .. } => Some(kind),
        }
    }

    pub(crate) fn date(&self) -> Option<chrono::NaiveDate> {
        self.entry_group()
            .map(|group| group.entry.timestamp.date_naive())
    }

    pub(crate) fn positional_summary(&self) -> bool {
        self.representation.is_none() && self.kind() == Some(&EntryType::Summary)
    }
}

/// Selected history and committed contributions, not a store or execution grant.
#[derive(Clone, Debug)]
pub struct SessionContextView {
    pub groups: Vec<HistoryGroup>,
    pub contributions: Vec<CommittedContribution>,
    // Needs to survive a v1 view with no visible groups (e.g. replaced all rows).
    pub(crate) read_only: bool,
    pub(crate) receipts: Vec<String>,
    #[cfg(test)]
    pub(crate) read_volume: serde_json::Value,
}

impl SessionContextView {
    /// Rows with native legacy entry metadata. Use groups for complete context.
    pub fn entries(&self) -> impl DoubleEndedIterator<Item = &SessionEntry> + '_ {
        self.groups
            .iter()
            .filter_map(|group| Some(&group.entry_group()?.entry))
    }

    pub(super) fn into_flat(
        self,
    ) -> anyhow::Result<(Vec<SessionEntry>, Vec<Vec<TurnTranscriptRecord>>)> {
        anyhow::ensure!(
            !self.read_only,
            "legacy flat transcript cannot represent v1 history"
        );
        Ok(self
            .groups
            .into_iter()
            .filter_map(|group| match group.body {
                HistoryBody::Entry(group) => Some((
                    group.entry,
                    group.transcript.into_iter().map(|row| row.record).collect(),
                )),
                _ => None,
            })
            .unzip())
    }
}

#[derive(Debug, PartialEq)]
pub struct DisplayRow {
    pub sender: String,
    pub content: String,
    pub kind: EntryType,
    /// Native ConversationStore identity; legacy display rows have none.
    pub representation_id: Option<RepresentationId>,
    /// Short preview of the user input this assistant reply actually answered,
    /// bound to the validated turn receipt. Present only when positional reading alone
    /// could mislead: another visible user input sits between that input and
    /// the reply. Legacy rows and unambiguous replies carry `None`.
    pub reply_to: Option<String>,
}

impl From<SessionEntry> for DisplayRow {
    fn from(entry: SessionEntry) -> Self {
        Self {
            sender: entry.sender,
            content: entry.content,
            kind: entry.entry_type,
            representation_id: None,
            reply_to: None,
        }
    }
}

pub(super) fn require_legacy_format(has_traces: bool) -> anyhow::Result<()> {
    anyhow::ensure!(
        !has_traces,
        "v1 conversation is read-only; this path requires legacy session history"
    );
    Ok(())
}

impl Session {
    /// Legacy runtime/ingress gate during the reader-first rollout.
    pub(crate) async fn require_legacy_history(database: &Database) -> anyhow::Result<()> {
        Self::history(database).await?.require_legacy()
    }

    pub(super) async fn legacy_history_transaction(
        database: &Database,
    ) -> anyhow::Result<Transaction> {
        // Use the ordinary writer frontier (with normal signer/verification
        // behavior), and check exactly the parents to which this write binds.
        let snapshot = database.snapshot().await?;
        let read = HistoryRead::open(database, snapshot).await?;
        read.require_legacy()?;
        Ok(read.txn)
    }

    /// Frontier for tools that address dated `entries` by native row ID. Bind
    /// format selection and subsequent key reads to the same verified history.
    pub(crate) async fn legacy_entry_snapshot(database: &Database) -> anyhow::Result<Snapshot> {
        let history = Self::history(database).await?;
        history.require_legacy()?;
        Ok(history.snapshot)
    }

    /// Open the current accepted history on the caller's database handle.
    pub async fn history(database: &Database) -> anyhow::Result<HistoryRead<'_>> {
        let snapshot = accepted_frontier(database).await?;
        HistoryRead::open(database, snapshot).await
    }

    /// Open exactly this frontier of the authorized database. A missing,
    /// foreign, or unverified frontier is an error, never a moving fallback.
    pub async fn history_at<'a>(
        database: &'a Database,
        snapshot: &Snapshot,
    ) -> anyhow::Result<HistoryRead<'a>> {
        Self::require_accepted_history_frontier(database, snapshot).await?;
        HistoryRead::open(database, snapshot.clone()).await
    }

    pub(crate) async fn require_accepted_history_frontier(
        database: &Database,
        snapshot: &Snapshot,
    ) -> anyhow::Result<()> {
        let accepted = accepted_frontier(database).await?;
        if snapshot != &accepted {
            let reachable = if let Some(engine) = database.backend()?.local_engine() {
                engine
                    .check_targets_reachable_from(
                        database.root_id(),
                        accepted.tips(),
                        snapshot.tips(),
                    )
                    .await?
                    == Reachability::Reachable
            } else {
                remote_reaches(database, &accepted, snapshot).await?
            };
            anyhow::ensure!(
                reachable,
                "history frontier is not in the accepted session history"
            );
        }
        Ok(())
    }
}

pub(super) async fn accepted_frontier(database: &Database) -> anyhow::Result<Snapshot> {
    if let Some(engine) = database.backend()?.local_engine() {
        // Don't invoke the opportunistic verification in Database::snapshot
        // on a local read, or honor a diagnostic allow_unverified flag.
        Ok(engine.verified_snapshot(database.root_id()).await?)
    } else {
        // The ordinary service handle checks the caller's per-DB key.
        Ok(database.snapshot().await?)
    }
}

// A remote diagnostics handle may return unverified tips from snapshot().
async fn verified_remote_frontier(database: &Database) -> anyhow::Result<Snapshot> {
    let verified = database
        .transaction_context(&[], eidetica::service::protocol::ReadScope::Verified)
        .await?;
    Ok(Snapshot::from(
        verified
            .main_parents
            .into_iter()
            .map(|(id, _)| id)
            .collect::<Vec<_>>(),
    ))
}

// The backend reachability primitive is local-only. Walk the accepted prefix
// with the per-database client identity, not the connection's login identity.
async fn remote_reaches(
    database: &Database,
    accepted: &Snapshot,
    selected: &Snapshot,
) -> anyhow::Result<bool> {
    let mut remaining: HashSet<_> = selected.tips().iter().cloned().collect();
    let mut floor = u64::MAX;
    for id in &remaining {
        floor = floor.min(database.get_entry(id).await?.height());
    }
    let mut pending = accepted.tips().to_vec();
    let mut seen = HashSet::new();
    while let Some(id) = pending.pop() {
        remaining.remove(&id);
        if remaining.is_empty() {
            return Ok(true);
        }
        if seen.insert(id.clone()) {
            let entry = database.get_entry(id).await?;
            if entry.height() > floor {
                pending.extend(entry.parents()?);
            }
        }
    }
    Ok(remaining.is_empty())
}

impl HistoryRead<'_> {
    async fn open(database: &Database, snapshot: Snapshot) -> anyhow::Result<HistoryRead<'_>> {
        let txn = database.new_transaction_at(&snapshot).await?;
        let format = if conversation::contract::has_traces(database, &snapshot, &txn).await? {
            Format::ConversationV1(Box::default())
        } else {
            Format::Legacy
        };
        Ok(HistoryRead {
            database,
            snapshot,
            txn,
            format,
            paths: Box::default(),
        })
    }

    async fn conversation(&self) -> anyhow::Result<Option<&conversation::ConversationRead>> {
        match &self.format {
            Format::Legacy => Ok(None),
            Format::ConversationV1(read) => Ok(Some(
                read.get_or_try_init(|| async {
                    conversation::open(self.database, &self.snapshot, &self.txn).await
                })
                .await?,
            )),
        }
    }

    #[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
    pub(super) async fn fixture_read(&self) -> anyhow::Result<conversation::ConversationRead> {
        Box::pin(conversation::open_fixture(
            self.database,
            &self.snapshot,
            &self.txn,
        ))
        .await
    }

    async fn paths(&self) -> anyhow::Result<Option<&Paths>> {
        if matches!(self.format, Format::Legacy) {
            return Ok(None);
        }
        self.require_verified_read().await?;
        Ok(self
            .paths
            .get_or_try_init(|| Paths::open(self.database, &self.snapshot, &self.txn))
            .await?
            .as_ref())
    }

    async fn require_verified_read(&self) -> anyhow::Result<()> {
        // The service checks current membership on each remote read. The
        // local backend does not, and a cached frontier is not a read grant.
        if self.database.backend()?.local_engine().is_some() {
            // As for AgentDb::read_config_bound, current_permission may
            // verify pending writes. Check the selected cut first.
            Session::require_accepted_history_frontier(self.database, &self.snapshot).await?;
            self.database.current_permission().await?;
        } else {
            // A diagnostics handle may have selected an unverified snapshot.
            // Check the verified frontier with this same per-DB identity.
            let verified = verified_remote_frontier(self.database).await?;
            anyhow::ensure!(
                self.snapshot == verified
                    || remote_reaches(self.database, &verified, &self.snapshot).await?,
                "snapshot is not in the verified Session history"
            );
        }
        Ok(())
    }

    /// Check whether the verified read uses the opt-in path format. An invalid
    /// path Session is an error, not a legacy Session.
    pub async fn has_conversation_paths(&self) -> anyhow::Result<bool> {
        Ok(self.paths().await?.is_some())
    }

    /// Recognize a signed v2 descriptor for observation routing only. A
    /// recognized but invalid v2 conversation must fail in the v2 reader.
    pub async fn has_pinned_client_descriptor(&self) -> anyhow::Result<bool> {
        if matches!(self.format, Format::Legacy)
            || !conversation::contract::has_alias_descriptor(self.database, &self.snapshot).await?
        {
            return Ok(false);
        }
        self.require_verified_read().await?;
        Ok(true)
    }

    async fn open_pinned_client(&self) -> anyhow::Result<conversation::PinnedRead> {
        self.require_verified_read().await?;
        Box::pin(conversation::pinned_at(
            self.database,
            &self.snapshot,
            &self.txn,
        ))
        .await
    }

    /// Enumerate the opt-in Stores and their latest successful replies. A
    /// linear Session has no path Stores; an invalid one cannot look empty.
    pub async fn conversation_paths(&self) -> anyhow::Result<Vec<ConversationPath>> {
        let Some(paths) = self.paths().await? else {
            return Ok(Vec::new());
        };
        Ok(paths.list(self.database, &self.snapshot).await?)
    }

    /// Read a selected Store through this handle's accepted frontier. Neither
    /// the cursor nor the authority of the parent writer is used for the read.
    pub async fn conversation_path(
        &self,
        path: &ConversationPathId,
    ) -> anyhow::Result<ConversationPathHistory> {
        let paths = self
            .paths()
            .await?
            .ok_or_else(|| anyhow::anyhow!("Session has no conversation paths"))?;
        Ok(paths
            .resolve(self.database, &self.snapshot, path, None)
            .await?)
    }

    /// Resolve exactly a successful settlement exposed by a path read, not
    /// an arbitrary snapshot, an equal-looking reply, or a moving tip.
    pub async fn conversation_path_at(
        &self,
        point: &ConversationPoint,
    ) -> anyhow::Result<ConversationPathHistory> {
        let paths = self
            .paths()
            .await?
            .ok_or_else(|| anyhow::anyhow!("Session has no conversation paths"))?;
        Ok(paths
            .resolve(self.database, &self.snapshot, &point.path, Some(point))
            .await?)
    }

    /// Refuse nonlegacy format traces at this read's selected frontier,
    /// even if the conversation descriptor is missing or unsupported.
    pub fn require_legacy(&self) -> anyhow::Result<()> {
        require_legacy_format(matches!(self.format, Format::ConversationV1(_)))
    }

    /// Load the migration inputs from the same view used to check the format.
    /// Regular metadata readers don't consume the retained PR-only pins.
    #[cfg(test)]
    pub(crate) async fn legacy_import_metadata(
        &self,
    ) -> anyhow::Result<(
        super::SessionMeta,
        std::collections::BTreeMap<String, Option<crate::config::ReasoningEffort>>,
    )> {
        self.require_legacy()?;
        let doc = self
            .txn
            .get_store::<DocStore>(META_STORE)
            .await?
            .get_all()
            .await?;
        // Inspect raw JSON before the ordinary reader can collapse duplicate keys.
        for key in ["agents", "agent_models"] {
            if let Some(raw) = super::meta_text(&doc, key)? {
                let _: serde_json::Value = conversation::atom::decode(&raw)?;
            }
        }
        let reasoning = super::meta_text(&doc, "reasoning_overrides")?
            .map(|raw| conversation::atom::decode(&raw))
            .transpose()?
            .unwrap_or_default();
        Ok((super::try_read_meta_from_doc(&doc)?, reasoning))
    }

    /// Inspect original signed Store atoms, including invalid deltas. No
    /// effective winner, fallback, write, or execution is implied.
    pub async fn inspect_conversation(&self) -> anyhow::Result<Option<&ConversationInspection>> {
        Ok(self.conversation().await?.map(|read| read.inspection()))
    }

    /// This Agent's unique Session binding at this read's accepted tips.
    /// The reference identifies config data, not the authority to act as the Agent.
    pub async fn agent_pin(&self, agent: &ID) -> anyhow::Result<Option<(&ID, &super::RecordRef)>> {
        Ok(match self.conversation().await? {
            Some(read) => read.agent_pin(&agent.to_string())?,
            None => None,
        })
    }

    /// The original pin selected by a signed input Entry, even after an update.
    pub async fn accepted_agent_pin(
        &self,
        input: &ID,
    ) -> anyhow::Result<Option<(&ID, &super::RecordRef)>> {
        Ok(match self.conversation().await? {
            Some(read) => read.accepted_agent_pin(input)?,
            None => None,
        })
    }

    /// Project settings at this verified Session cut using the addressed
    /// Agent handle. Only a legacy cut has no projection; a blocked pinned
    /// read must not start a draft using legacy model fields.
    pub async fn pinned_defaults(
        &self,
        agent: &crate::agent_db::AgentDb,
    ) -> anyhow::Result<Option<PinnedDefaults>> {
        Ok(Box::pin(self.pinned_projection(agent, false))
            .await?
            .map(|snapshot| snapshot.defaults))
    }

    /// Read validated display rows and defaults for the addressed Agent. Only
    /// legacy history returns `None`; an unsupported or invalid cut fails.
    /// No ordinary history or execution path is enabled by this read.
    pub async fn pinned_client_snapshot(
        &self,
        agent: &crate::agent_db::AgentDb,
    ) -> anyhow::Result<Option<PinnedClientSnapshot>> {
        Box::pin(self.pinned_projection(agent, true)).await
    }

    /// Like `pinned_client_snapshot`, resolving the observed Agent root before
    /// opening its database. An explicit host must have a signed pin at this
    /// cut; without one only a sole pinned root is unambiguous. The opener is
    /// responsible for returning a handle with that root and its own read key.
    pub async fn pinned_client_snapshot_with<F>(
        &self,
        host: Option<&str>,
        open: impl FnOnce(ID) -> F,
    ) -> anyhow::Result<PinnedClientSnapshot>
    where
        F: Future<Output = anyhow::Result<crate::agent_db::AgentDb>>,
    {
        let read = Box::pin(self.open_pinned_client()).await?;
        let target = read.target(host)?;
        let agent = open(target.clone()).await?;
        anyhow::ensure!(agent.id() == target, "Agent opener returned the wrong root");
        let snapshot = Box::pin(self.project_pinned(&read, &agent, true)).await?;
        // Resolving a separate database can take time; don't publish a cut
        // that lost its verified read scope across that read.
        self.require_verified_read().await?;
        Ok(snapshot)
    }

    async fn pinned_projection(
        &self,
        agent: &crate::agent_db::AgentDb,
        include_display: bool,
    ) -> anyhow::Result<Option<PinnedClientSnapshot>> {
        if matches!(self.format, Format::Legacy) {
            self.require_verified_read().await?;
            return Ok(None);
        }
        let read = Box::pin(self.open_pinned_client()).await?;
        Ok(Some(
            Box::pin(self.project_pinned(&read, agent, include_display)).await?,
        ))
    }

    async fn project_pinned(
        &self,
        read: &conversation::PinnedRead,
        agent: &crate::agent_db::AgentDb,
        include_display: bool,
    ) -> anyhow::Result<PinnedClientSnapshot> {
        use anyhow::Context;
        use conversation::ConversationError;

        let root = agent.id();
        let (pin, reference) = read.pin(&root)?;
        let heads = read.heads(self.database, &self.snapshot, &root).await?;
        let (rows, published_send) = if include_display {
            read.display(&root)?
        } else {
            (Vec::new(), None)
        };
        let profile = agent
            .read_config_ref(reference)
            .await?
            .inference
            .context("missing pinned profile")?;
        for value in heads.alternatives().values() {
            value.validate_selection(&profile, None)?;
        }
        let binding = crate::inference::ComposerBinding {
            session: self.database.root_id().clone(),
            agent: root,
            pin: pin.clone(),
            intent_heads: heads.alternatives().keys().cloned().collect(),
        };
        let intent = match heads.agreed() {
            Ok(value) => DefaultIntent::Agreed(value),
            Err(ConversationError::IdentityConflict(_)) => {
                DefaultIntent::Divergent(heads.into_alternatives())
            }
            Err(error) => return Err(error.into()),
        };
        Ok(PinnedClientSnapshot {
            rows,
            published_send,
            defaults: PinnedDefaults {
                binding,
                frontier: self.snapshot.clone(),
                profile,
                intent,
            },
        })
    }

    /// Core fixtures also inspect v1 and deliberately incompatible histories.
    #[cfg(test)]
    pub(super) async fn accepted_selection(
        &self,
        input: &ID,
        agent: &crate::agent_db::AgentDb,
        call: &CallId,
    ) -> anyhow::Result<(
        crate::agent_db::AgentDbConfig,
        conversation::intent::Value,
        Option<conversation::intent::Request>,
    )> {
        let read = Box::pin(self.fixture_read()).await?;
        let choice = read.accepted_choice(input, call)?;
        let at = Snapshot::from([input.clone()]);
        let defaults = Box::pin(conversation::intent::read_at(
            self.database,
            &at,
            &agent.id(),
        ))
        .await?
        .agreed()?;
        preflight::resolve(agent, choice, defaults, call).await
    }

    /// Obtain an immutable preparation at this frontier. The Store validates
    /// its selection against the original observed snapshot, not this head.
    pub async fn recorded_call(
        &self,
        call: &CallId,
        attempt: &str,
    ) -> anyhow::Result<Option<&CallInput>> {
        Ok(match self.conversation().await? {
            Some(read) => read.recorded_call(call, attempt)?,
            None => None,
        })
    }

    #[cfg(all(test, unix))]
    pub(super) async fn recorded_transport(
        &self,
        call: &CallId,
        attempt: &str,
        ordinal: u8,
    ) -> anyhow::Result<Option<&CallInput>> {
        self.conversation()
            .await?
            .context("missing conversation")?
            .recorded_transport(call, attempt, ordinal)
    }

    #[cfg(all(test, unix))]
    pub(super) async fn transport_observation(
        &self,
        call: &CallId,
        attempt: &str,
        ordinal: u8,
    ) -> anyhow::Result<Option<&super::usage::CallObservation>> {
        self.conversation()
            .await?
            .context("missing conversation")?
            .transport_observation(call, attempt, ordinal)
    }

    #[cfg(all(test, unix))]
    pub(super) async fn response_transport(
        &self,
        fact: &conversation::FactId,
    ) -> anyhow::Result<Option<(&CallId, &str, u8)>> {
        self.conversation()
            .await?
            .context("missing conversation")?
            .response_transport(fact)
    }

    /// Read a pinned execution by its signed outcome Entry ID.
    pub async fn recorded_call_entry(&self, entry: &ID) -> anyhow::Result<Option<&CallInput>> {
        Ok(match self.conversation().await? {
            Some(read) => read.recorded_call_entry(entry)?,
            None => None,
        })
    }

    pub(super) async fn conversation_accounting(
        &self,
    ) -> anyhow::Result<Vec<super::usage::CallEvidence>> {
        Ok(match self.conversation().await? {
            Some(read) => read.accounting()?,
            None => Vec::new(),
        })
    }

    pub(super) async fn usage_entries(&self) -> anyhow::Result<Vec<SessionEntry>> {
        let rows = match self.conversation().await? {
            Some(read) => {
                let legacy = self
                    .database
                    .new_transaction_at(read.legacy_frontier()?)
                    .await?;
                entry_rows(&legacy, "entries").await?
            }
            None => self.entries().await?,
        };
        Ok(rows.into_iter().map(|(_, entry)| entry).collect())
    }

    pub(crate) async fn display_rows(&self) -> anyhow::Result<Vec<DisplayRow>> {
        Ok(match self.conversation().await? {
            Some(read) => read.display_rows()?,
            None => self
                .entries()
                .await?
                .into_iter()
                .map(|(_, row)| row.into())
                .collect(),
        })
    }

    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    /// Dated legacy rows, before compaction. This API also feeds old transport
    /// delivery/queue readers and must not pass v1 projections as raw rows.
    pub async fn entries(&self) -> anyhow::Result<Vec<(TurnRequestId, SessionEntry)>> {
        self.require_legacy()?;
        entry_rows(&self.txn, "entries").await
    }

    /// Hydrate a linear Session from this same accepted read. Path-format
    /// history cannot enter the flat composer through this constructor.
    pub async fn linear_session(
        &self,
        conversation_id: crate::types::ConversationId,
    ) -> anyhow::Result<Session> {
        let (entry_ids, entries) = self.entries().await?.into_iter().unzip();
        Ok(Session {
            conversation_id,
            database: self.database.clone(),
            signing_key: None,
            entries,
            entry_ids,
            store_name: "entries".into(),
        })
    }

    pub async fn context(&self) -> anyhow::Result<SessionContextView> {
        match self.conversation().await? {
            Some(read) => Ok(read.context()?),
            None => self.context_for(None, &|_| true).await,
        }
    }

    pub(crate) async fn folded_message(
        &self,
        reference: &str,
    ) -> anyhow::Result<Option<FoldedMessage>> {
        Ok(match self.conversation().await? {
            Some(read) => read.folded_message(&self.database.root_id().to_string(), reference)?,
            None => None,
        })
    }

    pub async fn turn_context(
        &self,
        current: &TurnRequestId,
        is_agent: impl Fn(&str) -> bool + Sync,
    ) -> anyhow::Result<SessionContextView> {
        self.require_legacy()?;
        self.context_for(Some(current), &is_agent).await
    }

    pub(super) async fn context_entries(&self) -> anyhow::Result<Vec<SessionEntry>> {
        self.require_legacy()?;
        Ok(self
            .compacted_groups(self.entries().await?, &|_, _| false)
            .await?
            .into_iter()
            .map(|group| group.entry)
            .collect())
    }

    /// Preserve the existing compact-command coverage and positional Summary
    /// order. Rows rescued from before a positional Summary follow it; other
    /// rows stay available to custom strategies exactly as before.
    async fn compacted_groups(
        &self,
        entries: Vec<(TurnRequestId, SessionEntry)>,
        pending: &(dyn Fn(&TurnRequestId, &SessionEntry) -> bool + Sync),
    ) -> anyhow::Result<Vec<ContextGroup>> {
        let results = self
            .txn
            .get_store::<Table<SessionCommandResult>>(SESSION_COMMAND_RESULTS_STORE)
            .await?
            .search(|result| matches!(result.outcome, SessionCommandOutcome::Compact { .. }))
            .await?;
        let commands = self
            .txn
            .get_store::<Table<SessionCommandRequest>>(SESSION_COMMANDS_STORE)
            .await?;
        let mut candidates = Vec::new();
        for (id, result) in results {
            let SessionCommandOutcome::Compact { summary } = result.outcome else {
                continue;
            };
            let request = commands.get(&id).await?;
            let SessionCommand::Compact { source_snapshot } = request.command else {
                continue;
            };
            candidates.push((id, result.completed_at, source_snapshot, summary));
        }
        let db = self.database;
        let mut groups = Vec::new();
        let mut covered_ids = HashSet::new();
        if let Some(mut selected) = candidates.pop() {
            for candidate in candidates {
                let selected_to_candidate = db.ids_added(&selected.2, &candidate.2).await?;
                let candidate_to_selected = db.ids_added(&candidate.2, &selected.2).await?;
                let candidate_covers_more =
                    !selected_to_candidate.is_empty() && candidate_to_selected.is_empty();
                let incomparable_or_equal =
                    selected_to_candidate.is_empty() == candidate_to_selected.is_empty();
                if candidate_covers_more
                    || (incomparable_or_equal
                        && (candidate.1, &candidate.0) > (selected.1, &selected.0))
                {
                    selected = candidate;
                }
            }
            covered_ids.extend(
                Session::history_at(db, &selected.2)
                    .await?
                    .entries()
                    .await?
                    .into_iter()
                    .map(|(id, _)| id),
            );
            groups.push(ContextGroup {
                origin: Some(HistoryOrigin::CompactCommand(selected.0)),
                entry: SessionEntry {
                    sender: "system".into(),
                    content: selected.3,
                    timestamp: selected.1,
                    entry_type: EntryType::Summary,
                    metadata: None,
                    routing: None,
                },
                protected: false,
                transcript: Vec::new(),
            });
        }
        groups.extend(entries.into_iter().filter_map(|(id, entry)| {
            let protected = pending(&id, &entry);
            (!covered_ids.contains(&id) || protected).then_some(ContextGroup {
                origin: Some(HistoryOrigin::Entry(id)),
                entry,
                protected,
                transcript: Vec::new(),
            })
        }));
        if let Some(boundary) = groups
            .iter()
            .rposition(|group| group.entry.entry_type == EntryType::Summary)
        {
            let mut after = groups.split_off(boundary).into_iter();
            let (rescued, hidden): (Vec<_>, Vec<_>) =
                groups.into_iter().partition(|group| group.protected);
            groups = hidden;
            groups.extend(after.next());
            groups.extend(rescued);
            groups.extend(after);
        }
        Ok(groups)
    }

    async fn context_for(
        &self,
        current: Option<&TurnRequestId>,
        is_agent: &(dyn Fn(&str) -> bool + Sync),
    ) -> anyhow::Result<SessionContextView> {
        let (groups, contributions, _volume) = self
            .legacy_context(self.entries().await?, current, is_agent)
            .await?;
        Ok(SessionContextView {
            groups: groups.into_iter().map(HistoryGroup::legacy).collect(),
            contributions,
            read_only: false,
            receipts: Vec::new(),
            #[cfg(test)]
            read_volume: _volume,
        })
    }

    pub(super) async fn legacy_context(
        &self,
        entries: Vec<(TurnRequestId, SessionEntry)>,
        current: Option<&TurnRequestId>,
        is_agent: &(dyn Fn(&str) -> bool + Sync),
    ) -> anyhow::Result<(Vec<ContextGroup>, Vec<CommittedContribution>, ReadVolume)> {
        self.require_legacy()?;
        let attempts = rows(&self.txn, TURN_ATTEMPTS_STORE).await?;
        #[cfg(test)]
        let attempt_volume = (attempts.len(), serde_json::to_vec(&attempts)?.len());
        let states = index_attempt_states(attempts, &HashSet::new());
        let baseline = match current {
            Some(_) => {
                read_turn_baseline_from(&self.txn.get_store::<DocStore>(META_STORE).await?).await?
            }
            None => HashSet::new(),
        };
        // An interrupted request stays compacted until explicitly retried.
        let mut groups = self
            .compacted_groups(entries, &|id, entry| {
                current.is_some_and(|current| {
                    id == current
                        || (is_turn_request(id, entry, &baseline, is_agent)
                            && !states.contains_key(id))
                })
            })
            .await?;
        groups.retain(|group| group.entry.entry_type != EntryType::TurnContext);
        let contributions = durable_context::read_in(self.database, &self.txn).await?;
        let rows = rows(&self.txn, TURN_TRANSCRIPT_STORE).await?;
        #[cfg(test)]
        let read_volume = serde_json::json!({
            "scope": "context_view Table results only; excludes reopen, metadata, command/state lookups and backend physical I/O",
            "entry_rows": groups.len(), "entry_bytes": serde_json::to_vec(&groups.iter().map(|g| (g.entry_id(), &g.entry)).collect::<Vec<_>>())?.len(),
            "attempt_rows": attempt_volume.0, "attempt_bytes": attempt_volume.1,
            "transcript_rows": rows.len(), "transcript_bytes": serde_json::to_vec(&rows)?.len(),
            "contribution_rows": contributions.len(), "contribution_bytes": serde_json::to_vec(&contributions)?.len(),
        });
        let mut records =
            selected_transcripts(rows, &states, |record| Some(record.request_id.clone()));
        for group in &mut groups {
            if let Some(transcript) = group.entry_id().and_then(|id| records.remove(id)) {
                group.transcript = transcript;
            }
        }
        #[cfg(not(test))]
        let read_volume = ();
        Ok((groups, contributions, read_volume))
    }

    /// Retained evidence intentionally bypasses compaction; its scoped caller
    /// still checks current participation and source-tool visibility.
    pub(crate) async fn retained_tool_history(&self) -> anyhow::Result<Vec<Vec<TranscriptRow>>> {
        self.require_legacy()?;
        let states =
            index_attempt_states(rows(&self.txn, TURN_ATTEMPTS_STORE).await?, &HashSet::new());
        let entries: HashSet<_> = self
            .entries()
            .await?
            .into_iter()
            .filter(|(_, entry)| {
                matches!(entry.entry_type, EntryType::Message | EntryType::Directive)
            })
            .map(|(id, _)| id)
            .collect();
        // Preserve the audit reader's attempt grouping: inconsistent records
        // claiming one attempt across requests must not replay independently.
        Ok(selected_transcripts(
            rows(&self.txn, TURN_TRANSCRIPT_STORE).await?,
            &states,
            |record| {
                entries
                    .contains(&record.request_id)
                    .then(|| record.attempt_id.clone())
            },
        )
        .into_values()
        .collect())
    }
}

#[cfg(test)]
type ReadVolume = serde_json::Value;
#[cfg(not(test))]
type ReadVolume = ();

fn selected_transcripts<K: Eq + Hash>(
    rows: Vec<(String, TurnTranscriptRecord)>,
    states: &HashMap<TurnRequestId, TurnRequestState>,
    key: impl Fn(&TurnTranscriptRecord) -> Option<K>,
) -> HashMap<K, Vec<TranscriptRow>> {
    let mut groups: HashMap<_, Vec<_>> = HashMap::new();
    for (id, record) in rows {
        if matches!(states.get(&record.request_id), Some(TurnRequestState::Completed { attempt_id }) if attempt_id == &record.attempt_id)
            && let Some(key) = key(&record)
        {
            groups.entry(key).or_default().push(TranscriptRow {
                id: Some(id),
                record,
            });
        }
    }
    for group in groups.values_mut() {
        group.sort_by(|a, b| {
            a.record
                .sequence
                .cmp(&b.record.sequence)
                .then_with(|| a.id.cmp(&b.id))
        });
    }
    groups
}

async fn rows<T>(txn: &Transaction, store: &str) -> anyhow::Result<Vec<(String, T)>>
where
    T: serde::Serialize + serde::de::DeserializeOwned + Clone + Send + Sync,
{
    Ok(txn
        .get_store::<Table<T>>(store)
        .await?
        .search(|_| true)
        .await?)
}

pub(super) async fn entry_rows(
    txn: &Transaction,
    store_name: &str,
) -> anyhow::Result<Vec<(TurnRequestId, SessionEntry)>> {
    let mut rows = rows::<SessionEntry>(txn, store_name).await?;
    rows.sort_by(|(left_id, left), (right_id, right)| {
        legacy_order_key(left_id, left).cmp(&legacy_order_key(right_id, right))
    });
    Ok(rows
        .into_iter()
        .map(|(id, entry)| {
            match &entry.entry_type {
                EntryType::Unknown { kind, .. } => {
                    warn!(entry_id = %id, kind = %crate::util::truncate_chars(kind, 80),
                    "Ignoring unknown session entry kind")
                }
                EntryType::BridgeEvent if entry.bridge_role().is_none() => {
                    let detail = entry.bridge_event().map(|event| {
                        format!(
                            "version={} role={}",
                            event.version,
                            crate::util::truncate_chars(&event.role, 80)
                        )
                    });
                    warn!(entry_id = %id, detail = ?detail, "Ignoring unsupported bridge event");
                }
                _ => {}
            }
            (TurnRequestId::parse(id), entry)
        })
        .collect())
}

/// Display order for dated history. Table order is not conversation order.
pub(crate) fn legacy_order_key<'a>(
    id: &'a str,
    entry: &SessionEntry,
) -> (chrono::DateTime<chrono::Utc>, &'a str) {
    (entry.timestamp, id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ConversationId;
    use eidetica::backend::VerificationStatus;

    #[tokio::test]
    async fn history_refuses_unverified_and_foreign_frontiers() {
        let (instance, mut user, db) = super::super::test_helpers::test_session_db().await;
        let accepted = db.snapshot().await.unwrap();
        let mut session = Session::try_new(ConversationId("reader".into()), db.clone())
            .await
            .unwrap();
        session
            .add_entry(SessionEntry {
                sender: "user".into(),
                content: "not in the accepted prefix".into(),
                timestamp: chrono::Utc::now(),
                entry_type: EntryType::Message,
                routing: None,
                metadata: None,
            })
            .await
            .unwrap();
        let rejected = db.snapshot().await.unwrap();
        let tip = &rejected.tips()[0];
        instance
            .demote_to_unverified(db.root_id(), tip)
            .await
            .unwrap();
        let diagnostic = db.clone().allow_unverified();
        assert!(Session::history_at(&diagnostic, &rejected).await.is_err());
        let reader = Session::history(&diagnostic).await.unwrap();
        assert_eq!(reader.snapshot(), &accepted);
        assert!(reader.entries().await.unwrap().is_empty());
        assert_eq!(
            instance
                .backend()
                .local_engine()
                .unwrap()
                .get_verification_status(tip)
                .await
                .unwrap(),
            VerificationStatus::Unverified
        );

        let key = user.get_default_key().unwrap();
        let other = user
            .create_database(eidetica::crdt::Doc::new(), &key)
            .await
            .unwrap();
        assert!(
            Session::history_at(&db, &other.snapshot().await.unwrap())
                .await
                .is_err()
        );
    }
}
