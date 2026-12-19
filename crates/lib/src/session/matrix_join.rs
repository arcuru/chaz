//! Room join checkpoints without transcript writes.

use eidetica::{Database, store::DocStore};
use serde::{Deserialize, Serialize};

use super::{META_STORE, conversation::contract, history::require_legacy_format};

#[derive(Debug, Default)]
pub struct Checkpoint(Option<Join>);

#[derive(Debug, Deserialize, Serialize)]
struct Join {
    current: String,
    // A missing boundary is corruption; an explicitly null boundary is not.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    previous: Option<String>,
}

impl Checkpoint {
    /// A restart in the same membership must not slide the older boundary.
    /// If recording the new join hasn't happened yet, the saved current join
    /// is the previous interval's boundary.
    pub fn previous_before(&self, join: &str) -> Option<&str> {
        let saved = self.0.as_ref()?;
        if saved.current == join {
            saved.previous.as_deref()
        } else {
            Some(&saved.current)
        }
    }

    pub(crate) async fn read(db: &Database, room: &str) -> anyhow::Result<Self> {
        let txn = db.new_transaction().await?;
        let meta = txn.get_store::<DocStore>(META_STORE).await?;
        Self::read_from(&meta, room).await
    }

    async fn read_from(meta: &DocStore, room: &str) -> anyhow::Result<Self> {
        if let Some(value) = setting(meta, &format!("matrix_join_window:{room}")).await? {
            // Serde also accepts positional arrays for structs, but the legacy window is keyed.
            anyhow::ensure!(
                value.trim_start().starts_with('{'),
                "Matrix join window must be a JSON object"
            );
            let join: Join = serde_json::from_str(&value)?;
            anyhow::ensure!(
                !join.current.trim().is_empty()
                    && join.previous.as_ref().is_none_or(|previous| {
                        !previous.trim().is_empty() && previous != &join.current
                    }),
                "invalid Matrix join window event IDs"
            );
            return Ok(Self(Some(join)));
        }
        // Keep the old import marker readable and leave it untouched. An
        // older bridge must not mistake an observed join for an import.
        let marker = setting(meta, &format!("matrix_join:{room}")).await?;
        anyhow::ensure!(
            marker.as_ref().is_none_or(|id| !id.trim().is_empty()),
            "empty Matrix join marker event ID"
        );
        Ok(Self(marker.map(|current| Join {
            current,
            previous: None,
        })))
    }
}

// Retry one racing commit, never substitute a newer format check for the
// transaction's actual parents. Sustained drift leaves the room quarantined.
async fn checkpoint_transaction(db: &Database) -> anyhow::Result<eidetica::Transaction> {
    for _ in 0..2 {
        let frontier = db.snapshot().await?;
        let txn = db.new_transaction_at(&frontier).await?;
        if let Some(found) = contract::probe_traces(db, &frontier, &txn).await? {
            require_legacy_format(found)?;
            return Ok(txn);
        }
    }
    anyhow::bail!("Matrix checkpoint frontier changed during both attempts")
}

pub async fn record(db: &Database, room: &str, join: &str) -> anyhow::Result<()> {
    let txn = checkpoint_transaction(db).await?;
    anyhow::ensure!(!join.trim().is_empty(), "empty Matrix join event ID");
    let meta = txn.get_store::<DocStore>(META_STORE).await?;
    let saved = Checkpoint::read_from(&meta, room).await?.0;
    if saved.as_ref().is_some_and(|saved| saved.current == join) {
        return Ok(());
    }
    let checkpoint = Join {
        current: join.into(),
        previous: saved.map(|saved| saved.current),
    };
    meta.set_string(
        &format!("matrix_join_window:{room}"),
        serde_json::to_string(&checkpoint)?,
    )
    .await?;
    txn.commit().await?;
    Ok(())
}

async fn setting(meta: &DocStore, key: &str) -> anyhow::Result<Option<String>> {
    match meta.get_string(key).await {
        Ok(value) => Ok(Some(value)),
        Err(eidetica::Error::Store(error))
            if matches!(error.as_ref(), eidetica::store::StoreError::KeyNotFound { store, key: missing }
                if store == META_STORE && missing == key) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}
