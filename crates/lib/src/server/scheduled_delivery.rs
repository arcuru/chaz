//! Targeted delivery for a committed Pinned publication. The registered
//! schedule handler publishes and names the target here; the processing loop
//! delivers it to the exact active Agent or as an idle turn, in publication
//! order per target, and startup rediscovers anything still unclaimed.

use super::*;
use crate::agent_db::AgentDb;
use crate::hosted_index::DbEntry;
use crate::schedule_state::{self, ScheduleReference};
use crate::session::{
    ScheduleInputAnchor, scheduled::ScheduledInputState, turn_recorder::ScheduleInputAuthority,
};
use futures::{FutureExt, future::BoxFuture};

pub(super) struct ScheduledInputs {
    pub server: std::sync::Weak<Server>,
    pub sid: String,
    pub owner: DbEntry,
    pub input_binding: Arc<Mutex<()>>,
}

impl ScheduleInputAuthority for ScheduledInputs {
    fn input_binding(&self) -> &Mutex<()> {
        &self.input_binding
    }

    fn resolve<'a>(
        &'a self,
        attempt: &'a TurnAttempt,
        references: &'a [(ScheduleReference, ScheduledInputState)],
    ) -> BoxFuture<'a, anyhow::Result<runtime::PrivateInputs>> {
        Box::pin(async move {
            let server = self
                .server
                .upgrade()
                .ok_or_else(|| anyhow::anyhow!("held: schedule executor unavailable"))?;
            anyhow::ensure!(
                server.executor_authorized,
                "held: client cannot resolve scheduled input"
            );
            let mutation = AgentDb::lock_schedule_mutations(&self.owner.db_id).await;
            let session = server.open_signed_session(&self.sid).await?;
            anyhow::ensure!(
                session
                    .read_turn_attempt(&attempt.attempt_id)
                    .await?
                    .as_ref()
                    == Some(attempt),
                "held: containing attempt changed"
            );
            let mut instructions = Vec::with_capacity(references.len());
            for (reference, expected) in references {
                let (authority, _) = server
                    .schedule_publication_authority(&self.owner, &session, reference, &mutation)
                    .await?;
                let binding = session
                    .scheduled_binding(reference)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("held: scheduled binding is missing"))?;
                anyhow::ensure!(
                    binding.attempt_id == attempt.attempt_id
                        && binding.request_id == attempt.request_id
                        && binding.state == *expected,
                    "held: scheduled binding no longer matches dispatch"
                );
                instructions.push(authority.schedule.prompt);
            }
            Ok(runtime::PrivateInputs {
                instructions,
                definition_guard: Some(mutation),
            })
        })
    }
}

impl Server {
    /// Attach only to the exact active containing Chat, without acquiring a
    /// permit or starting a second turn. Only a still-unbound publication may
    /// later start idle; `None` alone is not proof it is unbound.
    pub async fn bind_busy_schedule_input(
        &self,
        sid: &str,
        reference: &ScheduleReference,
    ) -> anyhow::Result<Option<String>> {
        anyhow::ensure!(
            self.executor_authorized,
            "client cannot deliver scheduled input"
        );
        reference.validate()?;
        let owner = self.schedule_owner(reference)?;
        let matches = |turn: &&RunningTurn| {
            turn.schedule_agent.as_ref() == Some(&owner) && !turn.cancel.is_cancelled()
        };
        let Some((attempt, binding)) = self
            .turns
            .lock()
            .await
            .get(sid)
            .filter(matches)
            .map(|turn| (turn.attempt.clone(), turn.input_binding.clone()))
        else {
            return Ok(None);
        };
        let mutation = AgentDb::lock_schedule_mutations(&owner.db_id).await;
        let session = self.open_signed_session(sid).await?;
        let (_, anchor) = self
            .schedule_publication_authority(&owner, &session, reference, &mutation)
            .await?;
        // Serialize with this turn's close and cleanup, not other Sessions.
        // Never retarget after a race.
        let _binding = binding.lock().await;
        if !self
            .turns
            .lock()
            .await
            .get(sid)
            .filter(matches)
            .is_some_and(|turn| turn.attempt == attempt)
            || self.shutting_down.load(Ordering::Acquire)
        {
            return Ok(None);
        }
        let bound = session.bind_busy_schedule_input(&anchor, &attempt).await?;
        drop(mutation);
        Ok(bound.then_some(attempt.attempt_id))
    }

