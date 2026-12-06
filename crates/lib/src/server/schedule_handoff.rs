//! Prepare and publish one Pinned one-shot handoff in the Agent's selected,
//! owned scheduling Executor. These verbs never start a turn, wait for
//! idleness or capacity, or hold the clock: they return a committed identity
//! or a hold. The registered schedule handler awaits them for an Agent that
//! uses the handoff format; delivery happens afterwards in the processing
//! loop.
//!
//! Pinned work is routed to the target *Session's* home. If that peer cannot
//! write the selected ledger with its existing authority, the result is a
//! hold: no DB is repinned, no key copied, no member reattached, no other
//! Executor chosen.

use super::*;
use crate::agent_db::{AgentDb, Schedule, ScheduleTarget};
use crate::schedule_state::{self, Occurrence, Reservation, ScheduleReference};
use chrono::DateTime;

/// Result of [`Server::prepare_pinned_schedule`] and
/// [`Server::publish_pinned_schedule`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinnedHandoff {
    /// Nothing (more) was written for this attempt; the reason says why.
    Held(String),
    /// Reserved in the Executor with an inert Ack and reference in the
    /// Session. Not runnable until published.
    Prepared(ScheduleReference),
    /// Published and its slot consumed.
    Published(Occurrence),
}

/// Upper bound on the handler's local storage work. The clock waits for
/// this, never for idleness, capacity or a model.
const HANDOFF_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

pub(super) struct Authority {
    pub(super) schedule: Schedule,
    pub(super) session_db_id: String,
    pub(super) ledger: eidetica::Database,
}

impl Server {
    /// Whether the registered handler must use the handoff for this fire
    /// rather than the legacy standalone path. Any Agent whose scheduling
    /// format is not plainly legacy (including an unreadable one) takes the
    /// handoff, which holds whatever it cannot validate. An Agent not hosted
    /// here keeps the legacy skip.
    pub async fn schedule_uses_handoff(
        &self,
        payload: &crate::routine::AgentSchedulePayload,
    ) -> bool {
        let Ok(id) = eidetica::entry::ID::parse(&payload.owner_agent_db_id) else {
            return false;
        };
        let Some(entry) = self.agent_index.find_by_id(&id) else {
            return false;
        };
        match self
            .registry
            .open_agent_db(&entry.db_id, Some(&entry.pubkey))
            .await
        {
            Ok(Some(agent)) => {
                crate::routine::schedule_load::read_format(&agent).await
                    != crate::routine::schedule_load::ScheduleFormat::Legacy
            }
            _ => true,
        }
    }

