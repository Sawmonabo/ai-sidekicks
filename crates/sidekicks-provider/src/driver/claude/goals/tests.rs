use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::task::JoinHandle;

use futures::FutureExt;
use rstest::rstest;

use super::degraded;
use crate::driver::claude::goals::endings::GoalEndingInput;
use crate::driver::claude::goals::records::tests::record;
use crate::driver::claude::session::scripted::{
    SCRIPTED_PROVIDER_SESSION_ID, ScriptedSession, settle,
};
use crate::driver::claude::session::transport::CLAUDE_REQUEST_DEADLINE;
use crate::driver::claude::session::transport::declarations::ClaudeHandshakeDeclaration;
use crate::driver::contract::error::DriverError;
use crate::driver::session_control::DriverGoalResult;
// A live session whose handshake lists `/goal`.
async fn goal_session() -> Arc<ScriptedSession> {
    let session = ScriptedSession::new().await;
    session.start.handshakes.observe_handshake_declaration(
        session.session_id,
        &session.live.provider_session_id,
        ClaudeHandshakeDeclaration {
            slash_commands: vec!["goal".to_owned()],
            ..ClaudeHandshakeDeclaration::default()
        },
    );
    Arc::new(session)
}

// Sets the goal `ship it` on the session, in a task of its own.
fn set_goal(session: &Arc<ScriptedSession>) -> JoinHandle<Result<DriverGoalResult, DriverError>> {
    let session = Arc::clone(session);
    tokio::spawn(async move {
        session
            .parts
            .establishment
            .task_services
            .goals
            .send(
                session.session_id,
                Some(&session.live),
                &session.parts.run_controls,
                Some("ship it"),
            )
            .await
    })
}

// The set's answer, bounded past the request deadline so a set that never answers fails.
async fn answer(setting: JoinHandle<Result<DriverGoalResult, DriverError>>) -> DriverGoalResult {
    tokio::time::timeout(Duration::from_secs(600), setting)
        .await
        .expect("the set answers")
        .expect("the set's task ends")
        .expect("the goal is written")
}

// The uuid of the one user frame written, the goal command unmarked, as the person's own.
fn written_goal(session: &ScriptedSession) -> String {
    let frames = session.channel.user_frames();
    assert_eq!(frames.len(), 1, "one user frame is written: {frames:?}");
    let frame = &frames[0];
    assert_eq!(frame["message"]["content"], "/goal ship it");
    assert_eq!(frame.get("client_composed"), None);
    frame["uuid"]
        .as_str()
        .expect("the frame carries its uuid")
        .to_owned()
}

fn command_lifecycle(command_uuid: &str, state: &str) -> Value {
    json!({
        "type": "command_lifecycle",
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
        "command_uuid": command_uuid,
        "state": state,
    })
}

fn result(text: &str) -> Value {
    json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "result": text,
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
    })
}

fn local_command_output(content: &str) -> Value {
    json!({
        "type": "system",
        "subtype": "local_command_output",
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
        "content": content,
    })
}

// Sets `ship it` while the lead works and lets Claude Code start it, give no answer within
// the request deadline, then start the bare `/goal` written after it; answers the set's task.
async fn set_goal_unanswered(
    session: &Arc<ScriptedSession>,
) -> JoinHandle<Result<DriverGoalResult, DriverError>> {
    session.hold_lead_turn("lead");
    let setting = set_goal(session);
    settle().await;
    let message_uuid = written_goal(session);
    session.frame(&command_lifecycle(&message_uuid, "started"));
    tokio::time::sleep(CLAUDE_REQUEST_DEADLINE + Duration::from_secs(1)).await;
    let frames = session.channel.user_frames();
    assert_eq!(frames.len(), 2, "the goal is read back: {frames:?}");
    assert_eq!(frames[1]["message"]["content"], "/goal");
    let read_back_uuid = frames[1]["uuid"]
        .as_str()
        .expect("the read-back carries its uuid");
    session.frame(&command_lifecycle(read_back_uuid, "started"));
    setting
}

// With no goal held before, a read-back showing none is `Applied` only where the conversation
// file recorded the goal set after the command: Claude Code set it and met it before the
// read-back ran. Killed by answering `Degraded` whenever the read-back shows the goal before,
// and by reading a set recorded before the command as this one's.
#[rstest]
#[case::recorded_after_the_command(Some(false), DriverGoalResult::Applied {})]
#[case::recorded_before_the_command(Some(true), degraded())]
#[tokio::test(start_paused = true)]
async fn an_unanswered_goal_met_before_the_read_back_is_applied_where_recorded_set(
    #[case] recorded_set_before: Option<bool>,
    #[case] expected: DriverGoalResult,
) {
    let session = goal_session().await;
    let endings = Arc::clone(&session.parts.establishment.task_services.goal_endings);
    let record_set = || {
        endings.classify(
            session.session_id,
            session.live.agent_id,
            GoalEndingInput::Record(&record(false, false, true, Some("ship it"))),
        );
        endings.classify(
            session.session_id,
            session.live.agent_id,
            GoalEndingInput::Record(&record(true, false, false, Some("ship it"))),
        );
    };
    if recorded_set_before == Some(true) {
        record_set();
    }
    let setting = set_goal_unanswered(&session).await;
    if recorded_set_before == Some(false) {
        record_set();
    }

    session.frame(&local_command_output("No goal set"));

    assert_eq!(answer(setting).await, expected);
}
