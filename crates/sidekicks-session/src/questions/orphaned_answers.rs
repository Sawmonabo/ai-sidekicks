//! The orphaned answers: an answer given, or a tool server's form closed, while no provider request
//! held its question, as after the daemon's restart before its provider asked again, kept so the
//! question asked again and the run's continue each take it once; the continue reads a close as
//! one line, `Declined` or `Canceled`, and a close the continue told the agent is never handed to
//! the form asked again, which the person answers afresh.
//!
//! - A plain answer's or a close's row is written in the reply's own write. A question replied to
//!   while a request held it has none: that request took the reply.
//! - An answer with a secret is kept in memory only, lost at the daemon's next stop, and a
//!   continue reads it with the secret masked.
//! - Each hand claims its mark before the answer goes out, so a stop between the two loses that
//!   hand and never repeats it. A continue that failed gives its mark back for the next continue.
//! - Each claim checks the other hand's mark in the same write: a continue never takes a reply the
//!   question asked again took, and the question asked again never takes a close a continue told
//!   the agent, so of two racing hands of a close exactly one takes it.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Mutex;

use rusqlite::named_params;
use serde_json::Value;
use sidekicks_contracts::question::{QuestionAnswer, QuestionClose, QuestionId};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::port::question::QuestionReply;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::handed_mark::HandedMark;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{optional_text_column, text_column};

use crate::questions::answer_text::{compose_answer_text, compose_close_text};
use crate::questions::resolve::asked_pages;
use crate::questions::schema::QuestionState;
use crate::questions::service::{HeldRequestAnswerer, QuestionError, QuestionsService};
use crate::questions::store::{
    QuestionRecovery, RecoveryMatches, RecoveryTarget, read_asked, read_unsettled_held_questions,
};

const INSERT_ORPHANED_ANSWER_SQL: &str = "INSERT INTO question_orphaned_answers
    (question_id, session_id, run_id, answer, close, recorded_at)
  VALUES (@questionId, @sessionId, @runId, @answer, @close, @recordedAt)";

const CALL_HAND: HandedMark = HandedMark {
    table: "question_orphaned_answers",
    key_column: "question_id",
    mark_column: "call_handed_at",
};

const CONTINUE_HAND: HandedMark = HandedMark {
    table: "question_orphaned_answers",
    key_column: "question_id",
    mark_column: "continue_handed_at",
};

// A reply the question asked again took is not repeated to the agent.
const CONTINUE_HAND_CONDITION: &str = "call_handed_at IS NULL";

// A close a continue told the agent is never handed to the form asked again.
const CALL_HAND_CONDITION: &str = "close IS NULL OR continue_handed_at IS NULL";

// The run's orphaned replies to a question of the same pages that no question asked again took
// yet, but a close a continue already told the agent.
const ORPHANED_CALL_ANSWERS_SQL: &str =
    "SELECT orphaned.question_id, orphaned.answer, orphaned.close, orphaned.recorded_at
  FROM question_orphaned_answers AS orphaned
  JOIN questions ON questions.id = orphaned.question_id
  WHERE orphaned.run_id = @runId AND orphaned.call_handed_at IS NULL
    AND (orphaned.close IS NULL OR orphaned.continue_handed_at IS NULL)
    AND questions.input_digest = @inputDigest";

// The session's orphaned replies neither a continue nor the question asked again took yet, since a
// reply the question asked again took is not repeated to the agent.
const OWED_CONTINUES_SQL: &str = "SELECT question_id, run_id, answer, close, recorded_at
  FROM question_orphaned_answers
  WHERE session_id = @sessionId AND continue_handed_at IS NULL AND call_handed_at IS NULL";

/// An orphaned reply a run's continue still owes its agent: the question and what the person said,
/// or how they closed a tool server's form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwedQuestionContinue {
    /// The question.
    pub question_id: QuestionId,
    /// The run that asked it.
    pub run_id: RunId,
    /// Its pages' questions, one line each, in the record's order.
    pub question: String,
    /// The person's answers, one line each, a secret read as answered secretly, or the one line of
    /// a closed form, `Declined` or `Canceled`.
    pub answer: String,
}

