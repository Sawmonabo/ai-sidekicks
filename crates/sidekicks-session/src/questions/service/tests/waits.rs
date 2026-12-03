//! A workflow wait's question: asked once per wait, settled by the write that ends the wait in its
//! own session and again by a rebuild, its form's schema kept as asked, and its answers handed to
//! the wait, which may refuse one.

use std::sync::Mutex;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::question::{
    QuestionAnswerInvalidReason, QuestionId, QuestionPrompt, QuestionWaitOutcome,
    QuestionWaitSettledPayload,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::{UuidTextForm, mint_uuid_v7};
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_store::database::writer::test_file::test_session_id;
use sidekicks_store::events::projection::SessionProjection as _;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};
use sidekicks_store::events::session::read::{SessionEventFilter, SessionEventReads};

use crate::questions::QuestionSettledState;
use crate::questions::projection::QuestionsProjection;
use crate::questions::service::test_fixture::Fixture;
use crate::questions::waits::{QuestionWaitAnswer, QuestionWaitError, QuestionWaits};

/// A fresh wait id.
fn fresh_wait_id() -> UuidTextForm {
    UuidTextForm::from(mint_uuid_v7())
}

/// A reply wait's one page, which takes typed text and no skip.
fn reply_page() -> Value {
    json!({
        "text": "What should the summary say?",
        "kind": "text",
        "options": [],
        "severalAnswers": false,
        "secret": false,
        "required": true,
    })
}

/// Asks `pages` as the question `wait_id` holds in `session_id`, with `form_schema` where given.
async fn ask_wait(
    fixture: &Fixture,
    session_id: SessionId,
    wait_id: UuidTextForm,
    pages: Value,
    form_schema: Option<Value>,
) -> QuestionId {
    let pages = serde_json::from_value::<Vec<QuestionPrompt>>(pages).expect("the test's pages");
    fixture
        .questions
        .ask_for_wait(
            session_id,
            wait_id,
            BoundedVec::new(pages).expect("the test asks one page or more"),
            form_schema.map(|schema| serde_json::from_value(schema).expect("the test's schema")),
        )
        .await
        .expect("the wait's question is recorded")
}

/// Every question row's id and state, in id order.
fn question_rows(fixture: &Fixture) -> Vec<(String, String)> {
    let reader = fixture.database.reader();
    let mut statement = reader
        .prepare("SELECT id, state FROM questions ORDER BY id")
        .expect("the read prepares");
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("the rows read")
        .collect::<rusqlite::Result<_>>()
        .expect("every row reads")
}

/// Writes the fixture's session's question rows again from its log, as a rebuild does.
async fn rebuild(fixture: &Fixture) {
    let reader = fixture.database.reader();
    let envelopes = SessionEventReads::new(&reader, |_: &SessionId| None)
        .read_after(&fixture.session_id, -1, -1, SessionEventFilter::default())
        .expect("the log reads");
    let mut statements = QuestionsProjection.clear_statements(&fixture.session_id);
    let mut fold = QuestionsProjection.fold(&fixture.session_id);
    for envelope in &envelopes {
        let event = SessionEvent::from_envelope(envelope).expect("each event reads");
        fold.apply(envelope, &event, &mut statements)
            .expect("each event folds");
    }
    fixture
        .writer
        .write(statements)
        .await
        .expect("the rebuild writes");
}

/// A door of the workflow waits that keeps each answer it is handed and answers as scripted.
struct RecordingWaits {
    handed: Mutex<Vec<QuestionWaitAnswer>>,
    refusal: Option<(usize, QuestionAnswerInvalidReason)>,
}

impl QuestionWaits for RecordingWaits {
    fn answer_wait(
        &self,
        answer: QuestionWaitAnswer,
    ) -> BoxFuture<'_, Result<QuestionSettledState, QuestionWaitError>> {
        self.handed
            .lock()
            .expect("the test's record is never poisoned")
            .push(answer);
        let answered = match self.refusal {
            Some((page, reason)) => Err(QuestionWaitError::Refused { page, reason }),
            None => Ok(QuestionSettledState::Answered),
        };
        async move { answered }.boxed()
    }
}

/// `question.wait.settled` settles in its own write the open question its wait holds in its own
/// session, `answered` for an answer and `canceled` for a timeout or an end, leaves another
/// session's question under the same wait id open, and a rebuild writes the same rows. Kills: the
/// session dropped from the settle's key; the fold's arm missing; `timedOut` read as answered.
#[rstest]
#[case::answered(QuestionWaitOutcome::Answered, "answered")]
#[case::timed_out(QuestionWaitOutcome::TimedOut, "canceled")]
#[case::ended(QuestionWaitOutcome::Ended, "canceled")]
#[tokio::test]
async fn a_waits_settled_mark_settles_its_sessions_question_live_and_in_a_rebuild(
    #[case] outcome: QuestionWaitOutcome,
    #[case] settled: &str,
) {
    let fixture = Fixture::new().await;
    let wait_id = fresh_wait_id();
    let held = ask_wait(
        &fixture,
        fixture.session_id,
        wait_id,
        json!([reply_page()]),
        None,
    )
    .await;
    let other = ask_wait(
        &fixture,
        test_session_id(),
        wait_id,
        json!([reply_page()]),
        None,
    )
    .await;

    let event = SessionEvent::QuestionWaitSettled(QuestionWaitSettledPayload {
        session_id: fixture.session_id,
        wait_id,
        outcome,
    });
    fixture
        .questions
        .appender
        .append(
            SessionEventDraft::of_session(fixture.session_id, &event)
                .expect("the event passes its checks"),
            SessionEventLinkage::default(),
        )
        .await
        .expect("the mark is appended");

    assert_eq!(fixture.state(held), settled);
    assert_eq!(fixture.state(other), "open");
    let live = question_rows(&fixture);
    rebuild(&fixture).await;
    assert_eq!(question_rows(&fixture), live);
}
