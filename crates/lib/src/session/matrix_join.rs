//! Room join checkpoints without transcript writes.

use eidetica::{Database, store::DocStore};
use serde::{Deserialize, Serialize};

use super::META_STORE;

#[derive(Debug, Default)]
pub struct Checkpoint(Option<Join>);

#[derive(Debug, Deserialize, Serialize)]
struct Join {
    current: String,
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
            return Ok(Self(Some(serde_json::from_str(&value)?)));
        }
        // Keep the old import marker readable and leave it untouched. An
        // older bridge must not mistake an observed join for an import.
        Ok(Self(
            setting(meta, &format!("matrix_join:{room}"))
                .await?
                .map(|current| Join {
                    current,
                    previous: None,
                }),
        ))
    }
}

pub async fn record(db: &Database, room: &str, join: &str) -> anyhow::Result<()> {
    let txn = db.new_transaction().await?;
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
