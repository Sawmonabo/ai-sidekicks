use serde_json::{Value, json};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageText, QueueItemId};
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_std::mutex_lock::lock;
use std::sync::Arc;

use crate::driver::claude::session::scripted::channel::{ScriptedAnswer, ScriptedWrite};
use crate::driver::claude::session::scripted::{
    SCRIPTED_PROVIDER_SESSION_ID, ScriptedSession, settle,
};
use crate::driver::claude::session::transport::user_message::ClaudeWriteDelivery;
use crate::driver::run_control::{
    ApplyInterventionParams, ApplyInterventionResponse, InterruptPayload, InterruptPendingChoice,
    InterventionResultStatus, SteerPayload,
};
use crate::driver::test_registry::new_message_id;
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
            .has_untaken_steer(run_id)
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
