//! One Pinned schedule handoff in the Agent-selected, owned scheduling
//! Executor DB.
//!
//! Definitions (and their private prompts) stay on the Agent. This ledger
//! holds only references: a reservation of one nominal slot of one definition
//! revision under one stable delivery ID, then — in a single transaction — its
//! publication (Session link, publication order, fire history) together with
//! consumption of that slot. A lost reply is answered by reading back the same
//! identity, never by minting another one.
//!
//! The registered schedule handler reserves and publishes through this
//! ledger for an Agent that selected an Executor; the loader
//! ([`crate::routine::schedule_load`]) then arms only that Agent's Pinned
//! one-shots. Nothing outside tests selects a scheduling Executor yet, so no
//! installation writes this format.

use crate::agent_db::{AgentDb, ExecutorRef, Schedule};
use crate::session::TurnRequestId;
use chrono::{DateTime, Utc};
use eidetica::Database;
use eidetica::store::Table;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub use crate::routine::schedule_load::SCHEDULING_EXECUTOR_STORE;

const OCCURRENCES: &str = "schedule_occurrences";
const CONSUMED_SLOTS: &str = "schedule_consumed_slots";
const PUBLICATION_ORDER: &str = "schedule_publication_order";
const NEXT_ORDER: &str = "next";
const VERSION: u32 = 1;

/// The Agent's choice of scheduling Executor, stored in
/// [`SCHEDULING_EXECUTOR_STORE`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchedulingSelection {
    pub version: u32,
    pub executor: ExecutorRef,
}

/// Read the selected scheduling Executor. `Err(reason)` is a hold: a missing,
/// conflicting, unknown-format or unreadable selection never means "pick or
/// create another one".
pub async fn selected_executor(agent: &AgentDb) -> Result<ExecutorRef, String> {
    let rows = async {
        let txn = agent.database().new_transaction().await?;
        let rows = txn
            .get_store::<Table<serde_json::Value>>(SCHEDULING_EXECUTOR_STORE)
            .await?
            .search(|_| true)
            .await?;
        anyhow::Ok(rows)
    }
    .await
    .map_err(|e| format!("held: cannot read the scheduling Executor selection ({e})"))?;
    let mut selected: Option<ExecutorRef> = None;
    for (_, raw) in rows {
        let row: SchedulingSelection = serde_json::from_value(raw)
            .ok()
            .filter(|row: &SchedulingSelection| row.version == VERSION)
            .ok_or("held: unsupported scheduling Executor selection")?;
        if selected
            .as_ref()
            .is_some_and(|prior| *prior != row.executor)
        {
            return Err("held: conflicting scheduling Executor selections".into());
        }
        selected = Some(row.executor);
    }
    selected.ok_or_else(|| "held: no scheduling Executor selected".into())
}

/// Test-only: select an Executor. No production code writes a selection in
/// this version.
#[cfg(test)]
pub async fn select_executor(agent: &AgentDb, executor: ExecutorRef) -> anyhow::Result<()> {
    let txn = agent.database().new_transaction().await?;
    txn.get_store::<Table<SchedulingSelection>>(SCHEDULING_EXECUTOR_STORE)
        .await?
        .insert(SchedulingSelection {
            version: VERSION,
            executor,
        })
        .await?;
    txn.commit().await?;
    Ok(())
}

/// What a Session or Executor may retain about a scheduled wake: identities
/// only, never the private prompt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleReference {
    pub version: u32,
    pub owner_agent_db_id: String,
    pub schedule_id: String,
    pub lifetime: String,
    pub revision: String,
    /// The nominal slot this occurrence fills, not the time it ran.
    pub slot: DateTime<Utc>,
    pub occurrence_id: String,
    /// Minted once per occurrence; every retry reads it back.
    pub delivery_id: String,
}

impl ScheduleReference {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.version == VERSION,
            "unsupported scheduled reference version"
        );
        anyhow::ensure!(
            [
                &self.owner_agent_db_id,
                &self.schedule_id,
                &self.lifetime,
                &self.revision,
                &self.occurrence_id,
                &self.delivery_id,
            ]
            .iter()
            .all(|id| !id.is_empty()),
            "incomplete scheduled reference"
        );
        anyhow::ensure!(
            self.occurrence_id
                == occurrence_id(
                    &self.owner_agent_db_id,
                    &self.lifetime,
                    &self.revision,
                    &self.slot
                )?,
            "scheduled reference occurrence differs"
        );
        Ok(())
    }
}

fn digest(material: &impl Serialize) -> anyhow::Result<String> {
    Ok(format!(
        "v1:{}",
        blake3::hash(&serde_json::to_vec(material)?)
    ))
}

