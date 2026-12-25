//! What a live session's task applies of what its frames report.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::run::queue::QueueItemNotDeliveredReason;
use sidekicks_provider::driver::run_control::{FasterModelRetryOutcome, FasterModelRetryParams};
use sidekicks_provider::driver::test_registry::new_message_id;
use sidekicks_provider::port::question::QuestionPort;
use sidekicks_provider::port::question::test_card::QuestionCard;
use sidekicks_std::mutex_lock::lock;

use super::{LiveCodexSession, TEST_TURN, answer_stopping_request, prompt_hook_completed};
use crate::session::test_fixture::TEST_THREAD;
use crate::session::test_fixture::messages::turn_completed;

// Real time under a timeout, since the session's task applies each frame on its own task. Two
// handlers run on each prompt: the opening prompt's second blocks, the first steer
// passes and is echoed, the second steer is blocked by both, the third is stopped by its second.
// Killed by dropping the `message_refused` call from the session task's turn end, by pairing the
// opening prompt's refusal with a steer, by refusing a steer Codex echoed, by leaving
// `hook/completed` out of the methods the daemon reads, which opts it out at the start, by
// starting a new prompt at every hook run (the second steer's two refusals would count as two
// prompts), and by not counting a `stopped` run as a refusal (the third steer would pair with the
// second's words).
#[tokio::test]
async fn the_steers_a_prompt_hook_refused_are_refused_with_its_words_and_never_taken() {
    let (echoed, blocked, stopped) = (new_message_id(), new_message_id(), new_message_id());
    let session = LiveCodexSession::start(&[echoed, blocked, stopped]).await;
    let script = &session.scripted.script;

    script.send(&prompt_hook_completed("0", "completed", ""));
    script.send(&prompt_hook_completed(
        "1",
        "blocked",
        "the opening is blocked",
    ));
    script.send(&prompt_hook_completed("0", "completed", ""));
    script.send(&prompt_hook_completed("1", "completed", ""));
    script.send(&json!({
        "jsonrpc": "2.0",
        "method": "item/completed",
        "params": {
            "threadId": TEST_THREAD,
            "turnId": TEST_TURN,
            "item": {
                "type": "userMessage",
                "id": "item-1",
                "clientId": echoed.to_string(),
                "content": [],
            },
        },
    }));
    script.send(&prompt_hook_completed(
        "0",
        "blocked",
        "no secrets in prompts",
    ));
    script.send(&prompt_hook_completed("1", "blocked", "keys stay home"));
    script.send(&prompt_hook_completed("0", "completed", ""));
    script.send(&prompt_hook_completed("1", "stopped", "stop here"));
    script.send(&turn_completed(TEST_THREAD, TEST_TURN, "completed"));
    while lock(&session.queue.refused).len() < 2 {
        tokio::time::timeout(Duration::from_secs(10), session.queue.changed.notified())
            .await
            .expect("the session's task reports the refusals");
    }

    assert_eq!(
        refused_words(&session),
        [
            (
                blocked.to_string(),
                Some("no secrets in prompts\nkeys stay home".to_owned())
            ),
            (stopped.to_string(), Some("stop here".to_owned())),
        ]
    );
    assert_eq!(*lock(&session.queue.taken), [echoed.to_string()]);
}

