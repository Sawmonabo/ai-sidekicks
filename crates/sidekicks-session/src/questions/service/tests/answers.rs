//! A held question's answer through whoever asked it, and the answers its record refuses.

use std::sync::Arc;

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::question::{
    QuestionAnswer, QuestionId, QuestionPrompt, QuestionResolveState,
};
use sidekicks_contracts::wire::id::{UuidTextForm, mint_uuid_v7};
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_provider::port::question::{QuestionReply, ToolServerAnswerDelivery};
use sidekicks_store::events::content::codec::{StoredBodyColumns, stored_body_columns_sql};

use super::{RecordingTaskAnswer, SECRET, form_field_page, refusal_of, secret_page};
use crate::questions::service::test_fixture::{Fixture, HandedAnswers, choice_page};
use crate::questions::service::{HeldRequestAnswerer, QuestionRecording};

// A held question moves its run to `waitingForInput` with its record; its answer goes once to
// whoever sends it on, the driver under the provider's request id or the tool-server task that
// asked, and never to the other, before one write settles it `answered`, appends the person's
// turn with the device and the secret masked, and moves the run back to `running`; the secret is
// in no stored row. A second answer reads the state back and sends nothing. Killed by writing
// before the answer goes out, by sending a task's answer to the driver, by storing the secret, by a
// missing device, and by dropping the settled-state read.
#[rstest]
#[case::through_the_driver(false)]
#[case::through_the_tool_server_task(true)]
#[tokio::test]
async fn a_held_questions_answer_goes_to_its_asker_then_settles_it_in_one_write(
    #[case] is_asked_by_a_task: bool,
) {
    let fixture = Fixture::new().await;
    let sent_to_task = HandedAnswers::default();
    let answered_by = if is_asked_by_a_task {
        HeldRequestAnswerer::ToolServerTask(Arc::new(RecordingTaskAnswer(
            Arc::clone(&sent_to_task),
            ToolServerAnswerDelivery::Delivered,
        )))
    } else {
        HeldRequestAnswerer::Driver
    };
    let question_id = fixture
        .ask_answered_by(
            "request-1",
            json!([choice_page(), secret_page(), form_field_page()]),
            true,
            answered_by,
        )
        .await;
    assert_eq!(fixture.run_state(), "waitingForInput");
    assert_eq!(fixture.state(question_id), "open");

    let answers = json!([
        { "kind": "picked", "labels": ["Beta"] },
        { "kind": "secret", "value": SECRET },
        { "kind": "picked", "labels": ["Alpha"] },
    ]);
    let first = fixture.answer(question_id, answers.clone()).await;
    let second = fixture.answer(question_id, answers).await;

    assert_eq!(
        first.expect("the answer lands"),
        QuestionResolveState::Answered
    );
    assert_eq!(
        second.expect("a second answer reads the state"),
        QuestionResolveState::Answered
    );
    let sent_to_task = sent_to_task.lock().expect("never poisoned").clone();
    let handed = if is_asked_by_a_task {
        assert_eq!(fixture.handed_count(), 0);
        assert_eq!(sent_to_task.len(), 1);
        sent_to_task[0].clone()
    } else {
        assert_eq!(sent_to_task.len(), 0);
        assert_eq!(fixture.handed_count(), 1);
        let handed = fixture.handed.lock().expect("never poisoned")[0].clone();
        assert_eq!(handed.0, "request-1");
        handed
    };
    assert!(matches!(
        &handed.1,
        QuestionReply::Answers(answers) if matches!(
            &answers[1],
            QuestionAnswer::Secret { value } if value.as_str() == SECRET
        )
    ));
    assert_eq!(fixture.state(question_id), "answered");
    assert_eq!(fixture.run_state(), "running");
    let turns = fixture.payloads("user.message.sent");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["answersQuestionId"], json!(question_id));
    assert_eq!(turns[0]["deviceId"], "device-1");
    assert_eq!(turns[0]["message"], "Beta\nAnswered (secret)\nAlpha");
    // A stored body may be compressed, so each is decoded before it is searched.
    let reader = fixture.database.reader();
    let mut statement = reader
        .prepare(&format!(
            "SELECT event.payload, {} FROM session_events AS event",
            stored_body_columns_sql("event"),
        ))
        .expect("the log's read prepares");
    let holding_rows = statement
        .query_map([], |row| {
            let payload: String = row.get(0)?;
            let body = StoredBodyColumns::read(row, 1)?.decode(1)?;
            Ok(payload.contains(SECRET) || body.is_some_and(|body| body.contains(SECRET)))
        })
        .expect("the log reads")
        .collect::<rusqlite::Result<Vec<bool>>>()
        .expect("the log reads");
    assert!(!holding_rows.contains(&true));
}

