//! Latest checklist, independent of transcript and turn-boundary status publication.

use anyhow::ensure;
use eidetica::{Database, Snapshot};
use serde::{Deserialize, Serialize};

const STORE: &str = "step_checklist";
pub(crate) const MAX_STEPS: usize = 12;
pub(crate) const MAX_TITLE: usize = 120;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    InProgress,
    Done,
    Skipped,
    Failed,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub title: String,
    pub status: StepStatus,
}

#[derive(Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Checklist {
    pub steps: Vec<Step>,
}

impl Checklist {
    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            self.steps.len() <= MAX_STEPS,
            "At most {MAX_STEPS} steps are allowed"
        );
        for (index, step) in self.steps.iter().enumerate() {
            ensure!(
                !step.title.trim().is_empty() && step.title.chars().count() <= MAX_TITLE,
                "Step {} title must be nonblank and at most {MAX_TITLE} characters",
                index + 1
            );
        }
        Ok(())
    }

    pub(crate) async fn replace(&self, db: &Database) -> anyhow::Result<()> {
        let txn = db.new_transaction().await?;
        if crate::agent_record::read_in::<Self>(&txn, STORE).await? != *self {
            crate::agent_record::stage(&txn, STORE, self).await?;
            txn.commit().await?;
        }
        Ok(())
    }
}

/// Read the current checklist at the same frontier as the rest of the session view.
/// Older sessions without a checklist read as empty.
pub async fn read_steps_at(db: &Database, snapshot: &Snapshot) -> anyhow::Result<Vec<Step>> {
    let txn = db.new_transaction_at(snapshot).await?;
    let checklist: Checklist = crate::agent_record::read_in(&txn, STORE).await?;
    checklist.validate()?;
    Ok(checklist.steps)
}
