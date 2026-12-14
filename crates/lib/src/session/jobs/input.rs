//! A clarification finishes one turn, not the job. Only an answer paired
//! with that completed turn can authorize the next Directive.
use super::{AcceptedAgentJob, read_job_result_in_txn};
use crate::session::{
    EntryType, Session, SessionEntry, TURN_ATTEMPTS_STORE, TurnAttempt, TurnAttemptStatus,
};
use anyhow::ensure;
use eidetica::{Database, store::Table, transaction::Transaction};
use serde::{Deserialize, Serialize};

const QUESTIONS: &str = "job_questions_v1";
const ANSWERS: &str = "job_answers_v1";
const MAX_QUESTIONS: usize = 8;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ask {
    chaz_needs_input: String,
}

fn bounded(text: &str) -> bool {
    text.len() <= 4096 && !text.trim().is_empty()
}

#[derive(Clone, Serialize, Deserialize)]
struct Question {
    directive_id: String,
    attempt_id: String,
    question: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Answer {
    question_id: String,
    reply: String,
}

pub(crate) struct Progress {
    pub directive_id: String,
    pub pending: Option<(String, String)>,
    count: usize,
}

impl Progress {
    /// Follow links, never timestamps or last-writer-wins. Concurrent answers
    /// have distinct entry keys: a fork leaves unconsumed rows and is held.
    pub(super) async fn load(txn: &Transaction, job: &AcceptedAgentJob) -> anyhow::Result<Self> {
        let mut questions = txn
            .get_store::<Table<Question>>(QUESTIONS)
            .await?
            .search(|_| true)
            .await?;
        let mut answers = txn
            .get_store::<Table<Answer>>(ANSWERS)
            .await?
            .search(|_| true)
            .await?;
        let mut progress = Self {
            directive_id: job.directive_id.clone(),
            pending: None,
            count: questions.len(),
        };
        ensure!(progress.count <= MAX_QUESTIONS, "too many job questions");
        while let Some(index) = questions
            .iter()
            .position(|(_, q)| q.directive_id == progress.directive_id)
        {
            let (id, q) = questions.swap_remove(index);
            let attempt = txn
                .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
                .await?
                .get(&q.attempt_id)
                .await?;
            ensure!(
                attempt.request_id.as_str() == progress.directive_id
                    && attempt.attempt_id == q.attempt_id
                    && attempt.status == TurnAttemptStatus::Completed
                    && bounded(&q.question),
                "invalid job question"
            );
            let Some(index) = answers.iter().position(|(_, a)| a.question_id == id) else {
                ensure!(
                    read_job_result_in_txn(txn).await?.is_none(),
                    "job has both question and terminal receipt"
                );
                progress.pending = Some((id, q.question));
                break;
            };
            let (entry_id, answer) = answers.swap_remove(index);
            let entry = txn
                .get_store::<Table<SessionEntry>>("entries")
                .await?
                .get(&entry_id)
                .await?;
            ensure!(
                entry.entry_type == EntryType::Directive
                    && entry.sender == "submitter"
                    && entry.routing.is_none()
                    && entry.metadata.is_none()
                    && bounded(&answer.reply)
                    && entry.content == answer.reply
                    && entry_id != job.directive_id,
                "invalid job answer Directive"
            );
            progress.directive_id = entry_id;
        }
        ensure!(
            questions.is_empty() && answers.is_empty(),
            "ambiguous or disconnected job clarification"
        );
        Ok(progress)
    }

    pub(crate) async fn read(db: &Database, job: &AcceptedAgentJob) -> anyhow::Result<Self> {
        Box::pin(Self::load(&db.new_transaction().await?, job)).await
    }

    pub(crate) fn permits(&self, id: &str) -> bool {
        self.pending.is_none() && self.directive_id == id
    }
}

/// Validate the entire set too: a stray Directive is not a reply.
pub(crate) async fn validate_directives(
    db: &Database,
    job: &AcceptedAgentJob,
    ids: &[&str],
) -> anyhow::Result<()> {
    let progress = Progress::read(db, job).await?;
    ensure!(
        ids.len() == progress.count - usize::from(progress.pending.is_some())
            && ids.last().copied().unwrap_or(&job.directive_id) == progress.directive_id,
        "invalid published job: unauthorized Directive"
    );
    Ok(())
}

pub(crate) async fn pause_in_txn(
    txn: &Transaction,
    job: &AcceptedAgentJob,
    attempt: &TurnAttempt,
    branch: &str,
    entry: Option<&SessionEntry>,
) -> anyhow::Result<bool> {
    let progress = Progress::load(txn, job).await?;
    ensure!(
        progress.permits(attempt.request_id.as_str()),
        "job turn no longer current"
    );
    let Some(ask) = entry
        .filter(|e| e.entry_type == EntryType::Message)
        .and_then(|e| serde_json::from_str::<Ask>(&e.content).ok())
    else {
        return Ok(false);
    };
    ensure!(
        bounded(&ask.chaz_needs_input) && progress.count < MAX_QUESTIONS,
        "invalid or excessive job clarification"
    );
    txn.get_store::<Table<Question>>(QUESTIONS)
        .await?
        .set(
            branch,
            Question {
                directive_id: progress.directive_id,
                attempt_id: attempt.attempt_id.clone(),
                question: ask.chaz_needs_input,
            },
        )
        .await?;
    Ok(true)
}

pub(crate) async fn reply(
    db: &Database,
    job: &AcceptedAgentJob,
    question_id: &str,
    reply: &str,
) -> anyhow::Result<()> {
    ensure!(
        bounded(reply),
        "job reply must be 1..4096 bytes and nonblank"
    );
    let txn = Session::legacy_history_transaction(db).await?;
    let progress = Progress::load(&txn, job).await?;
    ensure!(
        progress.pending.is_some_and(|(id, _)| id == question_id),
        "stale or unknown job question"
    );
    let entry_id = txn
        .get_store::<Table<SessionEntry>>("entries")
        .await?
        .insert(SessionEntry {
            sender: "submitter".into(),
            content: reply.into(),
            timestamp: chrono::Utc::now(),
            entry_type: EntryType::Directive,
            metadata: None,
            routing: None,
        })
        .await?;
    txn.get_store::<Table<Answer>>(ANSWERS)
        .await?
        .set(
            entry_id,
            Answer {
                question_id: question_id.into(),
                reply: reply.into(),
            },
        )
        .await?;
    txn.commit().await.map_err(|e| {
        anyhow::anyhow!("job reply outcome uncertain ({e}); inspect job_status before continuing")
    })?;
    Ok(())
}