/// The answers given with a secret while no request held their question, by question: held in
/// memory only, never written, so they are lost at the daemon's next stop.
#[derive(Default)]
pub(crate) struct OrphanedSecretAnswers(Mutex<HashMap<QuestionId, OrphanedSecretAnswer>>);

/// One answer given with a secret while no request held its question.
struct OrphanedSecretAnswer {
    /// The session.
    session_id: SessionId,
    /// The run that asked it.
    run_id: RunId,
    /// The digest of its pages, by which the question asked again finds it.
    input_digest: Option<Sha256Hex>,
    /// When it was kept.
    recorded_at: WireInstant,
    /// The answers, secret included, until the question asked again takes them.
    answers: Option<Vec<QuestionAnswer>>,
    /// The person's turn, the secret masked, which the run's continue reads.
    answer_text: String,
    /// Whether a continue holds its mark.
    is_continue_handed: bool,
}

impl OrphanedSecretAnswers {
    /// Records `answers`, which hold a secret, to `question_id` of `run_id` in `session_id`, whose
    /// pages have `input_digest`.
    pub(crate) fn record(
        &self,
        question_id: QuestionId,
        session_id: SessionId,
        run_id: RunId,
        input_digest: Option<Sha256Hex>,
        answers: Vec<QuestionAnswer>,
    ) {
        let answer_text = compose_answer_text(&answers);
        lock(&self.0).insert(
            question_id,
            OrphanedSecretAnswer {
                session_id,
                run_id,
                input_digest,
                recorded_at: WireInstant::now(),
                answers: Some(answers),
                answer_text,
                is_continue_handed: false,
            },
        );
    }

    // Forgets every answer kept for `session_id`.
    fn forget_session(&self, session_id: SessionId) {
        lock(&self.0).retain(|_, orphaned| orphaned.session_id != session_id);
    }

    // The questions of `run_id` and `input_digest` whose answers no question asked again took,
    // with when each was kept.
    fn call_candidates(
        &self,
        run_id: RunId,
        input_digest: &Sha256Hex,
    ) -> Vec<(String, QuestionId)> {
        lock(&self.0)
            .iter()
            .filter(|(_, orphaned)| {
                orphaned.run_id == run_id
                    && orphaned.input_digest.as_ref() == Some(input_digest)
                    && orphaned.answers.is_some()
            })
            .map(|(question_id, orphaned)| (orphaned.recorded_at.as_str().to_owned(), *question_id))
            .collect()
    }

    // Takes `question_id`'s answers for the question asked again, once; the secret is let go.
    fn take_call(&self, question_id: &QuestionId) -> Option<Vec<QuestionAnswer>> {
        lock(&self.0).get_mut(question_id)?.answers.take()
    }

    // The session's answers neither a continue nor the question asked again holds, with when each
    // was kept.
    fn owed(&self, session_id: SessionId) -> Vec<(String, QuestionId, RunId, String)> {
        lock(&self.0)
            .iter()
            .filter(|(_, orphaned)| {
                orphaned.session_id == session_id
                    && !orphaned.is_continue_handed
                    && orphaned.answers.is_some()
            })
            .map(|(question_id, orphaned)| {
                (
                    orphaned.recorded_at.as_str().to_owned(),
                    *question_id,
                    orphaned.run_id,
                    orphaned.answer_text.clone(),
                )
            })
            .collect()
    }

    // Sets `question_id`'s continue mark to `is_handed`: whether it changed, or `None` where no
    // secret answer of it is kept. A mark is not set on answers the question asked again took.
    fn mark_continue(&self, question_id: &QuestionId, is_handed: bool) -> Option<bool> {
        let mut orphaned = lock(&self.0);
        let orphaned = orphaned.get_mut(question_id)?;
        if is_handed && orphaned.answers.is_none() {
            return Some(false);
        }
        let is_changed = orphaned.is_continue_handed != is_handed;
        orphaned.is_continue_handed = is_handed;
        Some(is_changed)
    }
}

