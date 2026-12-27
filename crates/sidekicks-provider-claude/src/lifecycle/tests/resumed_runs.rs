//! What a resume answers of each run it names, the turn of the run in progress a fresh process
//! continues on that run, the resume that starts no process where every run waits, the lead is
//! pausing, or stops, and a held lead's continue on a live process.

use std::sync::Arc;

use sidekicks_contracts::question::QuestionId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::session_control::held_run_continue::{
    ContinueAnswer, ContinueEntry, HeldRunContinue,
};
use sidekicks_provider::driver::session_control::{
    DriverResumeResult, LiveRunResume, OpenTurnResume, ProviderTurnAnswer, ResumeSessionParams,
};
use sidekicks_provider::driver::test_registry::new_run_id;

use crate::session::scripted::channel::ScriptedChannel;
use crate::session::scripted::driver::{ScriptedDriver, resume_params};
use crate::session::transport::user_message::ClaudeWriteDelivery;

// A run started on its own with `open_turns`, as a resume names it.
fn lead_run(run_id: RunId, open_turns: Vec<OpenTurnResume>) -> LiveRunResume {
    LiveRunResume {
        independent_owner: None,
        run_id,
        parent_run_id: None,
        open_turns,
        subagent_id: None,
        role: None,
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

// A held lead's continue whose answers may have reached the live process answers the resume with
// the lead running on, so the continue stays handed and is never sent again, and keeps the lead
// holding the session's turn, the stream reading the continued turn and the answers waiting to be
// taken, since Claude Code may still start the lead's turn with them. Killed by the resume failing
// on that write (the next relaunch would send the answers twice), and by the lead's hold dropped,
// the stream's turn put back or the answers recorded dropped: Claude Code's turn for them would
// then open a fresh run instead of continuing the lead.
#[tokio::test(start_paused = true)]
async fn an_uncertain_continue_write_keeps_the_lead_s_turn_and_its_answers() {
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
    let lead = new_run_id();
    channel.fail_next_user_write(ClaudeWriteDelivery::Indeterminate);

    let resumed = fixture
        .driver
        .resume_session(ResumeSessionParams {
            live_runs: vec![lead_run(lead, vec![open_turn(2)])],
            held_run_continue: Some(HeldRunContinue {
                dispatch: None,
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
        .expect("the continue stands");

    let DriverResumeResult::Resumed { runs, .. } = resumed else {
        panic!("the live process answers the resume: {resumed:?}");
    };
    assert!(
        runs.iter()
            .any(|run| run.run_id == lead && run.turn == ProviderTurnAnswer::StillRunning),
        "{runs:?}"
    );
    let (turn, has_turn_message) = stream.open_turn();
    assert_eq!(turn.map(|turn| turn.run_id), Some(lead));
    assert!(has_turn_message);
    let parts = fixture
        .driver
        .composed_parts()
        .expect("the pieces are composed");
    assert_eq!(
        parts
            .run_start
            .routes
            .lead_run_on(session_id)
            .map(|held| held.run_id),
        Some(lead)
    );
    assert!(
        parts
            .run_start
            .prompts
            .lock()
            .expect("the prompts' lock holds")
            .has_untaken_message(lead)
    );
}
