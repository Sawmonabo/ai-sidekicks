//! A cut lead run on a service the daemon only joined, where Codex continued the cut turn itself:
//! its continuation held as the run's turn, running or ended, and none read outside the cut chain.

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::run::state::RunState;
use sidekicks_provider::driver::session_control::ProviderTurnAnswer;
use sidekicks_provider::driver::test_registry::new_run_id;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;

use super::adoption::{
    AdoptionScript, CONTINUATION_TURN, CUT_TURN, OTHER_ROOT_TURN, adopt, cut_turn_listed, lead_run,
    page_turn, turn_ends,
};
use crate::service::supervisor::test_service::start_scripted_joined_service;
use crate::session::test_fixture::TestCodexSession;

// No continuation is read where the joined service's newest turn is the cut turn itself, or a turn
// of another chain: the run answers as Codex's listing has it, its cut turn bound, with no end
// written. Killed by a continuation told apart without its root, and by the cut turn ended with
// no continuation.
#[rstest]
#[case::the_cut_turn(cut_turn_listed())]
#[case::another_chain(page_turn(CONTINUATION_TURN, "inProgress", OTHER_ROOT_TURN))]
#[tokio::test(start_paused = true)]
async fn a_joined_services_newest_turn_outside_the_cut_chain_continues_nothing(
    #[case] newest_turn: Value,
) {
    let service = start_scripted_joined_service(Some(test_provider_account_id()));
    let mut session = TestCodexSession::start_on(service).await;
    let run_id = new_run_id();

    let adoption = adopt(
        &mut session,
        vec![lead_run(run_id, RunState::Running)],
        AdoptionScript::loaded_active(json!([cut_turn_listed()]), newest_turn),
    )
    .await;

    assert_eq!(
        adoption.answer_of(run_id),
        ProviderTurnAnswer::EndedByProvider
    );
    assert_eq!(turn_ends(&session.engine.calls()), (Vec::new(), Vec::new()));
    let established = adoption.established.expect("the session is established");
    assert_eq!(established.record.active_turn_run(CUT_TURN), Some(run_id));
    assert_eq!(established.record.active_turn_run(CONTINUATION_TURN), None);
}
