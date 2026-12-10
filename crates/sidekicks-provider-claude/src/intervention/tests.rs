use std::sync::Arc;

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageText, QueueItemId};
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::run_control::{
    ApplyInterventionParams, ApplyInterventionResponse, InterruptPayload, InterruptPendingChoice,
    InterventionResultStatus, SteerPayload,
};
use sidekicks_provider::driver::test_registry::new_message_id;
use sidekicks_provider::port::run_host::test_host::EngineCall;
use sidekicks_provider::run::state_entry::RunStateEntry;

use crate::session::scripted::channel::{ScriptedAnswer, ScriptedWrite};
use crate::session::scripted::held_calls::init;
use crate::session::scripted::{SCRIPTED_PROVIDER_SESSION_ID, ScriptedSession, settle};
use crate::session::transport::user_message::ClaudeWriteDelivery;
fn steer(
    run_id: RunId,
    message_id: &QueueItemId,
    text: &str,
    attachments: Vec<ArtifactId>,
    is_priority: bool,
) -> ApplyInterventionParams {
    ApplyInterventionParams::Steer {
        target_run_id: run_id,
        expected_run_version: SafeInt::new(0).expect("zero is a run version"),
        client_idempotency_key: *message_id,
        payload: SteerPayload {
            content: MessageText::new(text.to_owned()).expect("a test message fits"),
            attachments,
            skills: Vec::new(),
            expected_turn_id: None,
            is_priority,
        },
    }
}

fn interrupt(
    run_id: RunId,
    pending: InterruptPendingChoice,
    reorders_waiting: bool,
) -> ApplyInterventionParams {
    ApplyInterventionParams::Interrupt {
        target_run_id: run_id,
        expected_run_version: SafeInt::new(0).expect("zero is a run version"),
        client_idempotency_key: ClientUuid::new(mint_uuid_v7().to_string())
            .expect("a minted UUID is a client key"),
        payload: InterruptPayload {
            pending,
            reorders_waiting,
            reason: None,
        },
    }
}

async fn apply(
    session: &ScriptedSession,
    params: ApplyInterventionParams,
) -> ApplyInterventionResponse {
    session
        .interventions
        .apply_intervention(params)
        .await
        .expect("the intervention applies")
}

// A helper's or a command's `task_started` in the foreground, by the tool call that started it,
// under the helper `parent_task_id` names where one started it.
fn foreground_task_started(
    task_id: &str,
    task_type: &str,
    tool_use_id: &str,
    parent_task_id: Option<&str>,
) -> Value {
    let mut frame = json!({
        "type": "system",
        "subtype": "task_started",
        "task_id": task_id,
        "task_type": task_type,
        "tool_use_id": tool_use_id,
        "is_backgrounded": false,
    });
    if let Some(parent_task_id) = parent_task_id {
        frame["parent_task_id"] = json!(parent_task_id);
    }
    frame
}

// Killed by sending the interrupt after a helper's move was cut mid-write, which would misframe
// it, or by leaving that process running.
#[tokio::test(start_paused = true)]
async fn a_helper_move_cut_mid_write_stops_the_process_in_place_of_the_interrupt() {
    let session = ScriptedSession::new().await;
    let run_id = session.hold_lead_turn("lead");
    session.frame(&foreground_task_started(
        "helper-1",
        "local_agent",
        "call-1",
        None,
    ));
    settle().await;
    session
        .channel
        .answer("background_tasks", ScriptedAnswer::WriteCut);

    let response = apply(
        &session,
        interrupt(run_id, InterruptPendingChoice::NextTurn, false),
    )
    .await;

    let subtypes: Vec<_> = session
        .control_requests_after_start()
        .iter()
        .map(|request| request["subtype"].clone())
        .collect();
    assert_eq!(subtypes, [json!("background_tasks")]);
    assert!(session.channel.writes().contains(&ScriptedWrite::Terminate));
    assert_eq!(response.status, InterventionResultStatus::Applied);
}