/// `(Agent, lifetime, revision, nominal slot)`.
pub fn occurrence_id(
    owner: &str,
    lifetime: &str,
    revision: &str,
    slot: &DateTime<Utc>,
) -> anyhow::Result<String> {
    digest(&(owner, lifetime, revision, slot))
}

/// A slot belongs to the lifetime, not the revision: an edit cannot fire a
/// slot its predecessor already consumed.
fn slot_key(owner: &str, lifetime: &str, slot: &DateTime<Utc>) -> anyhow::Result<String> {
    digest(&(owner, lifetime, slot))
}

/// Committed handoff: where the request lives and its place in publication
/// order. Together with the occurrence this is the fire history record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    pub session_db_id: String,
    pub request_id: TurnRequestId,
    pub order: u64,
    pub published_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Occurrence {
    pub version: u32,
    pub reference: ScheduleReference,
    pub reserved_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<Publication>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<OccurrenceOutcome>,
}

/// Pinned success means inclusion: a containing turn may subsequently fail.
/// Release only on evidence that the input was not used; never rearm a slot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum OccurrenceOutcome {
    Succeeded { attempt_id: String },
    Released { attempt_id: String },
    Revoked,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConsumedSlot {
    version: u32,
    occurrence_id: String,
}

/// Outcome of [`reserve`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reservation {
    /// Reserved and not yet published (new, or read back after a lost reply).
    Open(Occurrence),
    /// Already published; read back, not reserved again.
    Published(Occurrence),
    /// No capacity or slot for a new occurrence.
    Refused(String),
}

