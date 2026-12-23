use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::event::declared_variants::ToolCallEndCause;
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::run::control::RunFailureCategory;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::test_registry::new_run_id;
use sidekicks_provider::port::run_host::test_host::EngineCall;
use sidekicks_provider::run::state_entry::{RunStateEntry, RunStateReport};

use super::{result, tool_call};
use crate::delivery::mcp_tasks::restore::ClaudeKeptCallsSource;
use crate::run::routes::ClaudeTurnOpener;
use crate::session::scripted::channel::{ScriptedChannel, ScriptedWrite};
use crate::session::scripted::driver::{ScriptedDriver, resume_params};
use crate::session::scripted::held_calls::{
    Ending, closes, held_call, helper_started, init, record, registered, write_kept_files,
};
use crate::session::scripted::{
    SCRIPTED_PROVIDER_SESSION_ID, ScriptedSession, binding_id, hand_scripted_frame, settle,
};

// Resumes a closed session of a fresh driver, holds its turn for a lead run on `lead` that wrote
// one message, and hands the resumed process the turn as Claude Code opens it: the message's
// `started`, which names no session, its echo and a `system/init`, both naming `other_session`,
// else the conversation resumed, then a call and the turn's end. Answers the driver, the run, the
// message and the resumed process's channel.
async fn resume_answered_by(
    other_session: Option<&str>,
) -> (ScriptedDriver, RunId, String, Arc<ScriptedChannel>) {
    let fixture = ScriptedDriver::new();
    let channel = Arc::new(ScriptedChannel::default());
    let session_id = fixture
        .closed_session_resumed_on(Arc::clone(&channel))
        .await;
    let params = resume_params(session_id);
    let named = other_session.map_or_else(|| params.resume_handle.clone(), str::to_owned);
    fixture
        .driver
        .resume_session(params)
        .await
        .expect("the resume answers");
    let start = fixture.next_start().await;
    let run_start = &fixture.driver.composed_parts().expect("composed").run_start;
    let routes = &run_start.routes;
    let run_id = new_run_id();
    routes
        .hold_turn(
            run_id,
            session_id,
            binding_id("lead"),
            ClaudeTurnOpener::Daemon,
        )
        .expect("the session's turn is free");
    let message = mint_uuid_v7().to_string();
    run_start
        .prompts
        .lock()
        .expect("the prompts' lock holds")
        .record_written(session_id, run_id, &message, false);
    let mut init_frame = init();
    init_frame["session_id"] = json!(named);
    for frame in [
        json!({"type": "command_lifecycle", "command_uuid": message, "state": "started"}),
        json!({
            "type": "user",
            "isReplay": true,
            "uuid": message,
            "parent_tool_use_id": null,
            "session_id": named,
            "message": {"role": "user", "content": "Fix the build"},
        }),
        init_frame,
        tool_call("message-1", "call-1", "Bash", None),
        result(&json!({})),
    ] {
        hand_scripted_frame(&*start.listener, routes, session_id, &frame);
    }
    settle().await;
    (fixture, run_id, message, channel)
}

// Killed by taking a resumed process's frames before one names the session it runs, which marks
// the message taken and opens the run's turn on its echo, by reading the session only off
// `system/init`, which comes after both, by a resume that never holds the stream to its
// conversation, and by a stop that only closes the process, which lets its turn run on. One naming
// the resumed conversation runs on, its message taken.
#[tokio::test(start_paused = true)]
async fn a_resume_answered_by_another_session_fails_its_run_before_its_turn_opens() {
    let (other, failed_run, _, other_channel) =
        resume_answered_by(Some("another-conversation")).await;

    let calls = other.engine.calls();
    assert!(
        !calls.iter().any(|call| matches!(
            call,
            EngineCall::StartTurn(run_id, _) | EngineCall::CountStep(run_id)
                if *run_id == failed_run
        )),
        "{calls:?}"
    );
    assert_eq!(other.ports.taken(), []);
    let lead_kinds: Vec<_> = other
        .engine
        .deliveries()
        .into_iter()
        .filter(|delivery| delivery.binding_id == Some(binding_id("lead")))
        .map(|delivery| delivery.kind)
        .collect();
    assert_eq!(lead_kinds, ["runLifecycle"]);
    let moves: Vec<RunStateReport> = other
        .engine
        .run_moves()
        .into_iter()
        .filter(|change| change.run_id == failed_run)
        .collect();
    assert!(
        matches!(
            moves.as_slice(),
            [RunStateReport {
                failure_category: Some(RunFailureCategory::ProviderFailure),
                recovery_condition: Some(RecoveryCondition::RecoveryNeeded),
                entry: RunStateEntry::Failed { .. },
                ..
            }]
        ),
        "{moves:?}"
    );
    assert!(other_channel.writes().contains(&ScriptedWrite::Terminate));

    let (same, run_id, message, same_channel) = resume_answered_by(None).await;

    assert!(
        same.engine
            .calls()
            .iter()
            .any(|call| matches!(call, EngineCall::StartTurn(started, _) if *started == run_id))
    );
    assert_eq!(same.ports.taken(), [(message, run_id)]);
    assert_eq!(
        same.engine.moves_of_run(run_id),
        [RunStateEntry::Completed {
            intended_close: None,
            structured_output: None,
        }]
    );
    assert!(!same_channel.writes().contains(&ScriptedWrite::Terminate));
}

// Fails when a call the resume held again from its record, or one the daemon had settled, does
// not close on its restored task's ending. Mutations: `keep_settled` skipped, or daemon-settled
// calls left out (no row for call-5); `hold_restored` skipped (no row for call-3).
#[tokio::test(start_paused = true)]
async fn a_restored_call_and_a_daemon_settled_one_land_their_endings() {
    let session = ScriptedSession::new().await;
    session.hold_lead_turn("lead");
    let config_folder = tempfile::tempdir().expect("a scratch config folder");
    let conversation = "resumed-conversation";
    write_kept_files(
        config_folder.path(),
        conversation,
        &[("mcp-task-task-3.meta.json", record("call-3"))],
    );
    let run = (new_run_id(), "binding-a");
    let held_calls = registered(
        vec![
            held_call(
                "call-5",
                "task-5",
                run,
                None,
                Some(ToolCallEndCause::DaemonRestart),
            ),
            held_call("call-3", "task-3", run, None, None),
        ],
        &session.engine,
    );
    session
        .parts
        .establishment
        .task_services
        .delivery
        .rebuild_held_calls(
            &session.stream,
            &held_calls,
            &ClaudeKeptCallsSource::new(
                Some(config_folder.path().to_owned()),
                conversation.to_owned(),
            ),
        )
        .await
        .expect("the log reads");

    session.frame(&init());
    for (task_id, call_id) in [("task-3", "call-3"), ("task-5", "call-5")] {
        session.frame(&helper_started(task_id, "mcp_task", call_id));
        session.frame(&json!({
            "type": "system",
            "subtype": "task_notification",
            "session_id": SCRIPTED_PROVIDER_SESSION_ID,
            "task_id": task_id,
            "tool_use_id": call_id,
            "status": "completed",
            "summary": "Exported",
        }));
    }
    settle().await;

    let landed: Vec<_> = closes(session.engine.deliveries())
        .into_iter()
        .map(|close| (close.tool_call_id, close.kind, close.ending))
        .collect();
    assert_eq!(
        landed,
        [
            ("call-3".to_owned(), "afterRunRow", Ending::Completed),
            ("call-5".to_owned(), "afterRunRow", Ending::Completed),
        ]
    );
}
