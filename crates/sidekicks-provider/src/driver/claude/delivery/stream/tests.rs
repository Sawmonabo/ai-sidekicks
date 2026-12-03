use crate::driver::claude::session::scripted::held_calls::init;
use crate::driver::claude::session::scripted::{
    SCRIPTED_PROVIDER_SESSION_ID, ScriptedSession, settle,
};
use crate::driver::diagnostics::RecordedEvents;
use crate::port::run_host::test_host::EngineCall;
use crate::run::state_entry::RunStateEntry;
use crate::run::turn_end::TurnOutcome;
use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_std::mutex_lock::lock;

mod exit;
mod file_tool_writes;
mod held_calls;
mod resume;
mod traces;
mod usage;

pub(super) fn result(members: &Value) -> Value {
    let mut frame = json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "result": "done",
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
    });
    if let (Some(frame), Some(members)) = (frame.as_object_mut(), members.as_object()) {
        frame.extend(members.clone());
    }
    frame
}

// An assistant frame calling the tool `tool_name` under `tool_use_id`, the helper `agent_id`'s or,
// with none, the lead's.
pub(super) fn tool_call(
    message_id: &str,
    tool_use_id: &str,
    tool_name: &str,
    agent_id: Option<&str>,
) -> Value {
    let mut frame = json!({
        "type": "assistant",
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
        "message": {
            "id": message_id,
            "role": "assistant",
            "content": [{"type": "tool_use", "id": tool_use_id, "name": tool_name, "input": {}}],
        },
    });
    if let Some(agent_id) = agent_id {
        frame["agent_id"] = json!(agent_id);
    }
    frame
}

// Killed by reading a frame under the run holding the turn when the session's task reaches it: the
// reader releases the hold as it reads the `result`, so the turn's earlier frames would open a run
// of their own, and the lead run would never end.
#[tokio::test(start_paused = true)]
async fn a_turns_frames_stay_its_runs_after_the_reader_released_its_hold() {
    let session = ScriptedSession::new().await;
    let run_id = session.hold_lead_turn("lead");

    session.frame(&init());
    session.frame(&tool_call("message-1", "call-1", "Bash", None));
    session.frame(&result(&json!({})));
    settle().await;

    assert_eq!(session.engine.first_daemon_turn_run(), None);
    assert!(
        session
            .engine
            .calls()
            .contains(&EngineCall::CountStep(run_id))
    );
    assert_eq!(
        session.engine.moves_of_run(run_id),
        [RunStateEntry::Completed {
            intended_close: None
        }]
    );
}

// Killed by delivering the turn end of a run whose end the daemon already wrote, a second end,
// and by writing no turn end for it.
#[tokio::test(start_paused = true)]
async fn a_turn_ending_after_the_daemon_wrote_the_runs_end_writes_only_the_turn_end() {
    let session = ScriptedSession::new().await;
    let run_id = session.hold_lead_turn("lead");
    session.stream.lock().mark_daemon_end(run_id, true, false);

    session.frame(&init());
    session.frame(&result(&json!({})));
    settle().await;

    assert!(
        session
            .engine
            .calls()
            .contains(&EngineCall::RecordTurnEnd(run_id, TurnOutcome::Completed))
    );
    assert_eq!(session.engine.moves_of_run(run_id), []);
}

// Killed by quarantining a `result` whose subtype the census does not list (the `result/` arm of
// `ClaudeWireFrameKind::read` dropped) or that carries none (its bare-`result` arm dropped): the
// run would stay running with nothing holding the turn; by ending it completed or twice; and by
// reporting it on every such frame.
#[rstest]
#[case::unlisted_subtype(
    result(&json!({"subtype": "error_unlisted"})),
    "error_unlisted: done",
    "result/error_unlisted"
)]
#[tokio::test(start_paused = true)]
async fn a_result_of_an_unlisted_subtype_or_none_fails_its_run_once_and_is_reported_once(
    #[case] frame: Value,
    #[case] detail: &str,
    #[case] raw_wire_type: &str,
) {
    let session = ScriptedSession::new().await;
    let run_id = session.hold_lead_turn("lead");
    let recorded = RecordedEvents::default();
    let recording = recorded.record_until_dropped();

    session.frame(&init());
    session.frame(&frame);
    settle().await;
    drop(recording);

    let moves = session.engine.moves_of_run(run_id);
    assert!(
        matches!(
            moves.as_slice(),
            [RunStateEntry::Failed { provider_failure_detail: Some(failed), .. }]
                if failed.as_str() == detail
        ),
        "{moves:?}"
    );
    assert!(!session.start.routes.is_turn_held(session.session_id));
    assert_eq!(
        recorded.field_on("driver.normalize.unmappedWireKind", "raw_wire_type"),
        [raw_wire_type]
    );
}
