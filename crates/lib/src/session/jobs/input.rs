//! A clarification finishes one turn, not the job. Only an answer paired
//! with that completed turn can authorize the next Directive.
use super::{AcceptedAgentJob, read_job_result_in_txn};
use crate::output_contract::{self, MAX_REPLY_BYTES};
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

/// Reject explicitly contracted artifacts that can be mistaken for an `Ask`.
/// Broad schemas remain valid; the reply parser still gives `Ask` precedence.
pub(in crate::session) fn validate_output_contract(
    contract: &output_contract::Contract,
) -> anyhow::Result<()> {
    const FIELD: &str = "chaz_needs_input";
    let schema = contract.schema();
    let requires_another_field = schema["required"]
        .as_array()
        .is_some_and(|names| names.iter().any(|name| name.as_str() != Some(FIELD)));
    ensure!(
        schema["properties"][FIELD]["type"].as_str() != Some("string") || requires_another_field,
        "output_schema permits a singleton string '{FIELD}', which is reserved for Agent job clarification; rename it or require another property"
    );
    Ok(())
}

pub(crate) fn is_question(text: &str) -> bool {
    serde_json::from_str::<Ask>(text).is_ok()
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

pub(crate) struct PendingQuestion {
    pub question_id: String,
    pub attempt_id: String,
    pub question: String,
}

pub(crate) struct Progress {
    pub directive_id: String,
    pub pending: Option<PendingQuestion>,
    pub answer_directives: Vec<String>,
    count: usize,
}

pub(crate) enum PauseDecision {
    NotQuestion,
    Paused,
    Rejected(String),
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
        ensure!(
            questions.is_empty() || job.parent_can_reply(),
            "job clarification unavailable for parent scope"
        );
        let mut progress = Self {
            directive_id: job.directive_id.clone(),
            pending: None,
            answer_directives: Vec::new(),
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
                progress.pending = Some(PendingQuestion {
                    question_id: id,
                    attempt_id: q.attempt_id,
                    question: q.question,
                });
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
            progress.answer_directives.push(entry_id.clone());
            progress.directive_id = entry_id;
        }
        ensure!(
            questions.is_empty() && answers.is_empty(),
            "ambiguous or disconnected job clarification"
        );
        if let Some(receipt) = read_job_result_in_txn(txn).await? {
            ensure!(
                progress.pending.is_none(),
                "job has both question and terminal receipt"
            );
            let attempt = txn
                .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
                .await?
                .get(&receipt.attempt_id)
                .await?;
            ensure!(
                attempt.request_id.as_str() == progress.directive_id
                    && attempt.attempt_id == receipt.attempt_id
                    && attempt.status == TurnAttemptStatus::Completed,
                "job terminal receipt is inconsistent with current Directive"
            );
        }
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
pub(crate) async fn validate_directives_in_txn(
    txn: &Transaction,
    job: &AcceptedAgentJob,
    ids: &[&str],
) -> anyhow::Result<()> {
    let progress = Progress::load(txn, job).await?;
    ensure!(
        ids.len() == progress.answer_directives.len()
            && progress
                .answer_directives
                .iter()
                .all(|allowed| ids.contains(&allowed.as_str())),
        "invalid published job: unauthorized Directive"
    );
    Ok(())
}

pub(crate) async fn pause_in_txn(
    txn: &Transaction,
    job: &AcceptedAgentJob,
    attempt: &TurnAttempt,
    branch: Option<&str>,
    entry: Option<&SessionEntry>,
) -> anyhow::Result<PauseDecision> {
    let progress = Progress::load(txn, job).await?;
    ensure!(
        progress.permits(attempt.request_id.as_str()),
        "job turn no longer current"
    );
    let Some(reply) = entry
        .filter(|e| e.entry_type == EntryType::Message)
        .map(|e| e.content.as_str())
    else {
        return Ok(PauseDecision::NotQuestion);
    };
    // Serde structs also accept positional arrays. For a contracted reply, only
    // an in-limit object can bypass contract validation as a clarification.
    if (reply.len() > MAX_REPLY_BYTES || !reply.trim_start().starts_with('{'))
        && output_contract::read(txn, &job.directive_id)
            .await?
            .is_some()
    {
        return Ok(PauseDecision::NotQuestion);
    }
    let Ok(ask) = serde_json::from_str::<Ask>(reply) else {
        return Ok(PauseDecision::NotQuestion);
    };
    if !job.parent_can_reply() {
        return Ok(PauseDecision::Rejected(
            "job clarification unavailable: direct parent tool scope lacks job_reply".into(),
        ));
    }
    let Some(branch) = branch else {
        return Ok(PauseDecision::Rejected(
            "job clarification unavailable: execution branch missing".into(),
        ));
    };
    if !bounded(&ask.chaz_needs_input) {
        return Ok(PauseDecision::Rejected(
            "invalid job clarification: question must be nonblank and at most 4096 UTF-8 bytes"
                .into(),
        ));
    }
    if progress.count >= MAX_QUESTIONS {
        return Ok(PauseDecision::Rejected(format!(
            "invalid job clarification: exceeded maximum of {MAX_QUESTIONS} questions per job"
        )));
    }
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
    Ok(PauseDecision::Paused)
}

pub(crate) async fn reply(
    db: &Database,
    job: &AcceptedAgentJob,
    question_id: &str,
    reply: &str,
) -> anyhow::Result<()> {
    ensure!(
        job.parent_can_reply(),
        "job clarification unavailable: direct parent tool scope lacks job_reply"
    );
    ensure!(
        bounded(reply),
        "job reply must be 1..4096 bytes and nonblank"
    );
    let txn = Session::legacy_history_transaction(db).await?;
    let progress = Progress::load(&txn, job).await?;
    ensure!(
        progress
            .pending
            .is_some_and(|pending| pending.question_id == question_id),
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
    crate::session::mark_content_in_txn(&txn).await?;
    txn.commit().await.map_err(|e| {
        anyhow::anyhow!("job reply outcome uncertain ({e}); inspect job_status before continuing")
    })?;
    Ok(())
}
