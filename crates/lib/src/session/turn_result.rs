//! Request-bound settlement for the legacy transcript used by named print.

use super::{
    EntryType, Session, SessionEntry, TURN_ATTEMPTS_STORE, TurnAttempt, TurnAttemptStatus,
    TurnRequestId,
    history::{accepted_frontier, table_delta_rows, table_history_at},
};
use eidetica::{
    Snapshot,
    store::{StoreError, Table},
};

#[derive(Debug)]
pub enum TurnResult {
    /// No accepted completion for this request yet.
    Pending,
    /// An accepted completion is visible, but no unique result can be proven.
    Unattributable,
    /// The unique agent Message or Error introduced by the accepted completion.
    Reply(Box<SessionEntry>),
}

impl Session {
    /// Read a request's result at one accepted frontier. A standalone Message
    /// or Error isn't evidence of completion, even if it has an attempt link.
    pub async fn turn_result(
        &self,
        request_id: &TurnRequestId,
        is_agent: impl Fn(&str) -> bool,
    ) -> anyhow::Result<TurnResult> {
        use TurnResult::{Pending, Unattributable};

        let db = &self.database;
        let at = accepted_frontier(db).await?;
        let current = db.new_transaction_at(&at).await?;
        let attempts = Self::read_turn_attempts_from(&current).await?;
        let mut completed = attempts.into_iter().filter(|(_, attempt)| {
            attempt.request_id == *request_id && attempt.status == TurnAttemptStatus::Completed
        });
        let Some((key, attempt)) = completed.next() else {
            return Ok(Pending);
        };
        if completed.next().is_some() || key != attempt.attempt_id || attempt.completed_at.is_none()
        {
            return Ok(Unattributable);
        }

        // Search the accepted attempt Store rather than all main history.
        // Its immutable deltas can reveal competing completions a merged
        // Table row would otherwise hide.
        let history = table_history_at(db, TURN_ATTEMPTS_STORE, &at).await?;
        let mut settlement = None;
        for commit in &history {
            let rows = table_delta_rows::<TurnAttempt>(commit, TURN_ATTEMPTS_STORE)?;
            let mut completions = rows
                .iter()
                .filter(|(_, written)| written.status == TurnAttemptStatus::Completed);
            let Some((written_key, written)) =
                completions.clone().find(|(written_key, written)| {
                    written.request_id == *request_id || written_key == &key
                })
            else {
                continue;
            };
            // Co-written terminals only prove attribution when the delta settles one attempt.
            if written_key != &key
                || written != &attempt
                || completions.nth(1).is_some()
                || settlement.replace(commit).is_some()
            {
                return Ok(Unattributable);
            }
        }
        let Some(commit) = settlement else {
            return Ok(Unattributable);
        };

        let parents = db
            .new_transaction_at(&Snapshot::from(commit.parents()?))
            .await?;
        let starts = parents
            .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
            .await?;
        let expected_start = TurnAttempt {
            status: TurnAttemptStatus::Started,
            completed_at: None,
            ..attempt
        };
        if table_row(&starts, &key).await?.as_ref() != Some(&expected_start) {
            return Ok(Unattributable);
        }

        // Provider errors and pre-dispatch refusals can have no metadata.
        // Their binding is the same atomic write as for a linked reply.
        let mut terminals = table_delta_rows::<SessionEntry>(commit, &self.store_name)?
            .into_iter()
            .filter(|(_, row)| matches!(row.entry_type, EntryType::Message | EntryType::Error));
        let Some((id, row)) = terminals.next() else {
            return Ok(Unattributable);
        };
        if terminals.next().is_some()
            || !is_agent(&row.sender)
            || row
                .metadata
                .as_ref()
                .and_then(|meta| meta.turn_attempt_id.as_ref())
                .is_some_and(|id| id != &key)
        {
            return Ok(Unattributable);
        }
        let before = parents
            .get_store::<Table<SessionEntry>>(&self.store_name)
            .await?;
        if table_row(&before, request_id.as_str()).await?.is_none()
            || table_row(&before, &id).await?.is_some()
        {
            return Ok(Unattributable);
        }
        let visible = current
            .get_store::<Table<SessionEntry>>(&self.store_name)
            .await?;
        let Some(visible) = table_row(&visible, &id).await? else {
            return Ok(Unattributable);
        };
        if serde_json::to_value(&visible)? != serde_json::to_value(&row)? {
            return Ok(Unattributable);
        }
        Ok(TurnResult::Reply(Box::new(row)))
    }
}