    /// Target the owning Agent, not the ordinary Session route. Without a
    /// processing slot and a permit the publication stays unbound. `None`
    /// means deferred or already started, not fulfillment.
    pub async fn deliver_idle_schedule(
        self: &Arc<Self>,
        sid: &str,
        reference: &ScheduleReference,
    ) -> anyhow::Result<Option<String>> {
        anyhow::ensure!(
            self.executor_authorized,
            "client cannot deliver scheduled input"
        );
        reference.validate()?;
        if !self.is_startup_ready() || self.shutting_down.load(Ordering::Acquire) {
            return Ok(None);
        }
        let Ok(permit) = self.semaphore.clone().try_acquire_owned() else {
            return Ok(None);
        };
        if !self.processing.lock().await.insert(sid.into()) {
            return Ok(None);
        }

        let mut local_attempt = None;
        let admission = std::panic::AssertUnwindSafe(async {
            if self.turns.lock().await.contains_key(sid) {
                return Ok(None); // includes a resident turn suspended at a wait
            }
            let owner = self.schedule_owner(reference)?;
            let agent = self
                .agents
                .get(&owner.display_name)
                .ok_or_else(|| anyhow::anyhow!("held: scheduled Agent is not registered"))?;
            let agent = self.agent_for_execution(agent).await?;
            let session = self.open_signed_session(sid).await?;
            let live = self.live_attempts.lock().await.clone();
            if self.find_resumable_wait(&session, &live).await.is_some() {
                return Ok(None);
            }
            let backend = self
                .sessions
                .lock()
                .await
                .get(sid)
                .map(|runtime| runtime.backend.clone())
                .ok_or_else(|| {
                    anyhow::anyhow!("held: scheduled Session is no longer registered")
                })?;
            let id = uuid::Uuid::new_v4().to_string();
            let attempt = {
                let mutation = AgentDb::lock_schedule_mutations(&owner.db_id).await;
                let (_, anchor) = self
                    .schedule_publication_authority(&owner, &session, reference, &mutation)
                    .await?;
                if !self.is_startup_ready() || self.shutting_down.load(Ordering::Acquire) {
                    return Ok(None);
                }
                local_attempt = Some(id.clone());
                self.live_attempts.lock().await.insert(id.clone());
                let started = session.start_idle_schedule_input(&anchor, id.clone()).await;
                drop(mutation); // hold local definition ordering through Started
                let Some(attempt) = started? else {
                    return Ok(None);
                };
                attempt
            };
            self.spawn_agent_task(
                sid.into(),
                session,
                agent,
                None, // no interactive approval for scheduled turns
                backend,
                attempt,
                SpawnContext {
                    worker_prompt: None,
                    worker_model: None,
                    worker_role_suffix: None,
                    job_projection: None,
                    job_incarnation: None,
                    job_retry: None,
                    job_authority: None,
                    scheduled: Some(reference.clone()),
                    call_depth: 0,
                    max_call_depth: 0,
                    parent_tools: None,
                    completion_tx: None,
                    processing: self.processing.clone(),
                    turns: self.turns.clone(),
                },
                Some(permit),
                None,
            )
            .await;
            Ok::<_, anyhow::Error>(Some(id))
        })
        .catch_unwind()
        .await;
        let admission = match admission {
            Ok(Ok(Some(id))) => return Ok(Some(id)), // ordinary runner owns cleanup
            other => other,
        };
        if let Some(id) = local_attempt {
            self.live_attempts.lock().await.remove(&id);
            let mut turns = self.turns.lock().await;
            if turns
                .get(sid)
                .is_some_and(|turn| turn.attempt.attempt_id == id)
            {
                turns.remove(sid);
            }
        }
        self.processing.lock().await.remove(sid);
        match admission {
            Ok(result) => result,
            Err(_) => anyhow::bail!("scheduled admission panicked; outcome held"),
        }
    }

