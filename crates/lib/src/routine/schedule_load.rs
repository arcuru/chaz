//! Read-only classification of Agent schedule definitions when they load.
//!
//! An enabled row is not proof that work is due. An old one-shot whose time
//! passed before this load may already have run (its delete is best-effort),
//! and a definition written under a newer scheduling format may carry state
//! this version cannot see. Both are visible but held: never armed, never
//! rewritten. Classification performs no writes, so listing or reloading a
//! schedule never initializes or changes it.
//!
//! An Agent that selects an owned scheduling Executor
//! ([`crate::schedule_state`]) uses the handoff format. This version arms
//! only its Pinned one-shots; every other definition of that Agent is held
//! rather than run by the legacy path.

use crate::agent_db::{AgentDb, Schedule};
use crate::routine::Trigger;
use chrono::{DateTime, Utc};
use eidetica::store::Table;

/// Agent DB store that, once written, selects a scheduling Executor and the
/// writer format that owns schedule state. A selection this version cannot
/// read (or an unreadable store) holds every schedule of that Agent rather
/// than letting it fall back to legacy counters.
pub const SCHEDULING_EXECUTOR_STORE: &str = "scheduling_executor";

/// Shown for an overdue legacy one-shot that this load did not arm.
pub const OVERDUE_ONE_SHOT_HELD: &str = "held: one-shot was already due when loaded; \
     it may have run before a restart. Remove it, or schedule a new wake";

/// Shown for a handoff-format one-shot whose slot passed before this load.
/// Catch-up is off: the slot is never replayed. If it was handed off before
/// the restart, its delivery already happened or is still pending.
pub const PASSED_ONE_SHOT: &str = "not armed: its time passed before this load and it \
     is never replayed (catch-up is off); a wake handed off earlier still runs";

/// Which writer format owns an Agent's schedule state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleFormat {
    /// Definitions and counters live on the Agent rows read here.
    Legacy,
    /// The Agent selected an owned scheduling Executor this version reads:
    /// Pinned one-shots hand off through it; nothing else runs.
    Handoff,
    /// Another format (or an unreadable marker) owns the state; hold all.
    Unknown(String),
}

/// What the engine does with one definition at load. The schedule view
/// shows the same classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleLoad {
    /// Arm it: the trigger computes the next time.
    Arm,
    /// Not armed because the row itself says so (disabled or retired).
    Inactive(String),
    /// Not armed because this version cannot tell whether it is due.
    Held(String),
}

/// Read the Agent's scheduling format without writing anything.
pub async fn read_format(adb: &AgentDb) -> ScheduleFormat {
    let marker = async {
        let txn = adb.database().new_transaction().await?;
        let store = txn
            .get_store::<Table<serde_json::Value>>(SCHEDULING_EXECUTOR_STORE)
            .await?;
        let page = store.scan_page(None, 1).await?;
        anyhow::Ok(!page.rows.is_empty())
    };
    match marker.await {
        Ok(false) => match adb.list_schedules().await {
            Ok(rows) if rows.iter().all(|row| row.lifetime.is_none()) => ScheduleFormat::Legacy,
            Ok(_) => ScheduleFormat::Unknown(
                "held: schedule lifetimes exist without their selected scheduling Executor".into(),
            ),
            Err(error) => {
                ScheduleFormat::Unknown(format!("held: cannot read Agent schedules ({error})"))
            }
        },
        Ok(true) => match crate::schedule_state::selected_executor(adb).await {
            Ok(_) => ScheduleFormat::Handoff,
            Err(reason) => ScheduleFormat::Unknown(format!(
                "held: a newer scheduling format owns this Agent's schedules; \
                 this version cannot read its state ({reason})"
            )),
        },
        Err(e) => ScheduleFormat::Unknown(format!(
            "held: cannot read this Agent's scheduling format ({e})"
        )),
    }
}

/// Classify one definition. `armed` is true only when this process already
/// has the same one-shot slot armed: ordinary lateness of a live slot is not
/// downtime, so a reload keeps it armed.
pub fn classify(
    schedule: &Schedule,
    format: &ScheduleFormat,
    now: DateTime<Utc>,
    armed: bool,
) -> ScheduleLoad {
    if let ScheduleFormat::Unknown(reason) = format {
        return ScheduleLoad::Held(reason.clone());
    }
    if !schedule.enabled {
        return ScheduleLoad::Inactive("disabled".into());
    }
    if let Some(reason) = schedule.retirement_reason(now) {
        return ScheduleLoad::Inactive(format!("retired: {reason}"));
    }
    if *format == ScheduleFormat::Handoff {
        return classify_handoff(schedule, now, armed);
    }
    match schedule.trigger {
        Trigger::OneShot { fire_at } if fire_at <= now && !armed => {
            ScheduleLoad::Held(OVERDUE_ONE_SHOT_HELD.into())
        }
        _ => ScheduleLoad::Arm,
    }
}

fn classify_handoff(schedule: &Schedule, now: DateTime<Utc>, armed: bool) -> ScheduleLoad {
    if schedule.lifetime.is_none() {
        return ScheduleLoad::Held(
            "held: created before this Agent selected its scheduling Executor; \
             remove it and schedule it again"
                .into(),
        );
    }
    let pinned = matches!(
        schedule.target,
        crate::agent_db::ScheduleTarget::Pinned { .. }
    );
    match schedule.trigger {
        Trigger::OneShot { fire_at } if pinned && fire_at <= now && !armed => {
            ScheduleLoad::Inactive(PASSED_ONE_SHOT.into())
        }
        Trigger::OneShot { .. } if pinned => ScheduleLoad::Arm,
        _ => ScheduleLoad::Held(
            "held: this version hands off only Pinned one-shots for this Agent".into(),
        ),
    }
}

/// ` (…)` suffix for the schedule view; empty when armed.
pub fn status_suffix(load: &ScheduleLoad) -> String {
    match load {
        ScheduleLoad::Arm => String::new(),
        ScheduleLoad::Inactive(reason) | ScheduleLoad::Held(reason) => format!(" ({reason})"),
    }
}

/// Engine routine id for an Agent-owned schedule.
pub fn agent_routine_id(agent_db_id: &str, schedule_id: &str) -> crate::routine::RoutineId {
    crate::routine::RoutineId::new(format!("agent:{agent_db_id}:{schedule_id}"))
}

/// Classify every schedule of one Agent for display, using the engine's
/// live slots when a running engine is available.
pub async fn view(
    adb: &AgentDb,
    schedules: &[Schedule],
    engine: Option<&std::sync::Arc<crate::routine::RoutineEngine>>,
) -> Vec<ScheduleLoad> {
    let format = read_format(adb).await;
    let agent = adb.id().to_string();
    let now = Utc::now();
    let mut out = Vec::with_capacity(schedules.len());
    for schedule in schedules {
        let armed = match engine {
            Some(engine) => {
                engine
                    .is_armed(&agent_routine_id(&agent, &schedule.id), &schedule.trigger)
                    .await
            }
            None => false,
        };
        out.push(classify(schedule, &format, now, armed));
    }
    out
}
