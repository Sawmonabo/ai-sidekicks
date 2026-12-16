//! Lead runs whose turn the end of the daemon's own service cut, continued in one turn of Codex's
//! continuation words as the conversation is adopted by its handle: the turn bound, a pausing
//! lead's marked to pause, and a continuation Codex refuses answering the run gone.

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::run::state::RunState;
use sidekicks_provider::driver::session_control::{DriverResumeResult, ProviderTurnAnswer};
use sidekicks_provider::driver::test_registry::new_run_id;

use super::adoption::{
    ADOPTED_THREAD, AdoptionScript, CONTINUATION_TURN, CUT_TURN, REFRESHED_THREAD, ROOT_TURN,
    adopt, cut_turn_end, lead_run, turn_ends,
};
use crate::session::test_fixture::TestCodexSession;

// A running lead whose turn the end of the daemon's own service cut, listed interrupted with no end
// time or not listed at all, continues in one turn carrying Codex's own continuation words: the
// cut turn ends in the log as the daemon's restart interrupted it, the new turn is the run's and
// the cut one is not, and the run answers still running. Killed by `Gone` kept (no turn sent), by
// the cut turn left bound (its listed end would end the run), by the cut turn left open in the log
// (a later restart binds it), by its end written as Codex's (the run ends), by a message id sent,
// and by the cut turn's own id sent as the root.
#[rstest]
#[case::listed_interrupted(
    json!([{"id": CUT_TURN, "items": [], "status": "interrupted", "rootTurnId": ROOT_TURN}]),
    Some(ROOT_TURN),
    false
)]
#[case::unlisted_on_loaded_thread(json!([]), None, true)]
#[tokio::test(start_paused = true)]
async fn a_lead_run_its_services_end_cut_continues_in_one_turn_of_codexs_words(
    #[case] listed_turns: Value,
    #[case] root_turn_id: Option<&str>,
    #[case] is_loaded: bool,
) {
    let mut session = TestCodexSession::start().await;
    let run_id = new_run_id();

    let adoption = adopt(
        &mut session,
        vec![lead_run(run_id, RunState::Running)],
        AdoptionScript {
            is_loaded,
            ..AdoptionScript::unloaded(
                listed_turns,
                json!({"turn": {"id": CONTINUATION_TURN, "items": [], "status": "inProgress"}}),
            )
        },
    )
    .await;

    let [turn_start] = adoption.turn_starts.as_slice() else {
        panic!("one turn is sent: {:?}", adoption.turn_starts);
    };
    let params = &turn_start["params"];
    let expected = if is_loaded {
        REFRESHED_THREAD
    } else {
        ADOPTED_THREAD
    };
    assert_eq!(params["threadId"], expected);
    let DriverResumeResult::Resumed { resume_handle, .. } = &adoption.result else {
        panic!("the continuation has a resume handle");
    };
    assert_eq!(resume_handle.as_str(), expected);
    assert_eq!(
        params["input"][0]["text"],
        "The server restarted and interrupted the previous turn. Continue the unfinished work \
         from the saved conversation. Check the current state before repeating actions that may \
         already have completed."
    );
    assert_eq!(params["turnTrigger"], "daemon_recovery");
    assert_eq!(
        params.get("rootTurnId").and_then(Value::as_str),
        root_turn_id
    );
    assert!(params["collaborationMode"].is_object());
    assert!(params["environments"].is_array());
    assert_eq!(params.get("clientUserMessageId"), None);
    assert_eq!(
        turn_ends(&session.engine.calls()),
        (vec![cut_turn_end(run_id)], Vec::new())
    );
    assert_eq!(adoption.answer_of(run_id), ProviderTurnAnswer::StillRunning);
    let established = adoption.established.expect("the session is established");
    assert_eq!(
        established.record.active_turn_run(CONTINUATION_TURN),
        Some(run_id)
    );
    assert_eq!(established.record.active_turn_run(CUT_TURN), None);
    assert!(session.task.run_routes.binding_for(run_id).is_some());
}