    /// Remember a committed publication and wake the processing loop. Never
    /// waits: a full channel is fine because the pending set persists until
    /// the loop's next pass.
    pub(super) async fn note_schedule_publication(&self, occurrence: &schedule_state::Occurrence) {
        let Some(publication) = occurrence
            .publication
            .as_ref()
            .filter(|_| occurrence.outcome.is_none())
        else {
            return;
        };
        self.scheduled_pending.lock().await.insert(
            (
                publication.session_db_id.clone(),
                occurrence.reference.owner_agent_db_id.clone(),
            ),
            uuid::Uuid::new_v4(),
        );
        let _ = self
            .notify_tx
            .try_send(ProcessingCommand::Wake(publication.session_db_id.clone()));
    }

    /// Startup: rediscover committed publications that no attempt claimed
    /// before the restart. Reads each hosted Agent's selected ledger once;
    /// holds are logged and left alone.
    pub(super) async fn discover_scheduled_publications(self: &Arc<Self>) {
        if !self.executor_authorized {
            return;
        }
        for entry in self.agent_index.list() {
            let rows = match self.schedule_ledger(&entry).await {
                Ok(Some(ledger)) => schedule_state::published(&ledger).await,
                Ok(None) => continue,
                Err(error) => Err(error),
            };
            match rows {
                Ok(rows) => {
                    for occurrence in rows {
                        if occurrence.outcome.is_none()
                            && occurrence.reference.owner_agent_db_id == entry.db_id.to_string()
                        {
                            self.note_schedule_publication(&occurrence).await;
                        }
                    }
                }
                Err(error) => {
                    warn!(agent = %entry.display_name, %error, "Scheduled publications held at startup");
                }
            }
        }
    }

    /// The Agent's selected scheduling ledger, or `None` for the legacy
    /// format. A selection that cannot be read or written is an error.
    async fn schedule_ledger(&self, entry: &DbEntry) -> anyhow::Result<Option<eidetica::Database>> {
        let Some(agent) = self
            .registry
            .open_agent_db(&entry.db_id, Some(&entry.pubkey))
            .await?
        else {
            anyhow::bail!("held: no key for the schedule owner");
        };
        match crate::routine::schedule_load::read_format(&agent).await {
            crate::routine::schedule_load::ScheduleFormat::Legacy => return Ok(None),
            crate::routine::schedule_load::ScheduleFormat::Unknown(reason) => {
                anyhow::bail!(reason)
            }
            crate::routine::schedule_load::ScheduleFormat::Handoff => {}
        }
        let executor = schedule_state::selected_executor(&agent)
            .await
            .map_err(anyhow::Error::msg)?;
        Ok(Some(
            self.registry
                .open_scheduling_writer(&agent, &executor, &entry.pubkey)
                .await?,
        ))
    }

    /// One pass over the pending targets. A pair leaves the set once it has
    /// nothing unclaimed, or when it holds (logged; a restart rediscovers
    /// it). Deferral (busy target, no permit, startup) keeps it pending.
    pub(super) async fn deliver_pending_schedules(self: &Arc<Self>) {
        let pending = self.scheduled_pending.lock().await.clone();
        for ((sid, owner), observed) in pending {
            if self.shutting_down.load(Ordering::Acquire) {
                return;
            }
            let done = match self.deliver_published_schedules(&sid, &owner).await {
                Ok(done) => done,
                Err(error) => {
                    warn!(session_db_id = sid, agent_db_id = owner, %error, "Scheduled input held");
                    true
                }
            };
            if done {
                // A new publication can name the same target. Finish only
                // the hint whose ledger view was actually processed.
                let mut pending = self.scheduled_pending.lock().await;
                let key = (sid, owner);
                if pending.get(&key) == Some(&observed) {
                    pending.remove(&key);
                }
            }
        }
    }

