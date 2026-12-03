//! Each way a held question ends unanswered: withdrawn by its provider, or settled by its run's
//! end, an answer racing that end among them.

use crate::questions::service::test_fixture::{Fixture, choice_page};
use serde_json::{Value, json};
use sidekicks_contracts::question::QuestionResolveState;
// A run that ends while its driver takes a held question's answer settles the question `canceled`
// in its end's write; the answer reads that state back and lets the request go, with no turn
// written. Killed by reading the state back only on the settle's refusal, and by keeping the
// request held.
#[tokio::test]
async fn an_answer_whose_run_ends_meanwhile_reads_canceled_and_lets_the_request_go() {
    let fixture = Fixture::with_driver(true).await;
    let question_id = fixture.ask("request-1", json!([choice_page()]), true).await;

    let state = fixture
        .answer(
            question_id,
            json!([{ "kind": "picked", "labels": ["Alpha"] }]),
        )
        .await;

    assert_eq!(
        state.expect("the answer reads the run's end"),
        QuestionResolveState::Canceled
    );
    assert_eq!(fixture.handed_count(), 1);
    assert!(fixture.questions.held_request(&question_id).is_none());
    assert_eq!(fixture.state(question_id), "canceled");
    assert_eq!(
        fixture.payloads("question.canceled")[0]["reason"],
        "runEnded"
    );
    assert_eq!(fixture.payloads("user.message.sent"), Vec::<Value>::new());
    assert_eq!(fixture.run_state(), "failed");
}
