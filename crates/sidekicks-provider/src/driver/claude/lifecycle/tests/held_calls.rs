use std::sync::Arc;

use rstest::rstest;
use serde_json::{Map, json};
use sidekicks_contracts::event::declared_variants::ToolCallEndCause;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::PathRules;

use crate::bounded_poll::poll_until;
use crate::driver::claude::run::routes::ClaudeTurnOpener;
use crate::driver::claude::session::scripted::channel::{
    ScriptedAnswer, ScriptedChannel, ScriptedWrite,
};
use crate::driver::claude::session::scripted::driver::ScriptedDriver;
use crate::driver::claude::session::scripted::held_calls::{
    Ending, closes, export_calls, held_call, helper_started, init, logged_held_calls, record,
    stand_in, write_kept_files,
};
use crate::driver::claude::session::scripted::starts::ScriptedStartRecord;
use crate::driver::claude::session::scripted::{
    SCRIPTED_PROVIDER_SESSION_ID, binding_id, hand_scripted_frame, settle,
};
use crate::driver::claude::spawn::environment::claude_config_folder;
use crate::driver::session_control::{CloseSessionParams, SessionCloseCause};
use crate::driver::test_registry::new_run_id;

mod resting_close;
mod undo;

/// The conversation a resting session's stored leg names.
const STORED_CONVERSATION: &str = "0190a5d2-7c1e-7d3a-9b2f-4c8e6a1f3b5d";

/// How a call ends with its process.
const ENDED_WITH_THE_PROCESS: Ending = Ending::Failed(Some(ToolCallEndCause::ProcessExit));

/// A live session of `fixture`'s driver on `channel` whose process holds each of `calls`, a call
/// and its task, in the background, all opened by one lead run on `lead`; the log answers each
/// open. Answers the session, the run and the process's start.
pub(super) async fn holding_session(
    fixture: &ScriptedDriver,
    channel: &Arc<ScriptedChannel>,
    calls: &[(&str, &str)],
) -> (SessionId, RunId, ScriptedStartRecord) {
    let session_id = fixture.create(channel).await;
    let start = fixture.next_start().await;
    let routes = &fixture
        .driver
        .composed_parts()
        .expect("composed")
        .run_start
        .routes;
    let run_id = new_run_id();
    routes
        .hold_turn(
            run_id,
            session_id,
            binding_id("lead"),
            ClaudeTurnOpener::Daemon,
        )
        .expect("the session's turn is free");
    let call_ids: Vec<&str> = calls.iter().map(|(call_id, _)| *call_id).collect();
    let mut frames = vec![init(), export_calls(&call_ids)];
    frames.extend(
        calls
            .iter()
            .map(|(call_id, task_id)| helper_started(task_id, "mcp_task", call_id)),
    );
    frames.extend(
        call_ids
            .iter()
            .map(|call_id| stand_in(call_id, "Running in the background")),
    );
    for frame in &frames {
        hand_scripted_frame(&*start.listener, routes, session_id, frame);
    }
    settle().await;
    let logged = calls
        .iter()
        .map(|(call_id, task_id)| held_call(call_id, task_id, (run_id, "lead"), None, None))
        .collect();
    fixture
        .services
        .ports
        .held_tool_calls
        .register(logged_held_calls(logged, &fixture.engine))
        .expect("the read registers once");
    (session_id, run_id, start)
}

/// Writes the record of `call_id`, of the task `task_id`, beside the conversation `session_id`'s
/// live process runs.
pub(super) fn keep_record(
    fixture: &ScriptedDriver,
    session_id: SessionId,
    call_id: &str,
    task_id: &str,
) {
    let live = fixture
        .driver
        .composed_parts()
        .expect("composed")
        .slots()
        .live_session(session_id)
        .expect("the session is live");
    let config_folder =
        claude_config_folder(&live.spawn_bound_legs.spawn_environment, PathRules::NATIVE)
            .expect("the scripted session's home is known");
    let record_file = format!("mcp-task-{task_id}.meta.json");
    write_kept_files(
        &config_folder,
        &live.provider_session_id,
        &[(record_file.as_str(), record(call_id))],
    );
}