/// What a refused answer is given for.
#[derive(Clone, Copy, Debug)]
enum RefusedRecord {
    /// A two-page run's question its agent waits on: a required page, then a secret.
    Waited,
    /// A one-page question its agent does not wait for.
    Unwaited,
    /// A one-page question waiting for its run.
    WaitingForRun,
    /// A two-page question a workflow wait holds: a required form field, then a folder's path.
    WaitHeld,
    /// An id no record holds.
    Unknown,
}

// The answers are checked against the record before anything goes out: a short list is refused
// `question.answersIncomplete`, an answer its question cannot take `question.answerInvalid` with
// its page and reason, an id no record holds `question.notFound`, a question its agent does not
// wait for `question.notWaiting`, and one that waits for its run `question.waitingForRun`; none
// of them reaches the driver or a wait, the record keeps its state and the run where it was; a
// skip of a run's required page, as a tool server's form marks one, is refused, nothing sent; no
// wait's door is registered, so a skip of a wait's required page and a path on a page that takes
// none, or text or a pick on one that takes only a path, are refused before the door. Killed by
// removing the count check, any one reason's check, the waiting check, the check of a question
// waiting for its run, reading `required` as present rather than true, refusing a required skip
// only where a workflow wait holds the record, either arm of the path check, or a pick or text
// dropped from the path page's arm.
#[rstest]
#[case::one_answer_short(
    RefusedRecord::Waited,
    json!([{ "kind": "skipped" }]),
    RefusalCode::QuestionAnswersIncomplete,
    None,
    "waitingForInput"
)]
#[case::a_secret_on_a_plain_question(
    RefusedRecord::Waited,
    json!([{ "kind": "secret", "value": SECRET }, { "kind": "skipped" }]),
    RefusalCode::QuestionAnswerInvalid,
    Some((0, "secretOnPlain")),
    "waitingForInput"
)]
#[case::text_on_a_secret_question(
    RefusedRecord::Waited,
    json!([{ "kind": "picked", "labels": ["Alpha"] }, { "kind": "typed", "text": "plain" }]),
    RefusalCode::QuestionAnswerInvalid,
    Some((1, "secretOnPlain")),
    "waitingForInput"
)]
#[case::a_label_not_offered(
    RefusedRecord::Waited,
    json!([{ "kind": "picked", "labels": ["Gamma"] }, { "kind": "skipped" }]),
    RefusalCode::QuestionAnswerInvalid,
    Some((0, "labelNotOffered")),
    "waitingForInput"
)]
#[case::several_on_a_single_choice(
    RefusedRecord::Waited,
    json!([{ "kind": "picked", "labels": ["Alpha", "Beta"] }, { "kind": "skipped" }]),
    RefusalCode::QuestionAnswerInvalid,
    Some((0, "severalOnSingle")),
    "waitingForInput"
)]
#[case::text_on_a_form_fields_choice(
    RefusedRecord::Waited,
    json!([{ "kind": "typed", "text": "Gamma" }, { "kind": "skipped" }]),
    RefusalCode::QuestionAnswerInvalid,
    Some((0, "textOnChoice")),
    "waitingForInput"
)]
#[case::a_skip_of_a_runs_required_page(
    RefusedRecord::Waited,
    json!([{ "kind": "skipped" }, { "kind": "skipped" }]),
    RefusalCode::QuestionAnswerInvalid,
    Some((0, "skipOnRequired")),
    "waitingForInput"
)]
#[case::a_question_its_agent_does_not_wait_for(
    RefusedRecord::Unwaited,
    json!([{ "kind": "skipped" }]),
    RefusalCode::QuestionNotWaiting,
    None,
    "running"
)]
#[case::a_question_waiting_for_its_run(
    RefusedRecord::WaitingForRun,
    json!([{ "kind": "skipped" }]),
    RefusalCode::QuestionWaitingForRun,
    None,
    "running"
)]
#[case::a_skip_of_a_waits_required_page(
    RefusedRecord::WaitHeld,
    json!([{ "kind": "skipped" }, { "kind": "skipped" }]),
    RefusalCode::QuestionAnswerInvalid,
    Some((0, "skipOnRequired")),
    "running"
)]
#[case::a_path_on_a_page_that_takes_none(
    RefusedRecord::WaitHeld,
    json!([{ "kind": "path", "path": "/Users/person/app" }, { "kind": "skipped" }]),
    RefusalCode::QuestionAnswerInvalid,
    Some((0, "pathOnPlain")),
    "running"
)]
#[case::text_on_a_path_page(
    RefusedRecord::WaitHeld,
    json!([
        { "kind": "picked", "labels": ["Alpha"] },
        { "kind": "typed", "text": "/Users/person/app" },
    ]),
    RefusalCode::QuestionAnswerInvalid,
    Some((1, "pathOnPlain")),
    "running"
)]
#[case::picked_on_a_path_page(
    RefusedRecord::WaitHeld,
    json!([
        { "kind": "picked", "labels": ["Alpha"] },
        { "kind": "picked", "labels": ["/Users/person/app"] },
    ]),
    RefusalCode::QuestionAnswerInvalid,
    Some((1, "pathOnPlain")),
    "running"
)]
#[case::an_id_no_record_holds(
    RefusedRecord::Unknown,
    json!([{ "kind": "skipped" }]),
    RefusalCode::QuestionNotFound,
    None,
    "running"
)]
#[tokio::test]
async fn an_answer_its_record_cannot_take_is_refused_with_nothing_sent(
    #[case] record: RefusedRecord,
    #[case] answers: Value,
    #[case] code: RefusalCode,
    #[case] invalid: Option<(usize, &str)>,
    #[case] run_state: &str,
) {
    let fixture = Fixture::new().await;
    let recorded = match record {
        RefusedRecord::Waited => Some((
            fixture
                .ask("request-1", json!([form_field_page(), secret_page()]), true)
                .await,
            "open",
        )),
        RefusedRecord::Unwaited => Some((
            fixture
                .ask("request-1", json!([choice_page()]), false)
                .await,
            "open",
        )),
        RefusedRecord::WaitingForRun => Some((
            fixture
                .questions
                .record(
                    fixture.question("request-1", json!([choice_page()]), true),
                    HeldRequestAnswerer::Driver,
                    QuestionRecording::WaitingForRun,
                )
                .await
                .expect("the question is recorded")
                .0,
            "waitingForRun",
        )),
        RefusedRecord::WaitHeld => {
            let path_page = json!({
                "text": "Which folder?",
                "kind": "text",
                "options": [],
                "severalAnswers": false,
                "secret": false,
                "path": true,
                "required": false,
            });
            let pages = serde_json::from_value::<Vec<QuestionPrompt>>(json!([
                form_field_page(),
                path_page
            ]))
            .expect("the test's pages read");
            let question_id = fixture
                .questions
                .ask_for_wait(
                    fixture.session_id,
                    UuidTextForm::from(mint_uuid_v7()),
                    BoundedVec::new(pages).expect("one page"),
                    None,
                )
                .await
                .expect("the wait's question is recorded");
            Some((question_id, "open"))
        }
        RefusedRecord::Unknown => None,
    };
    let question_id = recorded.map_or_else(
        || QuestionId::try_from(mint_uuid_v7()).expect("a minted UUID"),
        |(question_id, _)| question_id,
    );

    let (refused, detail) = refusal_of(
        fixture
            .answer(question_id, answers)
            .await
            .expect_err("the answer is refused"),
    );

    assert_eq!(refused, code);
    if let Some((page, reason)) = invalid {
        assert_eq!(
            (detail["page"].clone(), detail["reason"].clone()),
            (json!(page), json!(reason))
        );
    }
    assert_eq!(fixture.handed_count(), 0);
    if let Some((question_id, state)) = recorded {
        assert_eq!(fixture.state(question_id), state);
    }
    assert_eq!(fixture.run_state(), run_state);
}