// Killed by recording a written message only once its write returns: Claude Code reports it taken
// first, so the report would name no write and the steer would be left waiting forever.
#[tokio::test(start_paused = true)]
async fn a_steer_taken_before_its_write_returns_is_reported_under_its_run() {
    let session = Arc::new(ScriptedSession::new().await);
    let run_id = session.hold_lead_turn("lead");
    let steered = new_message_id();
    let release_write = session.channel.hold_next_user_write();

    let steering = tokio::spawn({
        let session = Arc::clone(&session);
        let params = steer(run_id, &steered, "steer", Vec::new(), false);
        async move { session.interventions.apply_intervention(params).await }
    });
    settle().await;
    session.frame(&json!({
        "type": "command_lifecycle",
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
        "command_uuid": steered.to_string(),
        "state": "started",
    }));
    settle().await;
    release_write.send(()).expect("the write is still held");
    steering
        .await
        .expect("the steer's task ends")
        .expect("the steer is written");

    assert_eq!(session.ports.taken(), [(steered.to_string(), run_id)]);
    assert!(
        !session
            .start
            .prompts
            .lock()
            .expect("the prompts' lock holds")
            .has_untaken_message(run_id)
    );
}

// Killed by an interrupt whose refusal cancel was never written that leaves the run's turn end
// held for the interrupt, a missing `release_daemon_end`: the turn end Claude Code then sends would
// never be delivered.
#[tokio::test(start_paused = true)]
async fn an_interrupt_whose_refusal_cancel_is_unsent_holds_no_turn_end() {
    let session = ScriptedSession::new().await;
    let run_id = session.hold_lead_turn("lead");
    session.request(
        "refusal",
        &json!({
            "subtype": "request_user_dialog",
            "dialog_kind": "refusal_fallback_prompt",
            "payload": {"originalModel": "claude-fable-5", "fallbackModel": "claude-opus-5"},
        }),
    );
    settle().await;
    session
        .channel
        .fail_next_answer(ClaudeWriteDelivery::Unsent);

    let interrupted = session
        .interventions
        .apply_intervention(interrupt(run_id, InterruptPendingChoice::NextTurn, false))
        .await;
    settle().await;

    assert!(interrupted.is_err(), "{interrupted:?}");
    assert!(!session.stream.is_turn_ending_for_interrupt(run_id));
}

// When a Stop meets a turn too long for the window.
#[derive(Clone, Copy, Debug)]
enum StopOrder {
    // Pressed once the failure waits for its cut.
    AfterTheFailureIsKept,
    // Pressed before the too-long `result`, Claude Code answering its interrupt after it.
    BeforeTheResult,
    // The same, with a steer Claude Code starts its own turn for after the `result`, which the
    // interrupt stops.
    BeforeTheResultWithASteer,
    // Pressed before the too-long `result`, Claude Code answering its interrupt before it.
    AnsweredBeforeTheResult,
}