    /// Deliver `owner`'s unclaimed publications for `sid` in publication
    /// order: bind each to the exact active Agent, or start the first one
    /// idle. A busy target or a deferred start stops this target (keeping
    /// order) without blocking any other. `Ok(true)` means nothing is left.
    async fn deliver_published_schedules(
        self: &Arc<Self>,
        sid: &str,
        owner: &str,
    ) -> anyhow::Result<bool> {
        let id = eidetica::entry::ID::parse(owner)?;
        let entry = self
            .agent_index
            .find_by_id(&id)
            .ok_or_else(|| anyhow::anyhow!("held: schedule owner not hosted here"))?;
        let Some(ledger) = self.schedule_ledger(&entry).await? else {
            anyhow::bail!("held: schedule owner no longer uses the handoff format");
        };
        let rows: Vec<_> = schedule_state::published(&ledger)
            .await?
            .into_iter()
            .filter(|row| {
                row.outcome.is_none()
                    && row.reference.owner_agent_db_id == owner
                    && row
                        .publication
                        .as_ref()
                        .is_some_and(|publication| publication.session_db_id == sid)
            })
            .collect();
        if rows.is_empty() {
            return Ok(true);
        }
        let session = self.open_signed_session(sid).await?;
        let mut pending_observation = false;
        for row in rows {
            let reference = &row.reference;
            let advance = async {
                if !session.schedule_input_unclaimed(reference).await? {
                    // A turn ending during readback still projects its inclusion.
                    let live = self.turns.lock().await.contains_key(sid);
                    if !self.settle_schedule_occurrence(sid, reference).await? {
                        pending_observation |= live;
                    }
                    return Ok::<_, anyhow::Error>(true);
                }
                if self
                    .release_revoked_schedule(&entry, &session, &ledger, &row)
                    .await?
                {
                    return Ok(true);
                }
                // Startup may find the publication before the target's normal
                // registration. Keep the hint; never open its runtime here.
                if !self.is_session_open(sid).await {
                    return Ok(false);
                }
                if self
                    .bind_busy_schedule_input(sid, reference)
                    .await?
                    .is_some()
                {
                    pending_observation = true;
                    return Ok(true);
                }
                // Started idle, deferred, or busy with another Agent: later
                // publications for this target wait their turn.
                self.deliver_idle_schedule(sid, reference).await?;
                Ok(false)
            }
            .await;
            match advance {
                Ok(true) => {}
                Ok(false) => return Ok(false),
                Err(error) => warn!(schedule = %reference.schedule_id,
                    delivery = %reference.delivery_id, %error, "Scheduled delivery held"),
            }
        }
        Ok(!pending_observation)
    }

    /// Retire only a conclusively revoked and unclaimed publication. A
    /// missing anchor, changed signer/frontier or conflicting row is not
    /// evidence of non-use. The definition lock also guards every bind.
    async fn release_revoked_schedule(
        &self,
        owner: &DbEntry,
        session: &Session,
        ledger: &eidetica::Database,
        row: &schedule_state::Occurrence,
    ) -> anyhow::Result<bool> {
        let _mutation = AgentDb::lock_schedule_mutations(&owner.db_id).await;
        let reference = &row.reference;
        let agent = self
            .registry
            .open_agent_db(&owner.db_id, Some(&owner.pubkey))
            .await?
            .ok_or_else(|| anyhow::anyhow!("held: no key for the schedule owner"))?;
        let mut rows = agent
            .list_schedules()
            .await?
            .into_iter()
            .filter(|row| row.id == reference.schedule_id);
        if let Some(definition) = rows.next() {
            anyhow::ensure!(
                !rows.any(|row| row != definition),
                "held: conflicting schedule definitions"
            );
            if definition.lifetime.as_deref() == Some(&reference.lifetime)
                && definition.revision_key()? == reference.revision
                && definition.enabled
                && definition
                    .expires_at
                    .is_none_or(|expiry| Utc::now() < expiry)
            {
                return Ok(false);
            }
        }
        let current = self.schedule_ledger(owner).await?.ok_or_else(|| {
            anyhow::anyhow!("held: schedule owner no longer uses the handoff format")
        })?;
        anyhow::ensure!(
            current.root_id() == ledger.root_id(),
            "held: scheduling ledger changed"
        );
        let anchor = session
            .schedule_input(reference)
            .await?
            .ok_or_else(|| anyhow::anyhow!("held: scheduled input anchor missing"))?;
        anyhow::ensure!(
            row.publication
                .as_ref()
                .is_some_and(
                    |publication| publication.session_db_id == anchor.session_db_id
                        && publication.request_id == anchor.request_id
                ),
            "held: scheduled publication names a different request"
        );
        Session::require_legacy_history(session.database()).await?;
        if !session.schedule_input_unclaimed(reference).await? {
            return Ok(false);
        }
        schedule_state::settle(
            &current,
            reference,
            schedule_state::OccurrenceOutcome::Revoked,
        )
        .await?;
        Ok(true)
    }

