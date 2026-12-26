use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::command::CommandId;
use sidekicks_provider::command::running_set::unbound_running_command_sets;
use sidekicks_provider::driver::test_registry::{new_run_id, new_session_id};

use super::{ClaudeCommandTasks, ClaudeTaskFrame};
use crate::event_normalizer::ClaudeWireFrameKind;
use crate::run::routes::ClaudeBoundRun;
use crate::session::scripted::binding_id;

const TASK: &str = "task-1";

// A command's row reads its agent waiting on it only while it runs in the foreground: a start in
// the background, Claude Code's move of it, and a background set that lists it each end that.
// Killed by a background start drawn waited on, by a move that leaves the row in the foreground,
// and by a background set that leaves a listed command it holds in the foreground.
#[rstest]
#[case::waited_on(false, None, true)]
#[case::started_in_the_background(true, None, false)]
#[case::moved_by_claude_code(false, Some(task_updated()), false)]
#[case::listed_in_the_background(false, Some(background_tasks_changed()), false)]
fn a_commands_waiting_follows_claude_codes_background_set(
    #[case] is_started_in_background: bool,
    #[case] later: Option<(ClaudeWireFrameKind, Value)>,
    #[case] is_waited_on: bool,
) {
    let sets = unbound_running_command_sets();
    let session_id = new_session_id();
    let run = ClaudeBoundRun {
        run_id: new_run_id(),
        binding_id: binding_id("lead"),
    };
    let mut tasks = ClaudeCommandTasks::default();
    let started = json!({"type": "system", "subtype": "task_started", "task_id": TASK,
        "task_type": "local_bash", "description": "pnpm dev",
        "is_backgrounded": is_started_in_background});
    let frames = [(ClaudeWireFrameKind::SystemTaskStarted, started)]
        .into_iter()
        .chain(later);
    for (kind, frame) in frames {
        let frame = ClaudeTaskFrame::read(&frame.to_string()).expect("a task frame");
        if let Some(fact) = tasks.read_frame(&kind, &frame, session_id, |_| {
            Some((run.clone(), super::ClaudeTaskOwner::Apart))
        }) {
            fact.publish(&*sets);
        }
    }
    let command_id = CommandId::new(TASK.to_owned()).expect("a command id");
    assert_eq!(
        sets.is_test_command_waited_on(session_id, &command_id),
        Some(is_waited_on)
    );
}

fn task_updated() -> (ClaudeWireFrameKind, Value) {
    (
        ClaudeWireFrameKind::SystemTaskUpdated,
        json!({"type": "system", "subtype": "task_updated", "task_id": TASK,
            "patch": {"is_backgrounded": true}}),
    )
}

fn background_tasks_changed() -> (ClaudeWireFrameKind, Value) {
    (
        ClaudeWireFrameKind::SystemBackgroundTasksChanged,
        json!({"type": "system", "subtype": "background_tasks_changed",
            "tasks": [{"task_id": TASK, "task_type": "local_bash", "description": "pnpm dev"}]}),
    )
}