// Real time under a timeout, as above. An interrupt that stops a retry before it forks answers no
// steer, since the held turn's end gave the one it dropped back to the queue, once. Killed by the
// retried turn's end keeping its steers rather than dropping them.
#[tokio::test]
async fn an_interrupt_that_stops_a_retry_answers_no_steer_its_held_turns_end_gave_back() {
    let steer = new_message_id();
    let mut session = LiveCodexSession::retriable(&[steer]).await;
    let parts = Arc::clone(session.driver.parts().expect("the driver composes"));
    let retry = parts.retries.retry(retry_params(&session));
    tokio::pin!(retry);
    let script = &mut session.scripted.script;
    let stop = tokio::select! {
        _ = &mut retry => panic!("the retry waits for its interrupt's answer"),
        sent = script.next_sent_within(Duration::from_secs(10)) => {
            sent.expect("the retry stops its turn")
        }
    };
    assert_eq!(stop["method"], "turn/interrupt");
    let interrupt = parts.run_control.interrupt_run(session.run_id);
    tokio::pin!(interrupt);
    assert!(futures::poll!(&mut interrupt).is_pending());
    script.send(&turn_completed(TEST_THREAD, TEST_TURN, "interrupted"));
    script.answer(&stop, &json!({}));
    let settled = async { tokio::join!(&mut retry, &mut interrupt) };
    tokio::pin!(settled);
    let (retried, dropped) = loop {
        tokio::select! {
            both = &mut settled => break both,
            sent = script.next_sent_within(Duration::from_secs(10)) => {
                answer_stopping_request(script, &sent.expect("the interrupt settles"));
            }
        }
    };

    assert_eq!(
        retried.expect("a stopped retry answers"),
        FasterModelRetryOutcome::Rejected {
            rejection_reason: "The run was interrupted.".to_owned(),
        }
    );
    assert_eq!(dropped.expect("the interrupt stops the retry"), Vec::new());
    assert_eq!(*lock(&session.queue.given_back), [steer.to_string()]);
}

// Real time under a timeout, as above. Codex lets a question go with its turn's end while its
// record's write is still queued: the turn's withdrawal finds nothing on the card, and the
// question's own take withdraws it once the record lands. Killed by leaving the let-go out of
// forgetting a question.
#[tokio::test]
async fn a_question_its_turn_let_go_before_its_record_landed_is_withdrawn_once_it_lands() {
    let session = LiveCodexSession::start(&[]).await;
    let card = Arc::new(QuestionCard::default());
    card.hold_records();
    let port: Arc<dyn QuestionPort> = card.clone();
    assert!(session.questions.register(port).is_ok());
    session.scripted.script.send(&json!({
        "jsonrpc": "2.0",
        "id": "question-1",
        "method": "item/tool/requestUserInput",
        "params": {
            "threadId": TEST_THREAD,
            "turnId": TEST_TURN,
            "itemId": "item-1",
            "questions": [{"id": "name", "header": "Name", "question": "Which name?"}],
        },
    }));
    card.wait_until_records_held(1).await;

    session
        .scripted
        .script
        .send(&turn_completed(TEST_THREAD, TEST_TURN, "completed"));
    card.wait_until_withdrawals(1).await;
    assert!(
        card.taken().is_empty(),
        "the turn's withdrawal finds nothing"
    );
    card.land_records();
    card.wait_until_withdrawals(2).await;

    let taken = card.taken();
    assert_eq!(taken.len(), 1, "the record landed");
    let delivered = taken[0].request_id.as_str();
    assert_eq!(card.withdrawals(), [delivered, delivered]);
    card.wait_until_none_open().await;
}

// A retry of the session's run on [`TEST_TURN`] onto the faster model.
fn retry_params(session: &LiveCodexSession) -> FasterModelRetryParams {
    FasterModelRetryParams {
        session_id: session.session_id,
        run_id: session.run_id,
        expected_turn_id: TEST_TURN.to_owned(),
        model: ProviderToken::new("gpt-5-fast".to_owned()).expect("a model token"),
    }
}

// Each message the queue was told a hook refused, with the hook's words where it gave any.
fn refused_words(session: &LiveCodexSession) -> Vec<(String, Option<String>)> {
    lock(&session.queue.refused)
        .iter()
        .map(|(message_id, reason)| {
            let QueueItemNotDeliveredReason::RefusedByHook { words } = reason else {
                panic!("each steer is refused by its hook");
            };
            (
                message_id.clone(),
                words.as_ref().map(|words| words.as_str().to_owned()),
            )
        })
        .collect()
}