    /// The registered handler's fire for the handoff format: prepare and
    /// publish the popped slot under its live clock generation, within a
    /// bounded storage budget, then name the target to the processing loop.
    /// `Ok` acknowledges the committed publication (the clock then retires
    /// the one-shot); a hold or failure is an error, and the clock drops the
    /// slot without retry. Never starts a turn.
    pub async fn hand_off_agent_schedule(
        &self,
        payload: crate::routine::AgentSchedulePayload,
    ) -> anyhow::Result<()> {
        let generation = payload
            .generation
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("held: schedule fire has no clock generation"))?;
        let slot = payload
            .slot
            .ok_or_else(|| anyhow::anyhow!("held: schedule fire has no slot"))?;
        let handoff = tokio::time::timeout(HANDOFF_BOUND, async {
            match self
                .prepare_pinned_schedule(
                    &payload.owner_agent_db_id,
                    &payload.schedule_id,
                    generation,
                    slot,
                )
                .await?
            {
                PinnedHandoff::Prepared(reference) => {
                    self.publish_pinned_schedule(&reference, generation).await
                }
                other => Ok(other),
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("held: scheduling handoff exceeded its bound"))??;
        match handoff {
            PinnedHandoff::Published(occurrence) => {
                self.note_schedule_publication(&occurrence).await;
                Ok(())
            }
            PinnedHandoff::Held(reason) => anyhow::bail!(reason),
            PinnedHandoff::Prepared(_) => anyhow::bail!("held: scheduled delivery not published"),
        }
    }

    /// Validate, then reserve `slot` of the current revision with one stable
    /// delivery ID and commit its inert Session Ack and reference. Repeating
    /// it after a lost reply reads back the same reservation and anchor; an
    /// already published occurrence is returned, not prepared again.
    pub async fn prepare_pinned_schedule(
        &self,
        owner_agent_db_id: &str,
        schedule_id: &str,
        generation: &str,
        slot: DateTime<Utc>,
    ) -> anyhow::Result<PinnedHandoff> {
        let (_mutation, authority) = match self
            .pinned_schedule_authority(owner_agent_db_id, schedule_id, generation)
            .await?
        {
            Ok(authority) => authority,
            Err(reason) => return Ok(PinnedHandoff::Held(reason)),
        };
        // The row can be edited before its reload. A still-live old token
        // cannot authorize the edited definition, even at the same UTC slot.
        if !self
            .pinned_slot_is_live(
                owner_agent_db_id,
                schedule_id,
                generation,
                slot,
                &authority.schedule.revision_key()?,
            )
            .await
        {
            return Ok(PinnedHandoff::Held(
                "held: slot or definition differs from what the clock armed".into(),
            ));
        }
        let reference = match schedule_state::reserve(
            &authority.ledger,
            owner_agent_db_id,
            &authority.schedule,
            slot,
            Utc::now(),
        )
        .await?
        {
            Reservation::Open(occurrence) => occurrence.reference,
            Reservation::Published(occurrence) => {
                return Ok(PinnedHandoff::Published(occurrence));
            }
            Reservation::Refused(reason) => return Ok(PinnedHandoff::Held(reason)),
        };
        let mut session = self.open_signed_session(&authority.session_db_id).await?;
        session.prepare_schedule_input(&reference).await?;
        Ok(PinnedHandoff::Prepared(reference))
    }

    /// Reopen current authority, recheck the clock generation, and commit
    /// the Session link, publication order, fire history and slot
    /// consumption in one Executor transaction. A committed publication is
    /// read back first, so a lost reply never publishes twice; a removed,
    /// disabled, replaced or rescheduled definition cannot publish.
    pub async fn publish_pinned_schedule(
        &self,
        reference: &ScheduleReference,
        generation: &str,
    ) -> anyhow::Result<PinnedHandoff> {
        reference.validate()?;
        let (_mutation, authority) = match self
            .pinned_schedule_authority(
                &reference.owner_agent_db_id,
                &reference.schedule_id,
                generation,
            )
            .await?
        {
            Ok(authority) => authority,
            Err(reason) => return Ok(self.committed_or(reference, reason).await),
        };
        let Some(occurrence) = schedule_state::occurrence(&authority.ledger, reference).await?
        else {
            return Ok(PinnedHandoff::Held(
                "held: no reservation for this scheduled delivery".into(),
            ));
        };
        if occurrence.publication.is_some() {
            return Ok(PinnedHandoff::Published(occurrence));
        }
        if authority.schedule.lifetime.as_deref() != Some(reference.lifetime.as_str())
            || authority.schedule.revision_key()? != reference.revision
        {
            return Ok(PinnedHandoff::Held(
                "held: schedule was replaced after preparation".into(),
            ));
        }
        let session = self.open_signed_session(&authority.session_db_id).await?;
        let Some(anchor) = session.schedule_input(reference).await? else {
            return Ok(PinnedHandoff::Held(
                "held: Session preparation is missing; prepare again".into(),
            ));
        };
        // A clock-only invalidation or expiry can happen during the reads.
        // Check again before entering the Executor transaction; the clock's
        // lock is released by the check, never held across storage.
        if !self
            .pinned_slot_is_live(
                &reference.owner_agent_db_id,
                &reference.schedule_id,
                generation,
                reference.slot,
                &reference.revision,
            )
            .await
        {
            return Ok(PinnedHandoff::Held(
                "held: slot or definition differs from what the clock armed".into(),
            ));
        }
        let now = Utc::now();
        if let Some(reason) = authority.schedule.retirement_reason(now) {
            return Ok(PinnedHandoff::Held(format!(
                "held: schedule retired ({reason})"
            )));
        }
        let published = schedule_state::publish(
            &authority.ledger,
            reference,
            &anchor.session_db_id,
            &anchor.request_id,
            now,
        )
        .await?;
        Ok(PinnedHandoff::Published(published))
    }

    /// When current authority is gone, a publication that already committed
    /// is still the answer to a lost reply; anything else is held.
    async fn committed_or(&self, reference: &ScheduleReference, reason: String) -> PinnedHandoff {
        let committed = async {
            let id = eidetica::entry::ID::parse(&reference.owner_agent_db_id)?;
            let entry = self
                .agent_index
                .find_by_id(&id)
                .ok_or_else(|| anyhow::anyhow!("not hosted"))?;
            let agent = self
                .registry
                .open_agent_db(&entry.db_id, Some(&entry.pubkey))
                .await?
                .ok_or_else(|| anyhow::anyhow!("no Agent key"))?;
            let executor = schedule_state::selected_executor(&agent)
                .await
                .map_err(anyhow::Error::msg)?;
            let ledger = self
                .registry
                .open_scheduling_writer(&agent, &executor, &entry.pubkey)
                .await?;
            schedule_state::occurrence(&ledger, reference).await
        };
        match committed.await {
            Ok(Some(occurrence)) if occurrence.publication.is_some() => {
                PinnedHandoff::Published(occurrence)
            }
            _ => PinnedHandoff::Held(reason),
        }
    }

    async fn pinned_generation_is_live(
        &self,
        owner_agent_db_id: &str,
        schedule_id: &str,
        generation: &str,
    ) -> bool {
        let routine =
            crate::routine::schedule_load::agent_routine_id(owner_agent_db_id, schedule_id);
        match self.routine_engine() {
            Some(engine) => {
                engine.current_generation(&routine).await.as_deref() == Some(generation)
            }
            None => false,
        }
    }

    async fn pinned_slot_is_live(
        &self,
        owner_agent_db_id: &str,
        schedule_id: &str,
        generation: &str,
        slot: DateTime<Utc>,
        revision: &str,
    ) -> bool {
        let routine =
            crate::routine::schedule_load::agent_routine_id(owner_agent_db_id, schedule_id);
        match self.routine_engine() {
            Some(engine) => engine
                .armed_schedule(&routine, generation)
                .await
                .is_some_and(|(armed_slot, armed_revision)| {
                    armed_slot == slot && armed_revision == revision
                }),
            None => false,
        }
    }

    /// Everything that must hold before any target or ledger write, read
    /// under the same local boundary as definition edits:
    /// `Ok(Err(reason))` is a hold, `Err` a storage failure.
    async fn pinned_schedule_authority(
        &self,
        owner_agent_db_id: &str,
        schedule_id: &str,
        generation: &str,
    ) -> anyhow::Result<Result<(tokio::sync::OwnedMutexGuard<()>, Authority), String>> {
        anyhow::ensure!(
            self.executor_authorized,
            "client server cannot hand off agent schedules"
        );
        let Ok(owner) = eidetica::entry::ID::parse(owner_agent_db_id) else {
            return Ok(Err("held: invalid schedule owner".into()));
        };
        let Some(entry) = self.agent_index.find_by_id(&owner) else {
            return Ok(Err("held: schedule owner is not hosted here".into()));
        };
        let mutation = AgentDb::lock_schedule_mutations(&entry.db_id).await;
        if !self
            .pinned_generation_is_live(owner_agent_db_id, schedule_id, generation)
            .await
        {
            return Ok(Err(
                "held: schedule clock generation is no longer live".into()
            ));
        }
        Ok(self
            .pinned_definition_authority(&entry, schedule_id, &mutation)
            .await?
            .map(|authority| (mutation, authority)))
    }

    /// Shared definition/target checks. The clock path must additionally
    /// validate its generation; delivery must prove an exact publication.
    pub(super) async fn pinned_definition_authority(
        &self,
        entry: &crate::hosted_index::DbEntry,
        schedule_id: &str,
        _mutation: &tokio::sync::OwnedMutexGuard<()>,
    ) -> anyhow::Result<Result<Authority, String>> {
        let Some(agent) = self
            .registry
            .open_agent_db(&entry.db_id, Some(&entry.pubkey))
            .await?
        else {
            return Ok(Err("held: no key for the schedule owner".into()));
        };
        let mut rows = agent
            .list_schedules()
            .await?
            .into_iter()
            .filter(|row| row.id == schedule_id);
        let Some(schedule) = rows.next() else {
            return Ok(Err("held: schedule was removed".into()));
        };
        if rows.any(|row| row != schedule) {
            return Ok(Err("held: conflicting schedule definitions".into()));
        }
        if !schedule.enabled {
            return Ok(Err("held: schedule is disabled".into()));
        }
        if let Some(reason) = schedule.retirement_reason(Utc::now()) {
            return Ok(Err(format!("held: schedule retired ({reason})")));
        }
        if schedule.lifetime.is_none() {
            return Ok(Err("held: legacy schedule has no lifetime".into()));
        }
        let ScheduleTarget::Pinned { session_db_id } = &schedule.target else {
            return Ok(Err("held: only Pinned targets use this handoff".into()));
        };
        let session_db_id = session_db_id.clone();
        if !self.is_session_open(&session_db_id).await {
            return Ok(Err("held: Pinned target Session is not registered".into()));
        }
        let (_, session_db) = self.registry.open_session(&session_db_id).await?;
        let meta = crate::session::try_read_meta_from_db(&session_db).await?;
        if !is_home_for_agent_ref(&meta.agents, &entry.db_id.to_string(), &entry.pubkey) {
            return Ok(Err(
                "held: this peer is not the target Session's home".into()
            ));
        }
        if let Err(error) = crate::session::require_session_participant(
            &session_db,
            &entry.display_name,
            Some(entry),
        )
        .await
        {
            return Ok(Err(format!("held: Agent membership changed ({error})")));
        }
        Session::require_legacy_history(&session_db).await?;
        let executor = match schedule_state::selected_executor(&agent).await {
            Ok(executor) => executor,
            Err(reason) => return Ok(Err(reason)),
        };
        let ledger = match self
            .registry
            .open_scheduling_writer(&agent, &executor, &entry.pubkey)
            .await
        {
            Ok(ledger) => ledger,
            Err(error) => {
                return Ok(Err(format!(
                    "held: this peer cannot write the selected scheduling Executor ({error})"
                )));
            }
        };
        Ok(Ok(Authority {
            schedule,
            session_db_id,
            ledger,
        }))
    }

    pub(super) async fn open_signed_session(&self, session_db_id: &str) -> anyhow::Result<Session> {
        let (conversation, db, key) = self
            .registry
            .open_session_with_signer(session_db_id)
            .await?;
        Ok(Session::new(conversation, db).await.with_signing_key(key))
    }
}

#[cfg(test)]
#[path = "schedule_handoff_tests.rs"]
pub(super) mod tests;
