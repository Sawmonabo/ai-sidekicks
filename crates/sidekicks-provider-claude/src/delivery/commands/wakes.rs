//! The command can leave the live list before Claude Code reports how its
//! notification fared. Keep just the helper's call identity and a short label.

use sidekicks_contracts::command::CommandId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_provider::driver::contract::error::read_provider_words;
use sidekicks_std::text_cut::cut_to_code_points;

use super::{COMMAND_TASK, ClaudeCommandTasks, ClaudeTaskFrame, CommandReport};

pub(super) struct WakeTarget {
    call: Option<ToolCallId>,
    description: Option<String>,
    reused: bool,
}

impl ClaudeCommandTasks {
    pub(super) fn observe_wake_target(
        &mut self,
        frame: &ClaudeTaskFrame,
        report: &CommandReport<'_>,
    ) {
        let Some(task) = CommandId::new(report.task.to_owned()) else {
            return;
        };
        if frame.task_type() != Some(COMMAND_TASK)
            || !frame.owned_by_subagent.unwrap_or(report.parent.is_some())
        {
            self.wakes.pop(&task);
            return;
        }
        let call = match report.tool {
            Some(id) => {
                let Ok(id) = ToolCallId::new(id.to_owned()) else {
                    self.wakes.pop(&task);
                    return;
                };
                Some(id)
            }
            None => None,
        };
        let previous = self.wakes.peek(&task);
        if previous.is_some_and(|target| target.call == call) {
            return;
        }
        let label = report
            .description
            .and_then(|text| text.lines().next())
            .and_then(read_provider_words)
            .map_or_else(
                || "Background task".to_owned(),
                |text| cut_to_code_points(text.as_str(), 128).to_owned(),
            );
        let reused = previous.is_some();
        self.wakes.put(
            task,
            WakeTarget {
                call,
                description: Some(label),
                reused,
            },
        );
    }

    /// Report one missed wake for the matching command, even after its run ended.
    /// A task id on its own cannot distinguish two calls that used it.
    pub(crate) fn take_missed_wake(
        &mut self,
        task: &CommandId,
        call: Option<&ToolCallId>,
    ) -> Option<String> {
        let target = self.wakes.get_mut(task)?;
        if call.map_or(target.reused, |id| target.call.as_ref() != Some(id)) {
            return None;
        }
        target.description.take()
    }
}
