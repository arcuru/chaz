//! Inert, idempotent preparation of a scheduled input in its target Session.
//!
//! The Ack is a real request identity, not a runnable message, a turn request
//! or a Started attempt, so ordinary selection and `/retry` never see it. It
//! and its private reference commit together. Nothing here grants target or
//! execution authority, and no private prompt is written.
use super::*;
use crate::schedule_state::ScheduleReference;

const INPUTS: &str = "scheduled_inputs";
const BINDINGS: &str = "scheduled_input_bindings";
const ATTEMPT_INPUTS: &str = "scheduled_attempt_inputs";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleInputAnchor {
    pub version: u32,
    pub reference: ScheduleReference,
    pub session_db_id: String,
    pub request_id: TurnRequestId,
    pub prepared_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScheduledBinding {
    pub reference: ScheduleReference,
    pub attempt_id: String,
    pub request_id: TurnRequestId,
    pub state: ScheduledInputState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ScheduledInputState {
    Bound,
    Dispatching(u64),
    Included(u64),
}

fn request_id(reference: &ScheduleReference) -> TurnRequestId {
    TurnRequestId::parse(format!(
        "scheduled:{}",
        blake3::hash(reference.delivery_id.as_bytes())
    ))
}

impl Session {
    /// Commit the Ack and its reference, or read back the same anchor after a
    /// lost reply. The caller serializes preparation of one delivery. An Ack
    /// without its reference (or the reverse) is held, never recreated.
    pub async fn prepare_schedule_input(
        &mut self,
        reference: &ScheduleReference,
    ) -> anyhow::Result<ScheduleInputAnchor> {
        reference.validate()?;
        jobs::require_observer_write(&self.database).await?;
        let txn = Self::legacy_history_transaction(&self.database).await?;
        if let Some(anchor) = self.schedule_input_in_txn(&txn, reference).await? {
            return Ok(anchor);
        }
        let request_id = request_id(reference);
        let entries = txn
            .get_store::<Table<SessionEntry>>(&self.store_name)
            .await?;
        match entries.get(request_id.as_str()).await {
            Ok(_) => anyhow::bail!("held: scheduled Ack exists without its reference"),
            Err(error) if error.is_not_found() => {}
            Err(error) => return Err(error.into()),
        }
        let entry = SessionEntry {
            sender: "system".into(),
            content: serde_json::to_string(reference)?,
            timestamp: Utc::now(),
            entry_type: EntryType::Ack,
            metadata: None,
            routing: None,
        };
        entries.set(request_id.as_str(), entry.clone()).await?;
        let anchor = ScheduleInputAnchor {
            version: 1,
            reference: reference.clone(),
            session_db_id: self.database.root_id().to_string(),
            request_id,
            prepared_at: entry.timestamp,
        };
        txn.get_store::<Table<ScheduleInputAnchor>>(INPUTS)
            .await?
            .set(&reference.delivery_id, anchor.clone())
            .await?;
        txn.commit().await?;
        self.entries.push(entry);
        self.entry_ids.push(anchor.request_id.clone());
        Ok(anchor)
    }

    /// Read both halves of the prepared input from one snapshot. A reference
    /// alone, an unsupported version or a changed Ack is a conflict; a read
    /// failure is never permission to recreate it.
    pub async fn schedule_input(
        &self,
        reference: &ScheduleReference,
    ) -> anyhow::Result<Option<ScheduleInputAnchor>> {
        reference.validate()?;
        let txn = self.database.new_transaction().await?;
        self.schedule_input_in_txn(&txn, reference).await
    }

    /// Bind the exact prepared Ack to its sole idle attempt, atomically with
    /// Started. The ordinary attempt's request ID is the binding; no generic
    /// request or synthetic parent is inserted. The caller owns processing,
    /// capacity and the validated publication. Any prior attempt (including
    /// a lost Started reply) prevents a second start.
    pub(crate) async fn start_idle_schedule_input(
        &self,
        anchor: &ScheduleInputAnchor,
        attempt_id: String,
    ) -> anyhow::Result<Option<TurnAttempt>> {
        jobs::require_observer_write(&self.database).await?;
        let txn = Self::legacy_history_transaction(&self.database).await?;
        anyhow::ensure!(
            self.schedule_input_in_txn(&txn, &anchor.reference)
                .await?
                .as_ref()
                == Some(anchor),
            "held: scheduled input changed before binding"
        );
        if Self::scheduled_binding_in(&txn, &anchor.reference)
            .await?
            .is_some()
        {
            return Ok(None);
        }
        let attempts = txn
            .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
            .await?;
        if !attempts
            .search(|prior| prior.request_id == anchor.request_id)
            .await?
            .is_empty()
        {
            return Ok(None);
        }
        match attempts.get(&attempt_id).await {
            Ok(_) => anyhow::bail!("held: scheduled attempt identity already used"),
            Err(error) if error.is_not_found() => {}
            Err(error) => return Err(error.into()),
        }
        let attempt = TurnAttempt {
            attempt_id,
            request_id: anchor.request_id.clone(),
            started_at: Utc::now(),
            generation: 1,
            status: TurnAttemptStatus::Started,
            completed_at: None,
        };
        attempts.set(&attempt.attempt_id, attempt.clone()).await?;
        Self::record_schedule_binding(&txn, anchor, &attempt).await?;
        txn.commit().await?;
        Ok(Some(attempt))
    }

    /// Bind a committed publication to the containing attempt, not to a new
    /// turn. The caller serializes this with its ordinary input close.
    pub(crate) async fn bind_busy_schedule_input(
        &self,
        anchor: &ScheduleInputAnchor,
        attempt: &TurnAttempt,
    ) -> anyhow::Result<bool> {
        jobs::require_observer_write(&self.database).await?;
        let txn = Self::legacy_history_transaction(&self.database).await?;
        anyhow::ensure!(
            self.schedule_input_in_txn(&txn, &anchor.reference)
                .await?
                .as_ref()
                == Some(anchor),
            "held: scheduled input changed before binding"
        );
        if let Some(binding) = Self::scheduled_binding_in(&txn, &anchor.reference).await? {
            return Ok(binding.attempt_id == attempt.attempt_id
                && binding.request_id == attempt.request_id);
        }
        if steering::input_closed(&txn, &attempt.attempt_id).await? {
            return Ok(false);
        }
        let attempts = txn
            .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
            .await?;
        if !attempts
            .search(|prior| prior.request_id == anchor.request_id)
            .await?
            .is_empty()
        {
            return Ok(false); // already consumed by the idle path
        }
        anyhow::ensure!(
            attempts.get(&attempt.attempt_id).await? == *attempt
                && attempt.status == TurnAttemptStatus::Started
                && attempts
                    .search(|prior| prior.request_id == attempt.request_id
                        && prior.attempt_id != attempt.attempt_id
                        && prior.generation >= attempt.generation)
                    .await?
                    .is_empty(),
            "held: containing attempt changed before binding"
        );
        Self::record_schedule_binding(&txn, anchor, attempt).await?;
        txn.commit().await?;
        Ok(true)
    }

    async fn record_schedule_binding(
        txn: &eidetica::Transaction,
        anchor: &ScheduleInputAnchor,
        attempt: &TurnAttempt,
    ) -> anyhow::Result<()> {
        txn.get_store::<Table<ScheduledBinding>>(BINDINGS)
            .await?
            .set(
                &anchor.reference.delivery_id,
                ScheduledBinding {
                    reference: anchor.reference.clone(),
                    attempt_id: attempt.attempt_id.clone(),
                    request_id: attempt.request_id.clone(),
                    state: ScheduledInputState::Bound,
                },
            )
            .await?;
        let index = txn.get_store::<Table<Vec<String>>>(ATTEMPT_INPUTS).await?;
        let mut deliveries = Self::scheduled_input_ids(&index, &attempt.attempt_id).await?;
        deliveries.push(anchor.reference.delivery_id.clone());
        Ok(index.set(&attempt.attempt_id, deliveries).await?)
    }

    async fn scheduled_binding_in(
        txn: &eidetica::Transaction,
        reference: &ScheduleReference,
    ) -> anyhow::Result<Option<ScheduledBinding>> {
        match txn
            .get_store::<Table<ScheduledBinding>>(BINDINGS)
            .await?
            .get(&reference.delivery_id)
            .await
        {
            Ok(row) => {
                anyhow::ensure!(
                    row.reference == *reference,
                    "held: scheduled binding conflicts"
                );
                let index = txn.get_store::<Table<Vec<String>>>(ATTEMPT_INPUTS).await?;
                let deliveries = Self::scheduled_input_ids(&index, &row.attempt_id).await?;
                anyhow::ensure!(
                    deliveries
                        .iter()
                        .filter(|id| *id == &reference.delivery_id)
                        .count()
                        == 1,
                    "held: scheduled binding lacks its unique attempt index"
                );
                Ok(Some(row))
            }
            Err(error) if error.is_not_found() => {
                // A surviving index is not an unbound publication, even for
                // a new attempt considering the same delivery.
                anyhow::ensure!(
                    txn.get_store::<Table<Vec<String>>>(ATTEMPT_INPUTS)
                        .await?
                        .search(|ids| ids.contains(&reference.delivery_id))
                        .await?
                        .is_empty(),
                    "held: indexed scheduled binding missing"
                );
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) async fn scheduled_binding(
        &self,
        reference: &ScheduleReference,
    ) -> anyhow::Result<Option<ScheduledBinding>> {
        Self::scheduled_binding_in(&self.database.new_transaction().await?, reference).await
    }

    /// Settle Pinned input from the exact binding, independent of how its
    /// containing turn ended. A dispatch with no response can already have
    /// had effects; only an input never dispatched in a completed attempt
    /// is known unused. Both observations come from one Session snapshot.
    pub(crate) async fn pinned_schedule_outcome(
        &self,
        reference: &ScheduleReference,
    ) -> anyhow::Result<Option<crate::schedule_state::OccurrenceOutcome>> {
        use crate::schedule_state::OccurrenceOutcome;
        let txn = self.database.new_transaction().await?;
        let Some(binding) = Self::scheduled_binding_in(&txn, reference).await? else {
            return Ok(None);
        };
        let attempt = txn
            .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
            .await?
            .get(&binding.attempt_id)
            .await?;
        anyhow::ensure!(
            attempt.attempt_id == binding.attempt_id && attempt.request_id == binding.request_id,
            "held: scheduled binding names a different attempt"
        );
        Ok(match binding.state {
            ScheduledInputState::Included(_) => Some(OccurrenceOutcome::Succeeded {
                attempt_id: binding.attempt_id,
            }),
            ScheduledInputState::Bound if attempt.status == TurnAttemptStatus::Completed => {
                Some(OccurrenceOutcome::Released {
                    attempt_id: binding.attempt_id,
                })
            }
            _ => None,
        })
    }

    /// Whether a prepared input is still neither bound to a containing
    /// attempt nor started idle, read from one snapshot. A missing or
    /// conflicting preparation is an error, not "unclaimed".
    pub(crate) async fn schedule_input_unclaimed(
        &self,
        reference: &ScheduleReference,
    ) -> anyhow::Result<bool> {
        reference.validate()?;
        let txn = self.database.new_transaction().await?;
        let anchor = self
            .schedule_input_in_txn(&txn, reference)
            .await?
            .ok_or_else(|| anyhow::anyhow!("held: scheduled input anchor missing"))?;
        if Self::scheduled_binding_in(&txn, reference).await?.is_some() {
            return Ok(false);
        }
        Ok(txn
            .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
            .await?
            .search(|prior| prior.request_id == anchor.request_id)
            .await?
            .is_empty())
    }

    pub(super) async fn scheduled_bindings_in(
        txn: &eidetica::Transaction,
        attempt: &str,
    ) -> anyhow::Result<Vec<ScheduledBinding>> {
        // A later turn never decodes another attempt's references. The
        // attempt index and unique delivery binding are written together.
        let index = txn.get_store::<Table<Vec<String>>>(ATTEMPT_INPUTS).await?;
        let deliveries = Self::scheduled_input_ids(&index, attempt).await?;
        if deliveries.is_empty() {
            return Ok(Vec::new());
        }
        let bindings = txn.get_store::<Table<ScheduledBinding>>(BINDINGS).await?;
        let mut rows = Vec::with_capacity(deliveries.len());
        let mut seen = std::collections::HashSet::new();
        for key in deliveries {
            anyhow::ensure!(
                seen.insert(key.clone()),
                "held: duplicate scheduled binding in attempt index"
            );
            let row = bindings.get(&key).await.map_err(|error| {
                anyhow::anyhow!("held: indexed scheduled binding unavailable: {error}")
            })?;
            anyhow::ensure!(
                key == row.reference.delivery_id && row.attempt_id == attempt,
                "held: scheduled binding key differs"
            );
            row.reference.validate()?;
            rows.push(row);
        }
        rows.sort_by(|a, b| {
            (&a.reference.slot, &a.reference.delivery_id)
                .cmp(&(&b.reference.slot, &b.reference.delivery_id))
        });
        Ok(rows)
    }

    async fn scheduled_input_ids(
        index: &Table<Vec<String>>,
        attempt: &str,
    ) -> anyhow::Result<Vec<String>> {
        match index.get(attempt).await {
            Ok(deliveries) => Ok(deliveries),
            Err(error) if error.is_not_found() => Ok(Vec::new()),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) async fn dispatch_schedule_inputs(
        &self,
        txn: &eidetica::Transaction,
        record: &TurnTranscriptRecord,
        sequence: u64,
        references: &[ScheduleReference],
    ) -> anyhow::Result<()> {
        let store = txn.get_store::<Table<ScheduledBinding>>(BINDINGS).await?;
        for reference in references {
            let mut row = Self::scheduled_binding_in(txn, reference)
                .await?
                .ok_or_else(|| anyhow::anyhow!("held: scheduled binding missing"))?;
            anyhow::ensure!(
                row.attempt_id == record.attempt_id
                    && row.request_id == record.request_id
                    && row.state == ScheduledInputState::Bound,
                "held: scheduled binding changed before dispatch"
            );
            row.state = ScheduledInputState::Dispatching(sequence);
            store.set(&reference.delivery_id, row).await?;
        }
        Ok(())
    }

    pub(super) async fn observe_schedule_inputs(
        &self,
        txn: &eidetica::Transaction,
        record: &TurnTranscriptRecord,
        sequence: u64,
    ) -> anyhow::Result<()> {
        let rows = Self::scheduled_bindings_in(txn, &record.attempt_id).await?;
        if rows.is_empty() {
            return Ok(());
        }
        let store = txn.get_store::<Table<ScheduledBinding>>(BINDINGS).await?;
        for mut row in rows {
            if row.state != ScheduledInputState::Dispatching(sequence) {
                continue;
            }
            anyhow::ensure!(
                row.request_id == record.request_id,
                "held: scheduled response names another request"
            );
            row.state = ScheduledInputState::Included(sequence);
            store.set(row.reference.delivery_id.clone(), row).await?;
        }
        Ok(())
    }

    async fn schedule_input_in_txn(
        &self,
        txn: &eidetica::Transaction,
        reference: &ScheduleReference,
    ) -> anyhow::Result<Option<ScheduleInputAnchor>> {
        let anchor = match txn
            .get_store::<Table<ScheduleInputAnchor>>(INPUTS)
            .await?
            .get(&reference.delivery_id)
            .await
        {
            Ok(anchor) => anchor,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        anyhow::ensure!(
            anchor.version == 1
                && anchor.reference == *reference
                && anchor.request_id == request_id(reference)
                && anchor.session_db_id == self.database.root_id().to_string(),
            "held: scheduled input reference conflicts or has an unsupported version"
        );
        let entry = txn
            .get_store::<Table<SessionEntry>>(&self.store_name)
            .await?
            .get(anchor.request_id.as_str())
            .await?;
        anyhow::ensure!(
            entry.entry_type == EntryType::Ack
                && entry.sender == "system"
                && entry.timestamp == anchor.prepared_at
                && entry.metadata.is_none()
                && entry.routing.is_none()
                && serde_json::from_str::<ScheduleReference>(&entry.content)? == *reference,
            "held: scheduled input Ack differs"
        );
        Ok(Some(anchor))
    }
}
