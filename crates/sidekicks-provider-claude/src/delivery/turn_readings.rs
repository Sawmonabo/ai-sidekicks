//! The lead's current request, tokens received and task list. The working line sums the last
//! `message_delta` count of each message and folds the agent's `TodoWrite` and `Task*` calls.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::driver::usage_limit::ProviderSpentRetriesSignal;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::turn::{
    ProviderTurnId, TurnTask, TurnTaskState, TurnTasksUpdate, TurnUsageUpdate,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::driver::record_reading::ReorderItemId;
use sidekicks_provider::driver::task_list::{ListedTask, TaskListChange, TaskListFold};
use sidekicks_provider::lenient_json::{Lenient, read_lenient};
use sidekicks_provider::lenient_object;
use sidekicks_provider::run::delivery::LateAppendableRow;

use crate::delivery::messages::{
    ClaudeMessageBody, ClaudeMessageFrame, ClaudeMessageRow, ClaudeOpenToolCall,
};
use crate::delivery::run_readings::ClaudeRow;
use crate::rate_limit_windows::ClaudeRequestAllowance;

#[derive(Deserialize)]
struct ClaudeStreamEventFrame {
    #[serde(default, deserialize_with = "read_lenient")]
    event: Option<ClaudeStreamEvent>,
}

#[derive(Deserialize)]
struct ClaudeStreamEvent {
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    event_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    message: Option<ClaudeStreamMessage>,
    #[serde(default, deserialize_with = "read_lenient")]
    usage: Option<ClaudeStreamUsage>,
}

#[derive(Deserialize)]
struct ClaudeStreamMessage {
    #[serde(default, deserialize_with = "read_lenient")]
    id: Option<String>,
}

#[derive(Deserialize)]
struct ClaudeStreamUsage {
    #[serde(default)]
    output_tokens: Option<Box<RawValue>>,
}

lenient_object!(
    ClaudeStreamEventFrame,
    ClaudeStreamEvent,
    ClaudeStreamMessage,
    ClaudeStreamUsage
);

/// What the lead's running turn reports about its requests and tasks.
#[derive(Clone, Default)]
pub(crate) struct ClaudeTurnReadings {
    turn: Option<(RunId, ProviderTurnId)>,
    /// Claude Code names no request ID on a retry. Keep only the latest announcement
    /// until the lead receives an answer or switches to another request.
    pub(super) final_retry: Option<ProviderSpentRetriesSignal>,
    /// Only an unanswered lead request may supply a terminal plan refusal.
    pub(super) allowance: ClaudeRequestAllowance,
    open_message: Option<String>,
    output_tokens: HashMap<String, u64>,
    tasks: TaskListFold,
    task_calls: HashMap<ReorderItemId, (ClaudeTaskTool, Option<Value>)>,
}

/// Whether the streamed event `text` is a `message_start`, which opens the reply to a model request
/// Claude Code just made.
pub(crate) fn is_claude_message_start(text: &str) -> bool {
    <ClaudeStreamEventFrame as Lenient>::read(&mut serde_json::Deserializer::from_str(text))
        .ok()
        .flatten()
        .and_then(|frame| frame.event)
        .and_then(|event| event.event_type)
        .is_some_and(|event_type| event_type == "message_start")
}

/// A native task operation, identified when the call opens.
#[derive(Clone, Copy)]
pub(super) enum ClaudeTaskTool {
    /// Replace the list.
    TodoWrite,
    /// Add a task.
    Create,
    /// Edit or delete a task.
    Update,
    /// Read the entire list.
    List,
    /// Read a single task.
    Get,
}

impl ClaudeTaskTool {
    /// Recognize a native Claude Code tool use.
    pub(super) fn read(name: &str) -> Option<Self> {
        match name {
            "TodoWrite" => Some(Self::TodoWrite),
            "TaskCreate" => Some(Self::Create),
            "TaskUpdate" => Some(Self::Update),
            "TaskList" => Some(Self::List),
            "TaskGet" => Some(Self::Get),
            _ => None,
        }
    }

    fn change(self, input: Option<&Value>, result: Option<&Value>) -> TaskListChange {
        let change = match self {
            Self::TodoWrite => input
                .and_then(|input| input.get("todos"))
                .and_then(Value::as_array)
                .map(|todos| {
                    TaskListChange::Reseeded(
                        todos
                            .iter()
                            .filter_map(|todo| listed_task(None, todo, "content"))
                            .collect(),
                    )
                }),
            Self::Create => result
                .and_then(|result| result.get("task"))
                .and_then(|task| {
                    let task_id = task.get("id").and_then(Value::as_str)?.to_owned();
                    listed_task(Some(task_id), task, "subject").map(TaskListChange::Created)
                }),
            Self::Update => input.and_then(|input| {
                let task_id = input.get("taskId").and_then(Value::as_str)?.to_owned();
                let status = input.get("status").and_then(Value::as_str);
                if status == Some("deleted") {
                    return Some(TaskListChange::Deleted { task_id });
                }
                Some(TaskListChange::Updated {
                    task_id,
                    text: input
                        .get("subject")
                        .and_then(Value::as_str)
                        .and_then(|subject| NonEmptyText::new(subject.to_owned())),
                    state: status.and_then(task_state),
                })
            }),
            Self::List => result
                .and_then(|result| result.get("tasks"))
                .and_then(Value::as_array)
                .map(|tasks| {
                    TaskListChange::Reseeded(
                        tasks
                            .iter()
                            .filter_map(|task| {
                                let task_id = task.get("id").and_then(Value::as_str)?.to_owned();
                                listed_task(Some(task_id), task, "subject")
                            })
                            .collect(),
                    )
                }),
            Self::Get => None,
        };
        change.unwrap_or(TaskListChange::Nothing)
    }
}