// Whichever order a Stop meets a turn too long for the window in, the turn is cut and the run ends
// once, failed, before the Stop answers. Killed by sending an interrupt the waiting cut already
// carries, by answering the Stop before the run's failure is written, which lets the run engine end
// the run interrupted with no hand-back of the person's words, by ending a too-long turn held for
// the interrupt `interrupted` uncut, by the steer's turn end taking the held failure's place, by
// the steer opening a turn of its own, which the hand-back would read in place of the refused one,
// by a Stop answered before the turn it stopped ends, and by a second end.
#[rstest]
#[case::after_the_failure_is_kept(StopOrder::AfterTheFailureIsKept)]
#[case::before_the_result(StopOrder::BeforeTheResult)]
#[case::before_the_result_with_a_steer(StopOrder::BeforeTheResultWithASteer)]
#[case::answered_before_the_result(StopOrder::AnsweredBeforeTheResult)]
#[tokio::test(start_paused = true)]
async fn a_stop_meeting_a_too_long_turn_answers_once_the_cut_run_failed(#[case] order: StopOrder) {
    let session = Arc::new(ScriptedSession::new().await);
    let run_id = session.hold_lead_turn("lead");
    let (message, steer) = (mint_uuid_v7().to_string(), mint_uuid_v7().to_string());
    session
        .start
        .prompts
        .lock()
        .expect("the prompts' lock holds")
        .record_written(session.session_id, run_id, &message, false);
    session.frame(&command_lifecycle(&message, "started"));
    session.frame(&init());
    settle().await;
    let open_turn_number = session
        .stream
        .open_turn()
        .0
        .and_then(|turn| turn.turn_number)
        .expect("the lead's turn is open and numbered");
    let start_stop = || {
        let session = Arc::clone(&session);
        let params = interrupt(run_id, InterruptPendingChoice::NextTurn, false);
        tokio::spawn(async move { session.interventions.apply_intervention(params).await })
    };
    let (stopping, release_interrupt) = match order {
        StopOrder::AfterTheFailureIsKept => (None, None),
        StopOrder::BeforeTheResult | StopOrder::BeforeTheResultWithASteer => {
            let release_interrupt = session.channel.hold_next_control("interrupt");
            let stopping = start_stop();
            settle().await;
            (Some(stopping), Some(release_interrupt))
        }
        StopOrder::AnsweredBeforeTheResult => {
            let stopping = start_stop();
            settle().await;
            assert!(!stopping.is_finished());
            (Some(stopping), None)
        }
    };
    session.channel.answer(
        "rewind_conversation",
        ScriptedAnswer::Reply(json!({"rewound": true, "removedUserMessageUuids": [message]})),
    );
    let release_cut = session.channel.hold_next_control("rewind_conversation");
    session.frame(&json!({
        "type": "result",
        "subtype": "success",
        "is_error": true,
        "terminal_reason": "prompt_too_long",
        "result": "Prompt is too long",
        "user_message_uuid": message,
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
    }));
    if matches!(order, StopOrder::BeforeTheResultWithASteer) {
        session
            .start
            .prompts
            .lock()
            .expect("the prompts' lock holds")
            .record_written(session.session_id, run_id, &steer, true);
        session.frame(&command_lifecycle(&message, "cancelled"));
        session.frame(&command_lifecycle(&steer, "started"));
        session.frame(&init());
        session.frame(&json!({
            "type": "result",
            "subtype": "error_during_execution",
            "is_error": true,
            "terminal_reason": "aborted_streaming",
            "user_message_uuid": steer,
            "session_id": SCRIPTED_PROVIDER_SESSION_ID,
        }));
    }
    settle().await;
    let stopping = match (stopping, release_interrupt) {
        (Some(stopping), Some(release_interrupt)) => {
            release_interrupt.send(()).unwrap_or(());
            stopping
        }
        (Some(stopping), None) => stopping,
        (None, _) => start_stop(),
    };
    settle().await;
    assert!(!stopping.is_finished());
    assert_eq!(session.engine.moves_of_run(run_id), []);
    release_cut.send(()).unwrap_or(());
    let response = stopping
        .await
        .expect("the Stop's task ends")
        .expect("the Stop applies");

    // The context reads the turn's end and the landed cut ask for are no stop.
    let stops: Vec<_> = session
        .control_requests_after_start()
        .iter()
        .map(|request| request["subtype"].clone())
        .filter(|subtype| *subtype != "get_context_usage")
        .collect();
    let expected_stops = match order {
        StopOrder::AfterTheFailureIsKept => vec![json!("rewind_conversation")],
        StopOrder::BeforeTheResult
        | StopOrder::BeforeTheResultWithASteer
        | StopOrder::AnsweredBeforeTheResult => {
            vec![json!("interrupt"), json!("rewind_conversation")]
        }
    };
    assert_eq!(stops, expected_stops);
    assert_eq!(response.status, InterventionResultStatus::Applied);
    let moves = session.engine.moves_of_run(run_id);
    assert!(
        matches!(moves.as_slice(), [RunStateEntry::Failed { .. }]),
        "{moves:?}"
    );
    // The steer rides the refused turn, so the hand-back reading that turn takes both messages.
    let steered: Vec<_> = session
        .engine
        .deliveries()
        .into_iter()
        .filter(|delivery| delivery.kind == "turnSteered")
        .map(|delivery| delivery.steered_turn_number)
        .collect();
    let turn_starts = session
        .engine
        .calls()
        .into_iter()
        .filter(|call| matches!(call, EngineCall::StartTurn(started, _) if *started == run_id))
        .count();
    assert_eq!(turn_starts, 1);
    if matches!(order, StopOrder::BeforeTheResultWithASteer) {
        assert_eq!(steered, [Some(open_turn_number)]);
    }
}

// Claude Code's report that the command `command_uuid` reached `state`.
fn command_lifecycle(command_uuid: &str, state: &str) -> Value {
    json!({
        "type": "command_lifecycle",
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
        "command_uuid": command_uuid,
        "state": state,
    })
}