async fn get<T: DeserializeOwned>(
    store: &Table<serde_json::Value>,
    key: &str,
) -> anyhow::Result<Option<T>> {
    match store.get(key).await {
        Ok(raw) => Ok(Some(serde_json::from_value(raw).map_err(|e| {
            anyhow::anyhow!("held: unreadable scheduling ledger row ({e})")
        })?)),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn check(occurrence: &Occurrence, key: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        occurrence.version == VERSION && occurrence.reference.occurrence_id == key,
        "held: scheduling ledger occurrence has an unknown version or identity"
    );
    occurrence.reference.validate()
}

/// Reserve `(Agent, lifetime, revision, slot)` for `schedule` and mint its
/// delivery ID, or read back the existing reservation for that occurrence.
///
/// A new occurrence requires `legacy baseline + successes + open reservations
/// < max_fires`; an occurrence's own reservation is already counted, so its
/// readback is never refused. Every unreleased occurrence of the lifetime
/// counts. The caller serializes
/// ledger writers for the Agent and has validated the definition.
pub async fn reserve(
    db: &Database,
    owner: &str,
    schedule: &Schedule,
    slot: DateTime<Utc>,
    now: DateTime<Utc>,
) -> anyhow::Result<Reservation> {
    let lifetime = schedule
        .lifetime
        .clone()
        .ok_or_else(|| anyhow::anyhow!("legacy schedule has no lifetime"))?;
    let revision = schedule.revision_key()?;
    let id = occurrence_id(owner, &lifetime, &revision, &slot)?;
    let txn = db.new_transaction().await?;
    let occurrences = txn
        .get_store::<Table<serde_json::Value>>(OCCURRENCES)
        .await?;
    if let Some(existing) = get::<Occurrence>(&occurrences, &id).await? {
        check(&existing, &id)?;
        anyhow::ensure!(
            existing.reference.owner_agent_db_id == owner
                && existing.reference.schedule_id == schedule.id,
            "held: scheduling ledger occurrence belongs to another definition"
        );
        return Ok(if existing.publication.is_some() {
            Reservation::Published(existing)
        } else {
            Reservation::Open(existing)
        });
    }
    let slots = txn
        .get_store::<Table<serde_json::Value>>(CONSUMED_SLOTS)
        .await?;
    if get::<ConsumedSlot>(&slots, &slot_key(owner, &lifetime, &slot)?)
        .await?
        .is_some()
    {
        return Ok(Reservation::Refused(
            "slot was already consumed by an earlier revision".into(),
        ));
    }
    if let Some(max) = schedule.max_fires {
        let mut counted = 0u32;
        for (key, raw) in occurrences.search(|_| true).await? {
            let mut row: Occurrence = serde_json::from_value(raw)
                .map_err(|e| anyhow::anyhow!("held: unreadable scheduling ledger row ({e})"))?;
            check(&row, &key)?;
            if row.reference.owner_agent_db_id == owner && row.reference.lifetime == lifetime {
                // An inert preparation of a superseded revision can no
                // longer publish. It cannot claim this lifetime's budget.
                if row.outcome.is_none()
                    && row.publication.is_none()
                    && row.reference.revision != revision
                {
                    row.outcome = Some(OccurrenceOutcome::Revoked);
                    occurrences.set(&key, serde_json::to_value(&row)?).await?;
                }
                if !matches!(
                    row.outcome,
                    Some(OccurrenceOutcome::Released { .. } | OccurrenceOutcome::Revoked)
                ) {
                    counted = counted.saturating_add(1);
                }
            }
        }
        if schedule.fire_count.saturating_add(counted) >= max {
            return Ok(Reservation::Refused(format!("reached max_fires ({max})")));
        }
    }
    let occurrence = Occurrence {
        version: VERSION,
        reference: ScheduleReference {
            version: VERSION,
            owner_agent_db_id: owner.to_string(),
            schedule_id: schedule.id.clone(),
            lifetime,
            revision,
            slot,
            occurrence_id: id.clone(),
            delivery_id: uuid::Uuid::new_v4().to_string(),
        },
        reserved_at: now,
        publication: None,
        outcome: None,
    };
    occurrences
        .set(&id, serde_json::to_value(&occurrence)?)
        .await?;
    txn.commit().await?;
    Ok(Reservation::Open(occurrence))
}

/// Read back one occurrence by its reference. A row that differs from the
/// reference is a conflict, not absence.
pub async fn occurrence(
    db: &Database,
    reference: &ScheduleReference,
) -> anyhow::Result<Option<Occurrence>> {
    reference.validate()?;
    let txn = db.new_transaction().await?;
    let occurrences = txn
        .get_store::<Table<serde_json::Value>>(OCCURRENCES)
        .await?;
    let Some(row) = get::<Occurrence>(&occurrences, &reference.occurrence_id).await? else {
        return Ok(None);
    };
    check(&row, &reference.occurrence_id)?;
    anyhow::ensure!(
        row.reference == *reference,
        "held: scheduling ledger delivery identity differs"
    );
    Ok(Some(row))
}

/// Publish a reserved occurrence and consume its slot in one transaction:
/// Session link, publication order, fire history and slot consumption commit
/// together or not at all. Repeating it after a lost reply returns the same
/// publication; a different link or a slot consumed by another occurrence is
/// a conflict. The caller has revalidated current authority.
pub async fn publish(
    db: &Database,
    reference: &ScheduleReference,
    session_db_id: &str,
    request_id: &TurnRequestId,
    now: DateTime<Utc>,
) -> anyhow::Result<Occurrence> {
    reference.validate()?;
    let txn = db.new_transaction().await?;
    let occurrences = txn
        .get_store::<Table<serde_json::Value>>(OCCURRENCES)
        .await?;
    let mut row = get::<Occurrence>(&occurrences, &reference.occurrence_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no reservation for this scheduled delivery"))?;
    check(&row, &reference.occurrence_id)?;
    anyhow::ensure!(
        row.reference == *reference,
        "held: scheduling ledger delivery identity differs"
    );
    if let Some(prior) = &row.publication {
        anyhow::ensure!(
            prior.session_db_id == session_db_id && prior.request_id == *request_id,
            "held: scheduled delivery was published to another request"
        );
        return Ok(row);
    }
    anyhow::ensure!(row.outcome.is_none(), "held: preparation has been revoked");
    let slots = txn
        .get_store::<Table<serde_json::Value>>(CONSUMED_SLOTS)
        .await?;
    let slot = slot_key(
        &reference.owner_agent_db_id,
        &reference.lifetime,
        &reference.slot,
    )?;
    if let Some(consumed) = get::<ConsumedSlot>(&slots, &slot).await? {
        anyhow::ensure!(
            consumed.version == VERSION && consumed.occurrence_id == reference.occurrence_id,
            "held: slot was already consumed by another occurrence"
        );
    }
    let orders = txn
        .get_store::<Table<serde_json::Value>>(PUBLICATION_ORDER)
        .await?;
    let order = get::<u64>(&orders, NEXT_ORDER).await?.unwrap_or(1);
    row.publication = Some(Publication {
        session_db_id: session_db_id.to_string(),
        request_id: request_id.clone(),
        order,
        published_at: now,
    });
    occurrences
        .set(&reference.occurrence_id, serde_json::to_value(&row)?)
        .await?;
    slots
        .set(
            &slot,
            serde_json::to_value(ConsumedSlot {
                version: VERSION,
                occurrence_id: reference.occurrence_id.clone(),
            })?,
        )
        .await?;
    orders
        .set(NEXT_ORDER, serde_json::to_value(order + 1)?)
        .await?;
    txn.commit().await?;
    Ok(row)
}

/// Project an observed Session outcome without changing the consumed slot.
/// The caller serializes writers for the Agent.
pub(crate) async fn settle(
    db: &Database,
    reference: &ScheduleReference,
    outcome: OccurrenceOutcome,
) -> anyhow::Result<()> {
    reference.validate()?;
    let txn = db.new_transaction().await?;
    let occurrences = txn
        .get_store::<Table<serde_json::Value>>(OCCURRENCES)
        .await?;
    let mut row = get::<Occurrence>(&occurrences, &reference.occurrence_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("held: settled occurrence is missing"))?;
    check(&row, &reference.occurrence_id)?;
    anyhow::ensure!(
        row.reference == *reference && row.publication.is_some(),
        "held: settlement requires the exact published delivery"
    );
    if let Some(prior) = row.outcome {
        anyhow::ensure!(
            prior == outcome,
            "held: occurrence already settled differently"
        );
        return Ok(());
    }
    row.outcome = Some(outcome);
    occurrences
        .set(&reference.occurrence_id, serde_json::to_value(&row)?)
        .await?;
    txn.commit().await?;
    Ok(())
}

/// Published occurrences in publication order (the fire history).
pub async fn published(db: &Database) -> anyhow::Result<Vec<Occurrence>> {
    let txn = db.new_transaction().await?;
    let mut rows = Vec::new();
    for (key, raw) in txn
        .get_store::<Table<serde_json::Value>>(OCCURRENCES)
        .await?
        .search(|_| true)
        .await?
    {
        let row: Occurrence = serde_json::from_value(raw)
            .map_err(|e| anyhow::anyhow!("held: unreadable scheduling ledger row ({e})"))?;
        check(&row, &key)?;
        if row.publication.is_some() {
            rows.push(row);
        }
    }
    rows.sort_by_key(|row| row.publication.as_ref().map(|p| p.order));
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_db::ScheduleTarget;
    use crate::routine::Trigger;
    use eidetica::backend::database::InMemory;
    use eidetica::{Instance, NewAccount};

    /// `legacy baseline + successes + open reservations < max_fires` admits
    /// the last slot once; its own reservation is still recognized at
    /// readback and publication, and a new occurrence is refused.
    #[tokio::test]
    async fn last_slot_admits_once_and_recognizes_its_own_reservation() {
        let (_instance, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("ledger", "test-password"),
        )
        .await
        .unwrap();
        let key = user.get_default_key().unwrap();
        let db = user
            .create_database(eidetica::crdt::Doc::new(), &key)
            .await
            .unwrap();
        let (slot, later) = (
            Utc::now() + chrono::Duration::minutes(5),
            Utc::now() + chrono::Duration::minutes(6),
        );
        let mut schedule = Schedule::new(
            "wake",
            Trigger::OneShot { fire_at: slot },
            "private",
            ScheduleTarget::Pinned {
                session_db_id: "s".into(),
            },
        );
        schedule.lifetime = Some("life".into());
        schedule.max_fires = Some(2);
        schedule.fire_count = 1; // legacy baseline
        let open = |r: Reservation| match r {
            Reservation::Open(o) => o,
            other => panic!("{other:?}"),
        };
        let first = open(
            reserve(&db, "a", &schedule, slot, Utc::now())
                .await
                .unwrap(),
        );
        assert_eq!(
            open(
                reserve(&db, "a", &schedule, slot, Utc::now())
                    .await
                    .unwrap()
            ),
            first,
            "own reservation"
        );
        assert_eq!(
            reserve(&db, "a", &schedule, later, Utc::now())
                .await
                .unwrap(),
            Reservation::Refused("reached max_fires (2)".into())
        );
        let request = TurnRequestId::parse("scheduled:x");
        let fired = publish(&db, &first.reference, "s", &request, Utc::now())
            .await
            .unwrap();
        assert!(matches!(
            reserve(&db, "a", &schedule, slot, Utc::now()).await.unwrap(),
            Reservation::Published(o) if o == fired
        ));
        // An edit cannot fire the consumed slot again, and a conflicting
        // republication is a hold rather than a second fire.
        schedule.prompt = "edited".into();
        schedule.max_fires = None;
        assert_eq!(
            reserve(&db, "a", &schedule, slot, Utc::now())
                .await
                .unwrap(),
            Reservation::Refused("slot was already consumed by an earlier revision".into())
        );
        let other = TurnRequestId::parse("scheduled:y");
        assert!(
            publish(&db, &first.reference, "s", &other, Utc::now())
                .await
                .is_err()
        );
        assert_eq!(published(&db).await.unwrap(), vec![fired]);
    }
}