impl ClaudeTurnReadings {
    /// No evidence of failed requests survives a new request or answer.
    pub(super) fn clear_request(&mut self) {
        self.final_retry = None;
        self.allowance = ClaudeRequestAllowance::default();
    }

    /// Starts reading the turn `run_id` just opened, which `turn_id` names; a turn Claude Code
    /// named nothing for gives no reading. The list a turn before it left carries over, since the
    /// agent's list outlives its turns.
    pub(crate) fn open(&mut self, run_id: RunId, turn_id: Option<ProviderTurnId>) {
        self.turn = turn_id.map(|turn_id| (run_id, turn_id));
        self.clear_request();
        self.open_message = None;
        self.output_tokens.clear();
        self.task_calls.clear();
    }

    /// The tokens the turn received so far, where the streamed event `text` changes them.
    pub(crate) fn observe_stream_event(&mut self, text: &str) -> Option<TurnUsageUpdate> {
        let event = <ClaudeStreamEventFrame as Lenient>::read(
            &mut serde_json::Deserializer::from_str(text),
        )
        .ok()
        .flatten()?
        .event?;
        match event.event_type.as_deref() {
            Some("message_start") => {
                self.clear_request();
                self.open_message = event.message.and_then(|message| message.id);
                None
            }
            Some("message_delta") => {
                let count = event
                    .usage
                    .and_then(|usage| usage.output_tokens)
                    .and_then(|count| serde_json::from_str::<u64>(count.get()).ok())?;
                let message_id = self.open_message.clone()?;
                // Each delta carries its message's count so far, so the last one counts.
                if self.output_tokens.insert(message_id, count) == Some(count) {
                    return None;
                }
                let (run_id, turn_id) = self.turn.clone()?;
                let received = self.output_tokens.values().sum::<u64>();
                Some(TurnUsageUpdate {
                    run_id,
                    turn_id,
                    tokens_received: SafeInt::new(received)?,
                })
            }
            Some(_) | None => None,
        }
    }

    /// Remember only accepted native openings. A change takes effect on success.
    pub(super) fn observe_calls(
        &mut self,
        rows: &[ClaudeMessageRow],
        open: &HashMap<String, ClaudeOpenToolCall>,
    ) {
        for row in rows {
            let Some(id) = &row.tool_call_id else {
                continue;
            };
            let ClaudeRow::Late(LateAppendableRow::AgentToolCallInvoked(payload)) = &row.row else {
                continue;
            };
            if payload.task_list.is_none() {
                continue;
            }
            let Some(tool) = open
                .get(&id.provider_id)
                .and_then(|call| call.heading.task_tool)
            else {
                continue;
            };
            let input = match &row.body {
                ClaudeMessageBody::Text(text) => serde_json::from_str(text).ok(),
                ClaudeMessageBody::Absent | ClaudeMessageBody::Patch { .. } => None,
            };
            self.task_calls.insert(id.clone(), (tool, input));
        }
    }

    /// Apply only results paired with a native task opening in this turn.
    pub(super) fn observe_results(
        &mut self,
        frame: &ClaudeMessageFrame,
        rows: &[ClaudeMessageRow],
    ) -> Option<TurnTasksUpdate> {
        let mut is_changed = false;
        for row in rows {
            let Some(id) = &row.tool_call_id else {
                continue;
            };
            let Some((tool, input)) = self.task_calls.remove(id) else {
                continue;
            };
            if let ClaudeRow::Late(LateAppendableRow::AgentToolCallCompleted(payload)) = &row.row
                && payload.task_list.is_some()
            {
                let result = frame
                    .tool_use_result()
                    .and_then(|result| serde_json::from_str(result.get()).ok());
                is_changed |= self
                    .tasks
                    .apply(tool.change(input.as_ref(), result.as_ref()));
            }
        }
        is_changed.then(|| self.tasks_update()).flatten()
    }

    /// Empties the list of an interrupted turn, answering the empty list where it held any.
    pub(crate) fn interrupt(&mut self) -> Option<TurnTasksUpdate> {
        let is_changed = self.tasks.apply(TaskListChange::Reseeded(Vec::new()));
        is_changed.then(|| self.tasks_update()).flatten()
    }

    fn tasks_update(&self) -> Option<TurnTasksUpdate> {
        let (run_id, turn_id) = self.turn.clone()?;
        Some(TurnTasksUpdate {
            run_id,
            turn_id,
            tasks: self.tasks.tasks(),
        })
    }
}

// One listed task from `value`, its words under `text_member` and its state under `status`.
fn listed_task(task_id: Option<String>, value: &Value, text_member: &str) -> Option<ListedTask> {
    let text = value.get(text_member).and_then(Value::as_str)?;
    Some(ListedTask {
        task_id,
        task: TurnTask {
            text: NonEmptyText::new(text.to_owned())?,
            state: value
                .get("status")
                .and_then(Value::as_str)
                .and_then(task_state)
                .unwrap_or(TurnTaskState::NotStarted),
        },
    })
}

fn task_state(status: &str) -> Option<TurnTaskState> {
    match status {
        "pending" => Some(TurnTaskState::NotStarted),
        "in_progress" => Some(TurnTaskState::InProgress),
        "completed" => Some(TurnTaskState::Done),
        _ => None,
    }
}
