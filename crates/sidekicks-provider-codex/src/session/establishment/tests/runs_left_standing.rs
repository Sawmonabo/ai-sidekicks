//! The lead runs an adoption by handle leaves as they stand, continuing no turn: a cut turn listed
//! over or stopped, a lead pausing, held on the person or for a helper, and a joined service's.

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_provider::driver::session_control::{LiveRunResume, ProviderTurnAnswer};
use sidekicks_provider::driver::test_registry::new_run_id;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;

use super::adoption::{AdoptionScript, CONTINUATION_TURN, CUT_TURN, adopt, lead_run, turn_ends};
use crate::service::supervisor::test_service::{
    start_scripted_codex_service, start_scripted_joined_service,
};
use crate::session::test_fixture::TestCodexSession;

// The lead still waits on a paused helper. The hook died with the daemon, so only a fresh
// message can wake that helper, while a helper held on an answer stays waiting.
#[rstest]
#[case::listed_completed(
    json!([{"id": CUT_TURN, "items": [], "status": "completed", "completedAt": 1_767_000_000}]),
    RunState::Running,
    true,
    vec![],
    false,
    ProviderTurnAnswer::EndedByProvider,
    true
)]
#[case::interrupted_with_its_end_time(
    json!([{"id": CUT_TURN, "items": [], "status": "interrupted", "completedAt": 1_767_000_000}]),
    RunState::Running,
    true,
    vec![],
    false,
    ProviderTurnAnswer::EndedByProvider,
    true
)]
#[case::pausing(
    json!([{"id": CUT_TURN, "items": [], "status": "interrupted"}]),
    RunState::Pausing,
    true,
    vec![],
    false,
    ProviderTurnAnswer::Gone,
    false
)]
#[case::waiting_for_approval(
    json!([{"id": CUT_TURN, "items": [], "status": "interrupted"}]),
    RunState::WaitingForApproval,
    true,
    vec![],
    false,
    ProviderTurnAnswer::Waiting,
    false
)]
#[case::helper_paused(
    json!([{"id": CUT_TURN, "items": [], "status": "interrupted"}]),
    RunState::Running,
    true,
    vec![RunState::Paused],
    false,
    ProviderTurnAnswer::Waiting,
    false
)]
#[case::helper_waiting_beneath_a_running_helper(
    json!([{"id": CUT_TURN, "items": [], "status": "interrupted"}]),
    RunState::Running,
    true,
    vec![RunState::Running, RunState::WaitingForInput],
    false,
    ProviderTurnAnswer::Waiting,
    false
)]
#[case::paused_with_no_open_turn(
    json!([]),
    RunState::Paused,
    false,
    vec![],
    false,
    ProviderTurnAnswer::Gone,
    false
)]
#[case::joined_service(
    json!([{"id": CUT_TURN, "items": [], "status": "interrupted"}]),
    RunState::Running,
    true,
    vec![],
    true,
    ProviderTurnAnswer::EndedByProvider,
    true
)]
#[tokio::test(start_paused = true)]
async fn no_turn_continues_a_run_the_rows_leave_as_it_stands(
    #[case] listed_turns: Value,
    #[case] lead_state: RunState,
    #[case] is_turn_open: bool,
    #[case] helper_states: Vec<RunState>,
    #[case] is_joined: bool,
    #[case] lead_answer: ProviderTurnAnswer,
    #[case] is_cut_turn_bound: bool,
) {
    let scripted = if is_joined {
        start_scripted_joined_service(Some(test_provider_account_id()))
    } else {
        start_scripted_codex_service()
    };
    let mut session = TestCodexSession::start_on(scripted).await;
    let run_id = new_run_id();
    let mut lead = lead_run(run_id, lead_state);
    if !is_turn_open {
        lead.open_turns.clear();
    }
    let mut live_runs = vec![lead];
    // Each helper beneath the one before, the first beneath the lead.
    let mut helper_run_ids = Vec::new();
    for (depth, helper_state) in helper_states.iter().copied().enumerate() {
        let helper_run_id = new_run_id();
        live_runs.push(LiveRunResume {
            independent_owner: None,
            run_id: helper_run_id,
            parent_run_id: Some(helper_run_ids.last().copied().unwrap_or(run_id)),
            open_turns: Vec::new(),
            subagent_id: Some(
                SubagentId::new(format!("thread-helper-{depth}")).expect("a helper id"),
            ),
            role: None,
            model_id: None,
            is_stopping: false,
            run_state: helper_state,
        });
        helper_run_ids.push(helper_run_id);
    }

    let adoption = adopt(
        &mut session,
        live_runs,
        AdoptionScript::unloaded(
            listed_turns,
            json!({"turn": {"id": CONTINUATION_TURN, "items": [], "status": "inProgress"}}),
        ),
    )
    .await;

    assert_eq!(adoption.turn_starts, Vec::<Value>::new());
    assert_eq!(adoption.answer_of(run_id), lead_answer);
    for (helper_run_id, state) in helper_run_ids.iter().zip(helper_states) {
        let expected = if state == RunState::Paused {
            ProviderTurnAnswer::Gone
        } else {
            ProviderTurnAnswer::Waiting
        };
        assert_eq!(adoption.answer_of(*helper_run_id), expected);
    }
    assert_eq!(turn_ends(&session.engine.calls()), (Vec::new(), Vec::new()));
    let established = adoption.established.expect("the session is established");
    assert_eq!(
        established.record.active_turn_run(CUT_TURN),
        is_cut_turn_bound.then_some(run_id)
    );
    assert!(session.task.run_routes.binding_for(run_id).is_some());
}
