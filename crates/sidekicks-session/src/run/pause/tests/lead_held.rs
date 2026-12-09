//! A resume while a hold on the session's lead stands, and the wait for a call on a run under way.

use std::sync::atomic::Ordering;

use super::{WaitingMessages, fixture, safe, waiting_message};
use rstest::rstest;
use sidekicks_contracts::run::control::AgentRunResumeRequest;
use sidekicks_contracts::run::state::RunState;
use sidekicks_provider::driver::contract::MockProviderDriver;

// A resume whose read finds the session's lead held answers the run as it stands, its state
// and version unchanged, and asks no driver: the run's row stays as it was and its message waits,
// neither kept nor given back. Killed by reading the held answer as an empty list of messages (the
// driver is resumed with none, which this driver refuses to take), and by writing `running` on a
// held resume (the row and the answer move).
#[rstest]
#[case::paused("paused", RunState::Paused)]
#[case::pausing("pausing", RunState::Pausing)]
#[tokio::test]
async fn a_resume_while_the_lead_is_held_answers_the_runs_state_and_calls_no_driver(
    #[case] stored_state: &str,
    #[case] state: RunState,
) {
    let mut driver = MockProviderDriver::new();
    driver.expect_resume_run().times(0);
    let fixture = fixture(driver, stored_state).await;
    let messages = WaitingMessages {
        is_lead_held: true,
        ..WaitingMessages::holding(waiting_message())
    };

    let resumed = fixture
        .control
        .resume(
            &AgentRunResumeRequest {
                target_run_id: fixture.run_id,
                expected_run_version: safe(1),
            },
            &messages,
        )
        .await
        .expect("a held resume answers");

    assert_eq!(resumed.response.run_id, fixture.run_id);
    assert_eq!(resumed.response.new_state, state);
    assert_eq!(resumed.response.run_version, safe(1));
    assert!(!resumed.is_hold_lost);
    assert_eq!(fixture.run(), (stored_state.to_owned(), 1));
    assert_eq!(messages.waiting.lock().expect("the messages read").len(), 1);
    assert_eq!(messages.kept_messages(), []);
    assert_eq!(messages.releases.load(Ordering::SeqCst), 0);
    assert_eq!(messages.admissions.load(Ordering::SeqCst), 0);
}
