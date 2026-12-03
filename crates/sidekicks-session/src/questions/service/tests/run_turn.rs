//! A question asked while its run waits on another: recorded at once waiting for the run, opened
//! only once the run reads running, and canceled with the run's end while it still waits; and a
//! question its provider withdraws while it waits, or while its record is still being written.

use std::pin::Pin;
use std::time::Duration;

use crate::questions::service::HeldRequestAnswerer;
use crate::questions::service::test_fixture::{Fixture, choice_page, failed};
use crate::run::state_change::{RunStateChange, RunWriteCompanions};
use rstest::rstest;
use serde_json::json;
use sidekicks_contracts::question::{QuestionAskedState, QuestionId};
use sidekicks_provider::port::question::{
    ProviderQuestionWithdrawal, QuestionLinePlace, QuestionTurnEnd, take_question_in_turn,
};
use sidekicks_std::pause_point::ArmedPause;

/// Drives `take` until the log records `count` questions and the request `request_id` is held, so
/// a withdrawal of it finds it, woken by each hold and each record that lands; fails the test
/// should the take end first, as a question taken while its run waited, or 60 s pass.
async fn drive_until_asked(
    fixture: &Fixture,
    count: usize,
    request_id: &str,
    mut take: Pin<&mut impl Future>,
) {
    let asked = async {
        loop {
            let held_or_recorded = fixture.questions.held_or_recorded.notified();
            let mut held_or_recorded = std::pin::pin!(held_or_recorded);
            // Registered before the reads, so a hold or a record after them still wakes it.
            held_or_recorded.as_mut().enable();
            if fixture.payloads("question.asked").len() >= count
                && fixture
                    .questions
                    .held_question_of(fixture.session_id, request_id)
                    .is_some()
            {
                return;
            }
            tokio::select! {
                _ = &mut take => panic!("the question was taken while its run waited"),
                () = held_or_recorded => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(60), asked)
        .await
        .expect("the question is recorded");
}

/// Awaits `work`, failing the test past 60 s.
async fn bounded<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), work)
        .await
        .expect("the work ends in time")
}

/// The id of the `index`th question the log records.
fn asked_id(fixture: &Fixture, index: usize) -> QuestionId {
    serde_json::from_value(fixture.payloads("question.asked")[index]["questionId"].clone())
        .expect("the record names its question")
}

// A run that ends while a waiting question's take is between its read of the run and its read of
// the question, after its open was refused, cancels the question in its own write, and the take
// ends settled, canceling nothing again. Killed by the two reads in the old order together with the
// refused cancel's failure returned.
#[tokio::test]
async fn a_run_that_ends_between_a_waiting_takes_reads_settles_its_question_once() {
    let fixture = Fixture::new().await;
    let open = fixture.ask("request-1", json!([choice_page()]), true).await;
    let ArmedPause { reached, release } = fixture.questions.waiting_take_pause.arm();
    let take = take_question_in_turn(
        &fixture.questions,
        fixture.question("request-2", json!([choice_page()]), true),
        None,
        QuestionLinePlace::line_up(fixture.run_id),
        std::future::pending(),
    );
    tokio::pin!(take);
    bounded(async {
        tokio::select! {
            _ = &mut take => panic!("the take ended before it read its run"),
            reached = reached => reached.expect("the take reaches its reads"),
        }
    })
    .await;

    bounded(fixture.engine.transition(
        RunStateChange::new(fixture.run_id, failed()),
        RunWriteCompanions::default(),
    ))
    .await
    .expect("the run ends");
    release.send(()).expect("the take is held");

    assert_eq!(
        bounded(take).await.expect("the turn ends"),
        QuestionTurnEnd::Settled
    );
    let waiting = asked_id(&fixture, 1);
    let canceled: Vec<QuestionId> = fixture
        .payloads("question.canceled")
        .into_iter()
        .map(|payload| {
            serde_json::from_value(payload["questionId"].clone()).expect("a canceled question")
        })
        .collect();
    assert_eq!(
        canceled.len(),
        2,
        "one cancel for each question: {canceled:?}"
    );
    assert!(canceled.contains(&open) && canceled.contains(&waiting));
}

