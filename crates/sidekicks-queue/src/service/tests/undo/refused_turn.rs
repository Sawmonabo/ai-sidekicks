//! A turn too long for the context window whose cut did not land is cut once more before the
//! session's next lead turn is sent, its process brought back first where it ended, its run and
//! every later lead run rolled back with the cut and the messages they took handed back, and a cut
//! the provider refuses again still lets that turn go. The daemon's start hands back the messages
//! of a refused turn whose run's end did not, and a refusal whose run ended before its failure was
//! written is read from its note.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use rstest::rstest;
use serde_json::json;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_provider::driver::rewind::RewindConversationResult;
use sidekicks_session::queue_store::RecordedQueueItemState;
use sidekicks_session::run::engine::test_fixture::append;
use tokio::time::timeout;

use super::super::WAIT;
use super::{
    LATER_WORDS, RewindAnswer, TARGET_TURN_NUMBER, applied_in_place, epoch_position, scene,
};
use crate::test_items::Form;

// The provider's second cut lands, on the process still up or on one brought back after it ended,
// or it refuses it again with a fallback of its own; either way the person's next send starts its
// run, the cut asked before it. A start between the failure and the send hands the refused turn's
// message back first. A run that ended another way between the refusal's note and its failure,
// a stop's end among them, is read as refused with its cut unknown.
#[rstest]
#[case::landed(true, true, false, true)]
#[case::refused_again(false, true, false, true)]
#[case::process_ended(true, false, false, true)]
#[case::restarted_and_refused_again(false, true, true, true)]
#[case::ended_before_the_failure(true, true, true, false)]
#[tokio::test]
async fn a_refused_turn_still_held_is_cut_before_the_next_turn(
    #[case] is_cut: bool,
    #[case] is_process_up: bool,
    #[case] is_recovered: bool,
    #[case] is_failure_written: bool,
) {
    let answer: RewindAnswer = if is_cut {
        applied_in_place()
    } else {
        Arc::new(|| {
            Ok(RewindConversationResult::Degraded {
                fallback_action: Some("rewindUnavailable".to_owned()),
            })
        })
    };
    let scene = scene(answer).await;
    let fixture = &scene.fixture;
    let run_id = scene.run_id;
    fixture
        .append_turn_event(run_id, "agent.turn.started", TARGET_TURN_NUMBER)
        .await;
    // The driver writes the refusal before its cut, and so before the turn's end.
    fixture.insert_event(
        run_id,
        SessionEventType::AgentRunContextWindowExceeded,
        &json!({ "runId": run_id }),
    );
    let turn_failed: SessionEvent = serde_json::from_value(json!({
        "type": "agent.turn.failed",
        "payload": {
            "sessionId": fixture.session_id,
            "runId": run_id,
            "runVersion": 1,
            "turnNumber": TARGET_TURN_NUMBER,
            "origin": "provider",
        },
    }))
    .expect("the test writes the turn's failure");
    append(&fixture.queue.engine, fixture.session_id, &turn_failed).await;
    fixture.set_run_state(
        run_id,
        if is_failure_written {
            "failed"
        } else {
            "stopped"
        },
    );
    // A later lead run that failed for another cause, holding a message the cut takes with it.
    let later_run_id = fixture.insert_run("failed").await;
    let (later_message_id, later_sequence) = fixture
        .insert_sent_message(later_run_id, Form::Words(LATER_WORDS))
        .await;
    fixture
        .insert_checkpoint(later_run_id, later_sequence, 1, epoch_position(0, 1))
        .await;
    if !is_process_up {
        let provider_sessions = &fixture.queue.provider_sessions;
        let binding_id = provider_sessions
            .binding_cursors()
            .current_binding(&fixture.session_id)
            .expect("the lead's binding is open");
        provider_sessions.forget(fixture.session_id);
        provider_sessions
            .binding_cursors()
            .forget_binding(&binding_id);
    }
    if is_failure_written {
        fixture.insert_event(
            run_id,
            SessionEventType::AgentRunFailed,
            &json!({
            "runId": run_id,
            "failureCause": {
                "cause": "contextWindowExceeded",
                "origin": "provider",
                "returnedMessageId": scene.target_message_id,
                "cutFailure": { "cause": "cutRefused", "providerFailureDetail": "turn_running" },
            },
            }),
        );
    }

    if is_recovered {
        let failures = fixture
            .queue
            .recover()
            .await
            .expect("the start's reads run");
        assert!(failures.is_empty(), "{failures:?}");
    }
    let next = fixture.send().await.expect("the send is saved");
    timeout(WAIT, fixture.queue.stop())
        .await
        .expect("the next run starts");

    assert_eq!(scene.rewinds.load(Ordering::SeqCst), 1);
    assert_eq!(
        *scene.rewound_message_ids.lock().expect("unpoisoned"),
        [scene.target_message_id.to_string()]
    );
    let event_types = fixture.event_types();
    let rolled_back: Vec<usize> = event_types
        .iter()
        .enumerate()
        .filter(|(_, event_type)| *event_type == "agent.run.rolledBack")
        .map(|(at, _)| at)
        .collect();
    assert_eq!(
        rolled_back.len(),
        2 * usize::from(is_cut),
        "{event_types:?}"
    );
    for (message_id, is_handed_back) in [
        (scene.target_message_id, is_cut || is_recovered),
        (later_message_id, is_cut),
    ] {
        assert_eq!(
            matches!(
                fixture.stored_state(message_id),
                RecordedQueueItemState::HandedBack { .. }
            ),
            is_handed_back
        );
    }
    // The rollback is written before the next run's start is.
    let next_start = event_types
        .iter()
        .rposition(|event_type| event_type == "agent.run.starting")
        .expect("the next run starts");
    assert!(
        rolled_back.iter().all(|at| *at < next_start),
        "{event_types:?}"
    );
    let next_run_id = fixture
        .stored_item(next)
        .target_run_id
        .expect("the send names its run");
    assert_eq!(scene.calls.starts(), [(next_run_id, next)]);
}
