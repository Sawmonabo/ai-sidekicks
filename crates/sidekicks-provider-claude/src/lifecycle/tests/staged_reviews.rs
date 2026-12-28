//! A staged review reached through the driver: Claude Code's review run as the queue's run, apart
//! from the session's process, in its level's own mode and on a channel of its own, its command
//! stopped and moved on that process.

use std::pin::pin;
use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::session::controls::methods::SessionReviewTarget;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::bounded_poll::poll_until;
use sidekicks_provider::driver::contract::params_and_results::RunOpeningItem;
use sidekicks_provider::driver::test_registry::new_run_id;
use sidekicks_provider::port::running_command_publisher::{
    CommandStopCause, RunningCommandStart, StopCommandParams,
};
use sidekicks_provider::port::usage_sink::MeteredUsageOwner;
use sidekicks_workspace::git::process::test_git_runner;
use sidekicks_workspace::git::process::test_repository::make_test_repository;

use super::session_controls::{one_turn_outcome, one_turn_reply, opus_spend};
use super::start_params;
use crate::run::routes::ClaudeBoundRun;
use crate::session::scripted::binding_id;
use crate::session::scripted::channel::{ScriptedAnswer, ScriptedChannel};
use crate::session::scripted::driver::ScriptedDriver;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::spawn::launch::initialize_reply::read_claude_initialize_declaration;
use crate::spawn::launch::one_turn::ClaudeOneTurnReply;

// Lets the session's process run Claude Code's `code-review` skill.
fn offer_review_skill(fixture: &ScriptedDriver, session_id: SessionId) {
    let parts = fixture.driver.composed_parts().expect("composed");
    let live = parts
        .slots()
        .live_session(session_id)
        .expect("the session is live");
    live.commands.initialize(
        crate::spawn::launch::initialize_reply::read_claude_initialize_declaration(Some(
            &serde_json::value::to_raw_value(&serde_json::json!({
                 "commands": [{"name":"code-review", "builtin":true}]
            }))
            .expect("Claude declares its builtin"),
        ))
        .commands,
    );
}

// Killed by the review's turn recorded on the review's own task, which nothing waits for: the
// daemon's stop would end the runtime under the turn and its spend row would be lost.
#[tokio::test]
async fn the_stop_waits_out_a_staged_review_mid_turn_and_its_spend_is_recorded() {
    let fixture = ScriptedDriver::new();
    make_test_repository(&test_git_runner(), fixture.folder.path(), "work").await;
    fixture.register_running_commands();
    let session_id = fixture.create(&Arc::new(ScriptedChannel::default())).await;
    offer_review_skill(&fixture, session_id);
    let staged = serde_json::value::to_raw_value(&json!({
        "commands": [{"name": "code-review", "builtin": true}]
    }))
    .expect("the staged process declares its commands");
    fixture
        .starts
        .script_initialize(read_claude_initialize_declaration(Some(&staged)));
    let reported = ClaudeOneTurnReply {
        provider_message_id: Some("review".to_owned()),
        ..one_turn_reply("Nothing to change.")
    };
    let release = fixture
        .starts
        .script_one_turn_until_released(one_turn_outcome(
            reported,
            Some(opus_spend(&[(1_000, 500)], None)),
        ));
    let run_id = new_run_id();
    let mut params = start_params(&fixture, session_id, run_id);
    params.opening.item = RunOpeningItem::Review {
        target: SessionReviewTarget::Staged,
    };
    fixture
        .driver
        .start_run(params)
        .await
        .expect("the review starts");
    poll_until(
        || fixture.starts.take_one_turn_modes(),
        |turns| !turns.is_empty(),
    )
    .await;

    let parts = fixture.driver.composed_parts().expect("composed");
    let mut stop_waits = pin!(parts.session_controls.wait_for_recorded_turns());
    assert!(
        futures::poll!(stop_waits.as_mut()).is_pending(),
        "the stop waits for the review's turn"
    );
    release.send(()).expect("the turn waits for its release");
    stop_waits.await;

    let metered: Vec<_> = (fixture.usage.metered().into_iter())
        .map(|metered| (metered.owner, metered.delta.axis_deltas.input))
        .collect();
    assert_eq!(metered, [(MeteredUsageOwner::Run, Some(1_000))]);
}

// A staged review's run, on a binding of its own.
fn review_run() -> ClaudeBoundRun {
    ClaudeBoundRun {
        run_id: new_run_id(),
        binding_id: binding_id("review"),
    }
}

// Killed by a stop or a move of a staged review's command sent to the session's own process,
// which holds no such task, and by a stop that leaves the review's turn untold.
#[tokio::test]
async fn a_staged_reviews_command_is_stopped_and_moved_on_the_reviews_own_process() {
    let fixture = ScriptedDriver::new();
    fixture.register_running_commands();
    let session_process = Arc::new(ScriptedChannel::default());
    let session_id = fixture.create(&session_process).await;
    let parts = fixture.driver.composed_parts().expect("composed");
    let live = parts
        .slots()
        .live_session(session_id)
        .expect("the session is live");
    let (_legs, review_channel) = parts
        .session_controls
        .compose_review_legs(&live, review_run(), fixture.work.clone(), None)
        .await
        .expect("the review's legs compose");
    let review_channel = review_channel.expect("the review has a channel of its own");
    let review = review_channel.apart_run().expect("the review's commands");
    let review_process = Arc::new(ScriptedChannel::default());
    review_process.answer(
        "background_tasks",
        ScriptedAnswer::Reply(json!({"backgrounded": true})),
    );
    review.serve(Arc::clone(&review_process) as Arc<dyn ClaudeProcessChannel>);
    review.read_frame(
        "assistant",
        &json!({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "id": "call-1", "name": "Bash", "input": {"command": "sleep 60"}},
        ]}})
        .to_string(),
    );
    for task_id in ["task-1", "task-2"] {
        review.read_frame(
            "system/task_started",
            &json!({"type": "system", "subtype": "task_started", "task_id": task_id,
                "task_type": "local_bash", "tool_use_id": "call-1"})
            .to_string(),
        );
    }
    let held = parts
        .run_controls
        .command_channels
        .apart_command(session_id, "task-1", |_| true)
        .expect("the review holds the foreground task");
    let moved = parts
        .run_controls
        .move_command_to_background(&RunningCommandStart::from(&held.command.start))
        .await
        .expect("the move is answered");
    parts
        .run_controls
        .stop_command(&StopCommandParams {
            command: RunningCommandStart::from(&held.command.start),
            cause: CommandStopCause::Person,
        })
        .await
        .expect("the review's process acknowledges the stop");

    assert!(moved);
    assert!(!session_process.control_requests().iter().any(|request| {
        ["background_tasks", "stop_task"].contains(&request["subtype"].as_str().unwrap_or_default())
    }));
    let requests = review_process.control_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["subtype"], "background_tasks");
    assert_eq!(requests[0]["tool_use_id"], "call-1");
    assert_eq!(requests[1]["subtype"], "stop_task");
    assert_eq!(requests[1]["task_id"], "task-1");
    let told = review_process.user_frames();
    assert_eq!(told.len(), 1);
    assert!(told[0].to_string().contains("The user stopped `sleep 60`."));
    review.end();
    review_channel
        .close()
        .await
        .expect("the review's channel is removed");
}