// A driver's question its provider withdraws while it waits for its run ends its take at once,
// settled, the run still waiting on the first question, so the run's line moves on: at the head of
// the line, and second in it, behind a question still waiting. Killed by leaving out the wake of
// the run's waiters in the withdrawal, and, second in line, by waiting for the place alone.
#[rstest]
#[case::head_of_the_line(false)]
#[case::second_in_line(true)]
#[tokio::test]
async fn a_waiting_question_its_provider_withdraws_ends_its_turn_at_once(
    #[case] is_behind_another: bool,
) {
    let fixture = Fixture::new().await;
    fixture.ask("request-1", json!([choice_page()]), true).await;
    let head = take_question_in_turn(
        &fixture.questions,
        fixture.question("request-2", json!([choice_page()]), true),
        None,
        QuestionLinePlace::line_up(fixture.run_id),
        std::future::pending(),
    );
    tokio::pin!(head);
    drive_until_asked(&fixture, 2, "request-2", head.as_mut()).await;
    let mut behind = is_behind_another.then(|| {
        Box::pin(take_question_in_turn(
            &fixture.questions,
            fixture.question("request-3", json!([choice_page()]), true),
            None,
            QuestionLinePlace::line_up(fixture.run_id),
            std::future::pending(),
        ))
    });
    let (withdrawn_id, withdrawn) = match behind.as_mut() {
        Some(behind) => {
            drive_until_asked(&fixture, 3, "request-3", behind.as_mut()).await;
            ("request-3", behind.as_mut())
        }
        None => ("request-2", head.as_mut()),
    };

    let (withdrawal, ended) = bounded(async {
        tokio::join!(
            fixture
                .questions
                .withdraw_question(ProviderQuestionWithdrawal {
                    session_id: fixture.session_id,
                    request_id: withdrawn_id.to_owned(),
                }),
            withdrawn
        )
    })
    .await;

    withdrawal.expect("the withdrawal is taken");
    assert_eq!(ended.expect("the turn ends"), QuestionTurnEnd::Settled);
    let withdrawn_index = if is_behind_another { 2 } else { 1 };
    assert_eq!(
        fixture.state(asked_id(&fixture, withdrawn_index)),
        "canceled"
    );
    if is_behind_another {
        assert_eq!(fixture.state(asked_id(&fixture, 1)), "waitingForRun");
    }
    assert_eq!(fixture.run_state(), "waitingForInput");
}

// A withdrawal that lands while a question asked in its turn is recorded, its open refused because
// its run waits on another question, finds the request held throughout and cancels the question
// once it is recorded waiting for its run: the open and the waiting record share one question id
// and lock. Killed by a waiting record under a new id, which the withdrawal, waiting on the first
// id's lock, finds unheld and lets go.
#[tokio::test]
async fn a_withdrawal_during_a_records_fall_back_to_waiting_ends_the_question() {
    let fixture = Fixture::new().await;
    fixture.ask("request-0", json!([choice_page()]), true).await;
    let record = fixture.questions.record_question_in_turn(
        fixture.question("request-1", json!([choice_page()]), true),
        HeldRequestAnswerer::Driver,
        true,
    );
    tokio::pin!(record);
    drive_until_asked(&fixture, 1, "request-1", record.as_mut()).await;
    let withdrawal = fixture
        .questions
        .withdraw_question(ProviderQuestionWithdrawal {
            session_id: fixture.session_id,
            request_id: "request-1".to_owned(),
        });
    tokio::pin!(withdrawal);
    assert!(
        futures::poll!(withdrawal.as_mut()).is_pending(),
        "the withdrawal waits for the question's record"
    );

    let (recorded, withdrawn) = bounded(async { tokio::join!(record, withdrawal) }).await;

    assert_eq!(
        recorded.expect("the question is recorded"),
        QuestionAskedState::WaitingForRun
    );
    withdrawn.expect("the withdrawal is taken");
    assert_eq!(fixture.state(asked_id(&fixture, 1)), "canceled");
    let canceled = fixture.payloads("question.canceled");
    assert_eq!(canceled.len(), 1);
    assert_eq!(canceled[0]["reason"], "withdrawn");
    assert_eq!(fixture.run_state(), "waitingForInput");
    assert!(
        fixture
            .questions
            .held_question_of(fixture.session_id, "request-1")
            .is_none()
    );
}
