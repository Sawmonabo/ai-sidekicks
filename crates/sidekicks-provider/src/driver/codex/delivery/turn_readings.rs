//! A Codex turn's readings for the working line: the tokens it received, summed from each metered
//! round's output, and its task list, which each plan Codex sends reseeds whole and an interrupted
//! end empties.

use std::collections::HashMap;

use serde_json::{Map, Value};
use sidekicks_contracts::turn::{ProviderTurnId, TurnTask, TurnTaskState, TurnTasksUpdate};
use sidekicks_contracts::wire::text::NonEmptyText;

use crate::driver::codex::delivery::frames::{CodexFrameDispatch, find_turn_run_id};
use crate::driver::codex::lifecycle::CodexDriver;
use crate::driver::codex::session::state::CodexSessionRecord;
use crate::driver::task_list::{ListedTask, TaskListChange, TaskListFold, ToolCallRecord};
use crate::record_readers::read_non_empty_string;

/// Codex's plan tool, whose call carries the whole plan as its input.
const CODEX_PLAN_TOOL_NAME: &str = "update_plan";

/// The readings of each live turn of a session's own conversation, by turn id; each leaves with
/// its turn's end.
#[derive(Debug, Default)]
pub(crate) struct CodexTurnReadings {
    by_turn_id: HashMap<String, CodexTurnReading>,
}

/// One turn's readings.
#[derive(Debug, Default)]
struct CodexTurnReading {
    tokens_received: u64,
    tasks: TaskListFold,
}

impl CodexTurnReadings {
    /// Adds `output_tokens`, one metered round's output delta, to the turn `turn_id`, answering
    /// the turn's tokens so far. A resent reading meters to no delta, so it never reaches here.
    pub(crate) fn add_output_tokens(&mut self, turn_id: &str, output_tokens: u64) -> u64 {
        let reading = self.by_turn_id.entry(turn_id.to_owned()).or_default();
        reading.tokens_received = reading.tokens_received.saturating_add(output_tokens);
        reading.tokens_received
    }

    /// Folds `change` into the turn `turn_id`'s task list, answering the whole list when it
    /// changed.
    pub(crate) fn fold_tasks(
        &mut self,
        turn_id: &str,
        change: TaskListChange,
    ) -> Option<Vec<TurnTask>> {
        let reading = self.by_turn_id.entry(turn_id.to_owned()).or_default();
        reading.tasks.apply(change).then(|| reading.tasks.tasks())
    }

    /// Forgets the turn `turn_id`, answering whether it held a task list, which an interrupted
    /// end empties.
    pub(crate) fn end_turn(&mut self, turn_id: &str) -> bool {
        self.by_turn_id
            .remove(turn_id)
            .is_some_and(|reading| !reading.tasks.tasks().is_empty())
    }
}

impl CodexDriver {
    /// What one Codex tool call does to the agent's task list: every row of an `update_plan` call
    /// reseeds the list from the plan its input carries, a failed call or one with no readable
    /// plan changing nothing; `None` for any other tool.
    #[expect(
        clippy::unused_self,
        reason = "the driver interface asks the driver, which reads the call alone"
    )]
    pub(crate) fn task_list_change(&self, call: &ToolCallRecord<'_>) -> Option<TaskListChange> {
        read_codex_task_list_change(call)
    }
}

/// Folds a `turn/plan/updated` of a live turn of the session's own conversation into the turn's
/// task list, handing the whole list on in `dispatch` when it changed.
pub(crate) fn deliver_codex_plan_update(
    record: &mut CodexSessionRecord,
    members: &Map<String, Value>,
    dispatch: &mut CodexFrameDispatch,
) {
    if read_non_empty_string(members, "threadId") != Some(record.thread_id.as_str()) {
        return;
    }
    let Some(turn_id) = read_non_empty_string(members, "turnId") else {
        return;
    };
    let Some(tasks) = members.get("plan").and_then(read_codex_plan) else {
        return;
    };
    // A plan after its turn ended would hold a list no end clears.
    if record.is_turn_settled(turn_id) {
        return;
    }
    let Some((run_id, _ending)) = find_turn_run_id(record, turn_id) else {
        return;
    };
    let Ok(provider_turn_id) = ProviderTurnId::new(turn_id.to_owned()) else {
        return;
    };
    let changed = record
        .delivery
        .turn_readings
        .fold_tasks(turn_id, TaskListChange::Reseeded(tasks));
    if let Some(tasks) = changed {
        dispatch.turn_tasks.push(TurnTasksUpdate {
            run_id,
            turn_id: provider_turn_id,
            tasks,
        });
    }
}

// The change a tool call makes to the task list, as `CodexDriver::task_list_change` answers it.
fn read_codex_task_list_change(call: &ToolCallRecord<'_>) -> Option<TaskListChange> {
    if call.tool_name != CODEX_PLAN_TOOL_NAME {
        return None;
    }
    let is_failed = call.result.is_some() && !call.is_success;
    let plan = call.input.and_then(|input| input.get("plan"));
    Some(
        plan.filter(|_| !is_failed)
            .and_then(read_codex_plan)
            .map_or(TaskListChange::Nothing, TaskListChange::Reseeded),
    )
}

// A plan as Codex sends it, `[{step, status}]`, read as the whole list it sets; an entry with no
// words or a status Codex does not send is left out. `None` for a plan that is no list.
fn read_codex_plan(plan: &Value) -> Option<Vec<ListedTask>> {
    let entries = plan.as_array()?;
    Some(
        entries
            .iter()
            .filter_map(|entry| {
                let text = NonEmptyText::new(entry.get("step")?.as_str()?.to_owned())?;
                let state = match entry.get("status")?.as_str()? {
                    "pending" => TurnTaskState::NotStarted,
                    // The tool's input spells it in snake case, the app-server's frame in camel.
                    "in_progress" | "inProgress" => TurnTaskState::InProgress,
                    "completed" => TurnTaskState::Done,
                    _ => return None,
                };
                Some(ListedTask {
                    task_id: None,
                    task: TurnTask { text, state },
                })
            })
            .collect(),
    )
}
