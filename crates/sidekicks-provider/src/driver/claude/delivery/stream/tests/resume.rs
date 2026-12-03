use serde_json::json;
use sidekicks_contracts::event::declared_variants::ToolCallEndCause;

use crate::driver::claude::delivery::mcp_tasks::restore::ClaudeKeptCallsSource;
use crate::driver::claude::session::scripted::held_calls::{
    Ending, closes, held_call, record, registered, write_kept_files,
};
use crate::driver::claude::session::scripted::held_calls::{helper_started, init};
use crate::driver::claude::session::scripted::{
    SCRIPTED_PROVIDER_SESSION_ID, ScriptedSession, settle,
};
use crate::driver::test_registry::new_run_id;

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