/// The `stop_task` requests written to `channel`, each by the task it names.
pub(super) fn stopped_tasks(channel: &ScriptedChannel) -> Vec<String> {
    channel
        .control_requests()
        .into_iter()
        .filter(|request| request["subtype"] == "stop_task")
        .map(|request| request["task_id"].as_str().expect("a task id").to_owned())
        .collect()
}

// Each close the run engine recorded on `fixture`, by call, how it ended and its body.
fn closed_calls(fixture: &ScriptedDriver) -> Vec<(String, Ending, Option<String>)> {
    closes(fixture.engine.deliveries())
        .into_iter()
        .map(|close| (close.tool_call_id, close.ending, close.content))
        .collect()
}

/// How a person's close of a session holding a surviving task meets the task's stop.
#[derive(Clone, Copy, Debug)]
enum PersonsClose {
    /// Claude Code takes the stop and reports the task stopped.
    StopAnswered,
    /// The daemon's stop began before the person's close.
    UnderTheDaemonStop,
    /// Claude Code never answers the stop.
    StopUnanswered,
}

// Fails when a person's close leaves a surviving task running on its server, stops a call that
// ended with its process, stops it once the channel closed or not at a close racing the daemon's
// stop, or fails when the stop goes unanswered. Mutations: the send dropped (no `stop_task`,
// call-A reads `processExit` once the stop is answered); a send for every held call (task-B
// stopped); the send after `close_channel` (nothing written while the close is held); the send
// gated on the stop flag (none under the daemon's stop); an unanswered stop failing the close.
#[rstest]
#[case::stop_answered(PersonsClose::StopAnswered)]
#[case::under_the_daemon_stop(PersonsClose::UnderTheDaemonStop)]
#[case::stop_unanswered(PersonsClose::StopUnanswered)]
#[tokio::test(start_paused = true)]
async fn a_persons_close_stops_each_surviving_task_before_its_process_ends(
    #[case] persons_close: PersonsClose,
) {
    let fixture = ScriptedDriver::new();
    let channel = Arc::new(ScriptedChannel::default());
    let (session_id, _, start) = holding_session(
        &fixture,
        &channel,
        &[("call-A", "task-A"), ("call-B", "task-B")],
    )
    .await;
    keep_record(&fixture, session_id, "call-A", "task-A");
    let parts = fixture.driver.composed_parts().expect("composed");
    match persons_close {
        PersonsClose::StopAnswered => {}
        PersonsClose::UnderTheDaemonStop => parts.restarts.stop(),
        PersonsClose::StopUnanswered => channel.answer("stop_task", ScriptedAnswer::Deadline),
    }
    let release = channel.hold_next_close();

    let close = fixture.driver.close_session(CloseSessionParams {
        session_id,
        cause: SessionCloseCause::Person,
    });
    let while_held = async {
        poll_until(
            || channel.writes(),
            |writes| writes.contains(&ScriptedWrite::Terminate),
        )
        .await;
        assert_eq!(stopped_tasks(&channel), ["task-A"]);
        if !matches!(persons_close, PersonsClose::StopUnanswered) {
            hand_scripted_frame(
                &*start.listener,
                &parts.run_start.routes,
                session_id,
                &json!({
                    "type": "system",
                    "subtype": "task_notification",
                    "session_id": SCRIPTED_PROVIDER_SESSION_ID,
                    "task_id": "task-A",
                    "tool_use_id": "call-A",
                    "status": "stopped",
                }),
            );
            settle().await;
        }
        release.send(()).expect("the close is held");
    };
    let (closed, ()) = tokio::join!(close, while_held);
    closed.expect("the session closes");
    settle().await;

    let stopped = (
        "call-A".to_owned(),
        Ending::Failed(Some(ToolCallEndCause::Stopped)),
        None,
    );
    let ended = |call_id: &str| (call_id.to_owned(), ENDED_WITH_THE_PROCESS, None);
    let expected: Vec<(String, Ending, Option<String>)> = match persons_close {
        PersonsClose::StopAnswered => vec![stopped, ended("call-B")],
        PersonsClose::UnderTheDaemonStop => vec![stopped],
        PersonsClose::StopUnanswered => vec![ended("call-B"), ended("call-A")],
    };
    assert_eq!(closed_calls(&fixture), expected);
}