async fn table_row<T: serde::Serialize + serde::de::DeserializeOwned + Clone + Send + Sync>(
    table: &Table<T>,
    key: &str,
) -> anyhow::Result<Option<T>> {
    match table.get(key).await {
        Ok(row) => Ok(Some(row)),
        Err(eidetica::Error::Store(error)) if matches!(*error, StoreError::KeyNotFound { .. }) => {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{runtime::ResponseMetadata, test_support::fresh_session};
    use chrono::Utc;

    fn row(sender: &str, kind: EntryType, content: &str) -> SessionEntry {
        SessionEntry {
            sender: sender.into(),
            content: content.into(),
            timestamp: Utc::now(),
            entry_type: kind,
            metadata: None,
            routing: None,
        }
    }

    fn agent(sender: &str) -> bool {
        sender == "agent"
    }

    #[tokio::test]
    async fn turn_result_uses_the_completion_not_a_later_tail() -> anyhow::Result<()> {
        let (_instance, session) = fresh_session().await;
        let mut session = session.lock().await;
        let first = session
            .add_entry(row("user", EntryType::Message, "same prompt"))
            .await?;
        let first_attempt = session.start_turn_attempt(first.clone()).await?;
        let target = session
            .add_entry(row("user", EntryType::Message, "same prompt"))
            .await?;
        session
            .complete_turn_attempt(
                &first_attempt,
                Some(row("agent", EntryType::Error, "earlier error")),
            )
            .await?;
        assert!(matches!(
            session.turn_result(&target, agent).await?,
            TurnResult::Pending
        ));
        let attempt = session.start_turn_attempt(target.clone()).await?;
        let mut reply = row("agent", EntryType::Message, "target reply");
        reply.metadata = Some(ResponseMetadata {
            turn_attempt_id: Some(attempt.attempt_id.clone()),
            ..Default::default()
        });
        session.complete_turn_attempt(&attempt, Some(reply)).await?;
        session
            .add_entry(row("agent", EntryType::Message, "unrelated tail"))
            .await?;
        assert!(
            matches!(session.turn_result(&target, agent).await?, TurnResult::Reply(row)
            if row.entry_type == EntryType::Message && row.content == "target reply")
        );
        assert!(
            matches!(session.turn_result(&first, agent).await?, TurnResult::Reply(row)
            if row.entry_type == EntryType::Error && row.content == "earlier error" && row.metadata.is_none())
        );
        Ok(())
    }

    #[tokio::test]
    async fn turn_result_rejects_wrong_sender_attempt_or_missing_start() -> anyhow::Result<()> {
        let (_instance, session) = fresh_session().await;
        let mut session = session.lock().await;
        for (sender, link, changed_start) in [
            ("user", None, false),
            ("agent", Some("other-attempt"), false),
            ("agent", None, true),
        ] {
            let request = session
                .add_entry(row("user", EntryType::Message, "prompt"))
                .await?;
            let mut attempt = session.start_turn_attempt(request.clone()).await?;
            if changed_start {
                attempt.generation += 1;
            }
            let mut reply = row(sender, EntryType::Error, "not attributable");
            reply.metadata = link.map(|id| ResponseMetadata {
                turn_attempt_id: Some(id.into()),
                ..Default::default()
            });
            session.complete_turn_attempt(&attempt, Some(reply)).await?;
            assert!(matches!(
                session.turn_result(&request, agent).await?,
                TurnResult::Unattributable
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn turn_result_rejects_ambiguous_or_replaced_rows() -> anyhow::Result<()> {
        let (_instance, session) = fresh_session().await;
        let mut session = session.lock().await;
        for two in [true, false] {
            let request = session
                .add_entry(row("user", EntryType::Message, "prompt"))
                .await?;
            let mut attempt = session.start_turn_attempt(request.clone()).await?;
            let existing = session
                .add_entry(row("agent", EntryType::Message, "legacy row"))
                .await?;
            let txn = session.database.new_transaction().await?;
            let entries = txn.get_store::<Table<SessionEntry>>("entries").await?;
            if two {
                entries
                    .insert(row("agent", EntryType::Message, "first terminal"))
                    .await?;
                entries
                    .insert(row("agent", EntryType::Error, "second terminal"))
                    .await?;
            } else {
                entries
                    .set(
                        existing.as_str(),
                        row("agent", EntryType::Message, "rewritten terminal"),
                    )
                    .await?;
            }
            attempt.status = TurnAttemptStatus::Completed;
            attempt.completed_at = Some(Utc::now());
            txn.get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
                .await?
                .set(attempt.attempt_id.clone(), attempt)
                .await?;
            txn.commit().await?;
            assert!(matches!(
                session.turn_result(&request, agent).await?,
                TurnResult::Unattributable
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn turn_result_rejects_shared_completion() -> anyhow::Result<()> {
        let (_instance, session) = fresh_session().await;
        let mut session = session.lock().await;
        let mut attempts = Vec::new();
        for text in ["first prompt", "second prompt"] {
            let request = session
                .add_entry(row("user", EntryType::Message, text))
                .await?;
            attempts.push(session.start_turn_attempt(request).await?);
        }

        let txn = session.database.new_transaction().await?;
        txn.get_store::<Table<SessionEntry>>("entries")
            .await?
            .insert(row("agent", EntryType::Error, "unlinked error"))
            .await?;
        let store = txn
            .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
            .await?;
        for attempt in &attempts {
            store
                .set(
                    &attempt.attempt_id,
                    TurnAttempt {
                        status: TurnAttemptStatus::Completed,
                        completed_at: Some(Utc::now()),
                        ..attempt.clone()
                    },
                )
                .await?;
        }
        txn.commit().await?;

        let first = session.turn_result(&attempts[0].request_id, agent).await?;
        let second = session.turn_result(&attempts[1].request_id, agent).await?;
        assert!(
            matches!(
                (&first, &second),
                (TurnResult::Unattributable, TurnResult::Unattributable)
            ),
            "expected neither request to claim the shared error, got {first:?} and {second:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn turn_result_rejects_competing_attempts() -> anyhow::Result<()> {
        let (_instance, session) = fresh_session().await;
        let mut session = session.lock().await;
        let request = session
            .add_entry(row("user", EntryType::Message, "prompt"))
            .await?;
        let one = session.start_turn_attempt(request.clone()).await?;
        let two = session.start_turn_attempt(request.clone()).await?;
        for attempt in [one, two] {
            session
                .complete_turn_attempt(&attempt, Some(row("agent", EntryType::Message, "reply")))
                .await?;
        }
        assert!(matches!(
            session.turn_result(&request, agent).await?,
            TurnResult::Unattributable
        ));
        Ok(())
    }

    #[tokio::test]
    async fn turn_result_rejects_conflicting_completions_of_one_attempt() -> anyhow::Result<()> {
        let (_instance, session) = fresh_session().await;
        let mut session = session.lock().await;
        let request = session
            .add_entry(row("user", EntryType::Message, "prompt"))
            .await?;
        let mut attempt = session.start_turn_attempt(request.clone()).await?;
        let common = accepted_frontier(&session.database).await?;
        attempt.status = TurnAttemptStatus::Completed;
        attempt.completed_at = Some(Utc::now());

        for text in ["one", "two"] {
            let fork = session.database.new_transaction_at(&common).await?;
            fork.get_store::<Table<SessionEntry>>("entries")
                .await?
                .insert(row("agent", EntryType::Message, text))
                .await?;
            fork.get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
                .await?
                .set(&attempt.attempt_id, attempt.clone())
                .await?;
            fork.commit().await?;
        }
        // The merged projection contains only one attempt row, so detecting
        // ambiguity requires the immutable Store history.
        assert_eq!(session.read_turn_attempts().await?.len(), 1);
        assert!(matches!(
            session.turn_result(&request, agent).await?,
            TurnResult::Unattributable
        ));
        Ok(())
    }
}
