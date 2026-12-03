//! What a resume answers of each run it names, the turn of the run in progress a fresh process
//! continues on that run, the resume that starts no process where every run waits, the lead is
//! pausing, or stops, and a held lead's continue on a live process.

use std::sync::Arc;

use crate::driver::claude::session::scripted::channel::ScriptedChannel;
use crate::driver::claude::session::scripted::driver::{ScriptedDriver, resume_params};
use crate::driver::claude::session::transport::user_message::ClaudeWriteDelivery;
use crate::driver::session_control::held_run_continue::{
    ContinueAnswer, ContinueEntry, HeldRunContinue,
};
use crate::driver::session_control::{
    LiveRunResume, OpenTurnResume, ProviderTurnAnswer, ResumeSessionParams, ResumedRunAnswer,
};
use crate::driver::test_registry::new_run_id;
use futures::FutureExt as _;
use rstest::rstest;
use sidekicks_contracts::question::QuestionId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
// A run started on its own with `open_turns`, as a resume names it.
fn lead_run(run_id: RunId, open_turns: Vec<OpenTurnResume>) -> LiveRunResume {
    LiveRunResume {
        run_id,
        parent_run_id: None,
        open_turns,
        subagent_id: None,
        model_id: None,
        is_stopping: false,
        run_state: RunState::Running,
    }
}

// A helper's run started beneath `parent_run_id`, its turn 1 open.
fn helper_run(run_id: RunId, parent_run_id: RunId) -> LiveRunResume {
    LiveRunResume {
        run_id,
        parent_run_id: Some(parent_run_id),
        open_turns: vec![open_turn(1)],
        subagent_id: Some(SubagentId::new("helper-1".to_owned()).expect("a helper id fits")),
        model_id: None,
        is_stopping: false,
        run_state: RunState::Running,
    }
}

// Turn `turn_number`, started and not ended.
fn open_turn(turn_number: u64) -> OpenTurnResume {
    OpenTurnResume {
        turn_number: SafeInt::<1>::new(turn_number).expect("a turn number"),
        provider_turn_id: Some(
            ProviderTurnId::new(format!("turn-{turn_number}")).expect("a turn id fits"),
        ),
        started_event_id: FreeFormText::new(mint_uuid_v7().to_string()).expect("an event id fits"),
    }
}

fn answer(run_id: RunId, turn: ProviderTurnAnswer) -> ResumedRunAnswer {
    ResumedRunAnswer { run_id, turn }
}

// A held lead's continue whose message the live process never took leaves the stream reading the
// turn it read before and the lead with no steer waiting, whether the write surely failed or may
// have reached the process. Killed by the continued turn left open on the failed write, and by the
// answers not recorded dropped after a write that may have reached the process (the lead would
// read as owed a turn for them).
#[rstest]
#[case::indeterminate(ClaudeWriteDelivery::Indeterminate)]
#[tokio::test(start_paused = true)]
async fn a_failed_continue_write_leaves_the_stream_s_turn_as_it_was(
    #[case] delivery: ClaudeWriteDelivery,
) {
    let fixture = ScriptedDriver::new();
    let channel = Arc::new(ScriptedChannel::default());
    let session_id = fixture
        .closed_session_resumed_on(Arc::clone(&channel))
        .await;
    let params = resume_params(session_id);
    fixture
        .driver
        .restart_session(params.clone())
        .await
        .expect("the restart answers");
    fixture.next_start().await;
    let stream = fixture
        .driver
        .composed_parts()
        .expect("the pieces are composed")
        .establishment
        .streams
        .get(session_id)
        .expect("the live session has a stream");
    let before = stream.open_turn();
    let lead = new_run_id();
    channel.fail_next_user_write(delivery);

    fixture
        .driver
        .resume_session(ResumeSessionParams {
            live_runs: vec![lead_run(lead, vec![open_turn(2)])],
            held_run_continue: Some(HeldRunContinue {
                lead_run_id: lead,
                entries: vec![ContinueEntry {
                    run_id: lead,
                    subagent_id: None,
                    answer: ContinueAnswer::Question {
                        question_id: QuestionId::try_from(mint_uuid_v7())
                            .expect("a minted UUID is a question's id"),
                        question: "Which branch?".to_owned(),
                        answer: "main".to_owned(),
                    },
                }],
                missed_fires: Vec::new(),
            }),
            ..params
        })
        .await
        .expect_err("the continue's write fails");

    assert_eq!(stream.open_turn(), before);
    let parts = fixture
        .driver
        .composed_parts()
        .expect("the pieces are composed");
    assert!(
        !parts
            .run_start
            .prompts
            .lock()
            .expect("the prompts' lock holds")
            .has_untaken_steer(lead)
    );
}