/// The orphaned row of `reply`, plain answers to `question_id` of `run_id` in `session_id` or its
/// tool server's form closed, written in the reply's own write. Refused when the question's reply
/// is already kept.
pub(crate) fn insert_orphaned_reply_statement(
    question_id: QuestionId,
    session_id: SessionId,
    run_id: RunId,
    reply: &QuestionReply,
) -> WriteStatement {
    let (answer, close) = match reply {
        QuestionReply::Answers(answers) => (
            Some(serde_json::to_string(answers).expect("a question's answers write as JSON")),
            None,
        ),
        QuestionReply::Close(close) => (None, Some(<&'static str>::from(*close))),
    };
    WriteStatement {
        sql: Cow::Borrowed(INSERT_ORPHANED_ANSWER_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@questionId", question_id.text().as_str()),
            text_binding("@sessionId", session_id.text().as_str()),
            text_binding("@runId", run_id.text().as_str()),
            nullable_text_binding("@answer", answer.as_deref()),
            nullable_text_binding("@close", close),
            text_binding("@recordedAt", WireInstant::now().as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

impl QuestionsService {
    /// Forgets the answers with a secret kept in memory for `session_id`, once a purge removed it.
    pub fn forget_purged_session(&self, session_id: SessionId) {
        self.orphaned_secrets.forget_session(session_id);
    }

    /// Whether `run_id` holds a question its agent waits on that the person has not answered yet,
    /// open or waiting for the run. Fails as the read fails.
    pub async fn has_open_question(&self, run_id: RunId) -> Result<bool, QuestionError> {
        self.has_held_question(run_id, |_| true).await
    }

    /// Only an open question can be answered before continuing a held run. A queued
    /// question needs the run to resume before it can open.
    pub async fn has_answerable_question(&self, run_id: RunId) -> Result<bool, QuestionError> {
        self.has_held_question(run_id, |state| state == QuestionState::Open)
            .await
    }

    async fn has_held_question(
        &self,
        run_id: RunId,
        matches: fn(QuestionState) -> bool,
    ) -> Result<bool, QuestionError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QuestionError>(
                    read_unsettled_held_questions(reader, &run_id)?
                        .iter()
                        .any(|question| matches(question.state)),
                )
            })
            .await
    }

    /// Every orphaned answer or close the session's runs' continues still owe, oldest first: one
    /// the question asked again did not take. Fails as the read fails, or where the log holds no
    /// `question.asked` for an orphaned reply's question.
    pub async fn owed_continues(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<OwedQuestionContinue>, QuestionError> {
        let secrets = self.orphaned_secrets.owed(session_id);
        let mut owed = self
            .reads
            .read(ReadLength::Short, move |reader| {
                let rows = reader
                    .prepare_cached(OWED_CONTINUES_SQL)?
                    .query_map(
                        named_params! { "@sessionId": session_id.text().as_str() },
                        |row| {
                            let close: Option<QuestionClose> =
                                optional_text_column(row, 3, |text| {
                                    serde_json::from_value(Value::String(text))
                                })?;
                            let answer = if let Some(close) = close {
                                compose_close_text(close)
                            } else {
                                let answers: Vec<QuestionAnswer> =
                                    text_column(row, 2, |text| serde_json::from_str(&text))?;
                                compose_answer_text(&answers)
                            };
                            Ok((
                                row.get::<_, String>(4)?,
                                text_column(row, 0, |text| QuestionId::new(&text))?,
                                text_column(row, 1, |text| RunId::new(&text))?,
                                answer,
                            ))
                        },
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows.into_iter()
                    .chain(secrets)
                    .map(|(recorded_at, question_id, run_id, answer)| {
                        let asked = read_asked(reader, session_id, &question_id)?
                            .ok_or(QuestionError::AskedMissing { question_id })?;
                        let question = asked_pages(&asked)
                            .iter()
                            .map(|page| page.text.as_str())
                            .collect::<Vec<_>>()
                            .join("\n");
                        Ok((
                            recorded_at,
                            OwedQuestionContinue {
                                question_id,
                                run_id,
                                question,
                                answer,
                            },
                        ))
                    })
                    .collect::<Result<Vec<_>, QuestionError>>()
            })
            .await?;
        owed.sort_by(|(left, _), (right, _)| left.cmp(right));
        Ok(owed.into_iter().map(|(_, owed)| owed).collect())
    }

    /// Claims the question's orphaned answer for a run's continue: true for the one caller that
    /// takes it, false once it was taken, once the question asked again took it and for a question
    /// with no orphaned answer. Fails as the claim's write fails.
    pub async fn claim_continue(&self, question_id: QuestionId) -> Result<bool, QuestionError> {
        if let Some(is_claimed) = self.orphaned_secrets.mark_continue(&question_id, true) {
            return Ok(is_claimed);
        }
        Ok(CONTINUE_HAND
            .claim_while(
                &self.writer,
                question_id.text().as_str(),
                CONTINUE_HAND_CONDITION,
            )
            .await?)
    }

    /// Gives back a continue's claim on the question's orphaned answer, the continue having failed
    /// before it reached the agent, so the next continue takes it. Fails as the write fails.
    pub async fn release_continue(&self, question_id: QuestionId) -> Result<(), QuestionError> {
        if self
            .orphaned_secrets
            .mark_continue(&question_id, false)
            .is_some()
        {
            return Ok(());
        }
        Ok(CONTINUE_HAND
            .release(&self.writer, question_id.text().as_str())
            .await?)
    }

    /// Rank plain and secret replies together, leaving secret values in memory
    /// until the live request claims one.
    pub(super) async fn read_orphaned_replies(
        &self,
        recovery: QuestionRecovery,
    ) -> Result<(RecoveryMatches, HashMap<QuestionId, QuestionReply>), QuestionError> {
        let run_id = recovery.run_id;
        let mut candidates = self
            .orphaned_secrets
            .call_candidates(run_id, &recovery.input_digest);
        self.reads
            .read(ReadLength::Short, move |reader| {
                let rows = reader
                    .prepare_cached(ORPHANED_CALL_ANSWERS_SQL)?
                    .query_map(
                        named_params! {
                            "@runId": run_id.text().as_str(),
                            "@inputDigest": recovery.input_digest.as_str(),
                        },
                        |row| {
                            let question_id = text_column(row, 0, |text| QuestionId::new(&text))?;
                            let close: Option<QuestionClose> =
                                optional_text_column(row, 2, |text| {
                                    serde_json::from_value(Value::String(text))
                                })?;
                            let reply = match close {
                                Some(close) => QuestionReply::Close(close),
                                None => QuestionReply::Answers(text_column(row, 1, |text| {
                                    serde_json::from_str(&text)
                                })?),
                            };
                            let recorded_at: String = row.get(3)?;
                            candidates.push((recorded_at, question_id));
                            Ok((question_id, reply))
                        },
                    )?
                    .collect::<rusqlite::Result<HashMap<_, _>>>()?;
                candidates.sort();
                let matching = recovery.matching_requests(
                    reader,
                    candidates.into_iter().map(|(_, id)| Ok(id)),
                    RecoveryTarget::OrphanedReply,
                )?;
                Ok::<_, QuestionError>((matching, rows))
            })
            .await
    }

    /// Send one matching orphaned reply to the driver's current delivery.
    /// Fails on claim or delivery. A failed delivery after the claim is never repeated.
    pub(super) async fn hand_orphaned_answer(
        &self,
        request_id: &str,
        run_id: RunId,
        matching: Vec<QuestionId>,
        rows: &mut HashMap<QuestionId, QuestionReply>,
    ) -> Result<Option<QuestionId>, QuestionError> {
        for question_id in matching {
            let reply = match rows.remove(&question_id) {
                Some(reply) => {
                    if !CALL_HAND
                        .claim_while(
                            &self.writer,
                            question_id.text().as_str(),
                            CALL_HAND_CONDITION,
                        )
                        .await?
                    {
                        continue;
                    }
                    reply
                }
                None => match self.orphaned_secrets.take_call(&question_id) {
                    Some(answers) => QuestionReply::Answers(answers),
                    None => continue,
                },
            };
            self.send_reply(
                run_id,
                request_id.to_owned(),
                &HeldRequestAnswerer::Driver,
                reply,
            )
            .await?;
            return Ok(Some(question_id));
        }
        Ok(None)
    }
}