    fn schedule_owner(&self, reference: &ScheduleReference) -> anyhow::Result<DbEntry> {
        let id = eidetica::entry::ID::parse(&reference.owner_agent_db_id)?;
        let entry = self
            .agent_index
            .find_by_id(&id)
            .ok_or_else(|| anyhow::anyhow!("held: schedule owner not hosted here"))?;
        anyhow::ensure!(
            self.agent_index
                .find_unique_by_name(&entry.display_name)?
                .as_ref()
                == Some(&entry),
            "held: scheduled Agent identity changed"
        );
        Ok(entry)
    }

    async fn schedule_publication_authority(
        &self,
        owner: &DbEntry,
        session: &Session,
        reference: &ScheduleReference,
        mutation: &tokio::sync::OwnedMutexGuard<()>,
    ) -> anyhow::Result<(schedule_handoff::Authority, ScheduleInputAnchor)> {
        anyhow::ensure!(
            self.schedule_owner(reference)? == *owner,
            "held: scheduled Agent changed"
        );
        let authority = self
            .pinned_definition_authority(owner, &reference.schedule_id, mutation)
            .await?
            .map_err(anyhow::Error::msg)?;
        let sid = session.database().root_id().to_string();
        anyhow::ensure!(
            authority.session_db_id == sid,
            "held: scheduled Session differs"
        );
        anyhow::ensure!(
            authority.schedule.lifetime.as_deref() == Some(reference.lifetime.as_str())
                && authority.schedule.revision_key()? == reference.revision,
            "held: scheduled definition changed after publication"
        );
        anyhow::ensure!(
            !crate::session::jobs::is_job_session(session.database()).await
                && crate::session::jobs::read_accepted_job(session.database())
                    .await?
                    .is_none(),
            "held: scheduled input cannot target an Agent job"
        );
        let publication = schedule_state::occurrence(&authority.ledger, reference)
            .await?
            .and_then(|row| row.publication)
            .ok_or_else(|| anyhow::anyhow!("held: scheduled input has no committed publication"))?;
        let anchor = session
            .schedule_input(reference)
            .await?
            .ok_or_else(|| anyhow::anyhow!("held: scheduled input anchor missing"))?;
        anyhow::ensure!(
            publication.session_db_id == sid && publication.request_id == anchor.request_id,
            "held: scheduled publication names a different request"
        );
        Ok((authority, anchor))
    }

    //// Project exact Session evidence without rearming the one-shot.
    pub(super) async fn settle_schedule_occurrence(
        &self,
        sid: &str,
        reference: &ScheduleReference,
    ) -> anyhow::Result<bool> {
        let owner = self.schedule_owner(reference)?;
        let _mutation = AgentDb::lock_schedule_mutations(&owner.db_id).await;
        let Some(ledger) = self.schedule_ledger(&owner).await? else {
            anyhow::bail!("held: schedule owner no longer uses the handoff format");
        };
        let row = schedule_state::occurrence(&ledger, reference)
            .await?
            .ok_or_else(|| anyhow::anyhow!("held: settled occurrence is missing"))?;
        let publication = row
            .publication
            .filter(|p| p.session_db_id == sid)
            .ok_or_else(|| anyhow::anyhow!("held: outcome is not from its published Session"))?;
        let session = self.open_signed_session(sid).await?;
        let anchor = session
            .schedule_input(reference)
            .await?
            .ok_or_else(|| anyhow::anyhow!("held: published input anchor missing"))?;
        anyhow::ensure!(
            publication.request_id == anchor.request_id,
            "held: published input anchor differs"
        );
        if row.outcome.is_some() {
            return Ok(true);
        }
        let Some(outcome) = session.pinned_schedule_outcome(reference).await? else {
            return Ok(false);
        };
        schedule_state::settle(&ledger, reference, outcome).await?;
        Ok(true)
    }
}
