use std::collections::HashMap;

use jiff::Timestamp;
use serde_json::json;
use sidekicks_contracts::event::declared_variants::ToolCallEndCause;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::text::FreeFormText;

use super::ClaudeToolServerTasks;
use super::restored_calls::ClaudeRestoredCalls;
use crate::delivery::commands::ClaudeTaskFrame;
use crate::delivery::messages::{ClaudeOpenToolCall, ClaudeToolCallOutcome};
use crate::run::routes::ClaudeBoundRun;

const STOPPED: ClaudeToolCallOutcome = ClaudeToolCallOutcome::Failed {
    end_cause: Some(ToolCallEndCause::Stopped),
};

// Fails when a background list that leaves a held call out does not settle it stopped, when the
// settled call is not kept for its later ending, when a listed call is settled, or when the
// opening stays among the open calls. Mutations: `settle_unlisted` returning nothing; its
// `settle` not keeping the call; its filter inverted; `observe_start` cloning the opening.
#[test]
fn a_level_that_omits_a_held_call_settles_it_stopped_and_its_later_ending_appends() {
    let mut tasks = ClaudeToolServerTasks::default();
    let run = bound_run();
    let mut open_tool_calls = openings(&run, &["call-1", "call-2"]);
    tasks.observe_start(&start("task-1", "call-1", None), &mut open_tool_calls, None);
    tasks.observe_start(&start("task-2", "call-2", None), &mut open_tool_calls, None);

    assert!(open_tool_calls.is_empty());
    assert!(
        tasks.for_agent(None).holds_call("call-1") && tasks.for_agent(None).holds_call("call-2")
    );
    assert_eq!(tasks.held_count(), 2);

    let level = frame(&json!({"tasks": [{"task_id": "task-2", "task_type": "mcp_task"}]}));
    let ends = tasks.settle_unlisted(&level, &mut ClaudeRestoredCalls::default());
    assert_eq!(ends.len(), 1);
    let end = ends.first().expect("one held call is settled");
    assert_eq!(end.tool_use_id, "call-1");
    assert_eq!(end.outcome, STOPPED);
    assert_eq!(end.text, None);
    assert_eq!(end.opened.run(), &run);
    assert!(
        tasks
            .settle_unlisted(&level, &mut ClaudeRestoredCalls::default())
            .is_empty()
    );

    let end = tasks
        .release(
            &notification("task-1", "completed", "Exported", None),
            |_| {},
        )
        .expect("the settled call ends again");
    assert_eq!(end.tool_use_id, "call-1");
    assert_eq!(end.outcome, ClaudeToolCallOutcome::Completed);
    assert_eq!(end.text.as_deref(), Some("Exported"));
}

// Fails when a frame of an earlier task run ends a held call, when one of the newest run does
// not, or when a frame naming no run reads as late. Mutations: the late check removed, reversed
// or made `<=`; a missing run read as late.
#[test]
fn a_frame_of_an_earlier_task_run_is_ignored() {
    let mut tasks = ClaudeToolServerTasks::default();
    let run = bound_run();
    let mut open_tool_calls = openings(&run, &["call-1", "call-2"]);
    tasks.observe_start(
        &start("task-1", "call-1", Some("0002")),
        &mut open_tool_calls,
        None,
    );
    tasks.observe_start(
        &start("task-2", "call-2", Some("0002")),
        &mut open_tool_calls,
        None,
    );

    assert!(
        tasks
            .release(
                &notification("task-1", "completed", "Exported", Some("0001")),
                |_| {}
            )
            .is_none()
    );
    assert!(tasks.for_agent(None).holds_call("call-1"));
    let end = tasks
        .release(
            &notification("task-1", "completed", "Exported", Some("0002")),
            |_| {},
        )
        .expect("the newest run's frame ends the call");
    assert_eq!(end.tool_use_id, "call-1");

    let end = tasks
        .release(
            &notification("task-2", "completed", "Exported", None),
            |_| {},
        )
        .expect("a frame naming no run is never late");
    assert_eq!(end.tool_use_id, "call-2");
}

fn frame(value: &serde_json::Value) -> ClaudeTaskFrame {
    ClaudeTaskFrame::read(&value.to_string()).expect("a task frame")
}

fn bound_run() -> ClaudeBoundRun {
    ClaudeBoundRun {
        run_id: RunId::new("0190a5d2-7c1e-7d3a-9b2f-4c8e6a1f3b5e").expect("a valid run id"),
        binding_id: RuntimeBindingId::new("binding".to_owned()).expect("a valid binding id"),
    }
}

// The lead's open calls `call_ids`, each a tool server's call on `run`.
fn openings(run: &ClaudeBoundRun, call_ids: &[&str]) -> HashMap<String, ClaudeOpenToolCall> {
    call_ids
        .iter()
        .map(|call_id| {
            let tool_name = FreeFormText::new("mcp__files__export".to_owned()).expect("a name");
            let opened = ClaudeOpenToolCall::new(tool_name, run.clone(), Timestamp::now());
            ((*call_id).to_owned(), opened)
        })
        .collect()
}

// A tool server's task `task_id` starting for `call_id`, on the task run `run_id` where given.
fn start(task_id: &str, call_id: &str, run_id: Option<&str>) -> ClaudeTaskFrame {
    let mut value = json!({"task_id": task_id, "task_type": "mcp_task", "tool_use_id": call_id});
    if let Some(run_id) = run_id {
        value["run_id"] = json!(run_id);
    }
    frame(&value)
}

// The notification ending `task_id` with `status` and `summary`, on `run_id` where given.
fn notification(
    task_id: &str,
    status: &str,
    summary: &str,
    run_id: Option<&str>,
) -> ClaudeTaskFrame {
    let mut value = json!({"task_id": task_id, "status": status, "summary": summary});
    if let Some(run_id) = run_id {
        value["run_id"] = json!(run_id);
    }
    frame(&value)
}
