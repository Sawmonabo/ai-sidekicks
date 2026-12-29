//! A queue removal can report failed delivery after the command itself succeeded.
//! Only task identities and the reason cross the session queue.

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::command::CommandId;
use sidekicks_contracts::provider::tool_call::ToolCallId;

use super::{ClaudeOwnDelivery, ClaudeSessionArrival, ClaudeSessionListener, MirrorEntry};
use crate::delivery::commands::ClaudeCommandTasks;
use crate::delivery::messages::read_content_text;
use crate::delivery::system::ClaudeProviderWords;

// Bound decoding and the number of notifications one command can enqueue.
pub(super) const MAX_NOTIFICATION_BYTES: usize = 64 * 1024;

#[derive(Deserialize)]
struct Removal<'a> {
    operation: &'a str,
    reason: MissedWake,
    content: &'a RawValue,
}

// Successful deliveries, including notifications absorbed during a turn, need no warning.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum MissedWake {
    AgentStopped,
    ResumeFailed,
}

/// One or more task notifications removed together without reaching their agent.
pub(crate) struct BackgroundWake {
    reason: MissedWake,
    notifications: Vec<(CommandId, Option<ToolCallId>)>,
}

impl ClaudeSessionListener {
    pub(super) fn take_mirrored_wake(&self, entry: &MirrorEntry<'_>) {
        let Ok(removal) = serde_json::from_str::<Removal>(entry.raw) else {
            return;
        };
        if removal.operation != "remove" || removal.content.get().len() > MAX_NOTIFICATION_BYTES {
            return;
        }
        let text = read_content_text(Some(removal.content), "");
        let notifications: Vec<_> = notification_bodies(&text)
            .filter_map(notification)
            .collect();
        if !notifications.is_empty() {
            let wake = BackgroundWake {
                reason: removal.reason,
                notifications,
            };
            self.arrivals.push(ClaudeSessionArrival::Deliver(
                ClaudeOwnDelivery::BackgroundWake(wake),
            ));
        }
    }
}

impl BackgroundWake {
    /// Only a matching helper command in this process can supply the label for a warning.
    pub(crate) fn warnings(self, tasks: &mut ClaudeCommandTasks) -> Vec<ClaudeProviderWords> {
        let cause = match self.reason {
            MissedWake::AgentStopped => "Sidekick stopped",
            MissedWake::ResumeFailed => "Couldn't resume Sidekick",
        };
        self.notifications
            .into_iter()
            .filter_map(|(task, call)| {
                let label = tasks.take_missed_wake(&task, call.as_ref())?;
                let words = format!("{label} · Result not delivered · {cause}");
                Some(ClaudeProviderWords::new(words).expect("a short label and fixed cause fit"))
            })
            .collect()
    }
}

/// A queue removal or a mirrored user message can carry several complete notifications.
pub(super) fn notification_bodies(text: &str) -> impl Iterator<Item = &str> {
    text.split("<task-notification>")
        .skip(1)
        .filter_map(|block| {
            block
                .split_once("</task-notification>")
                .map(|(body, _)| body)
        })
}

// Require the leading task id. A summary or monitor line alone never identifies a wake.
fn notification(body: &str) -> Option<(CommandId, Option<ToolCallId>)> {
    let (task, rest) = body
        .trim_start()
        .strip_prefix("<task-id>")?
        .split_once("</task-id>")?;
    let task = CommandId::new(task.trim().to_owned())?;
    if rest.contains("<task-id>") {
        return None;
    }
    let call = if let Some((_, tool)) = rest.split_once("<tool-use-id>") {
        let (id, tail) = tool.split_once("</tool-use-id>")?;
        if tail.contains("<tool-use-id>") {
            return None;
        }
        Some(ToolCallId::new(id.trim().to_owned()).ok()?)
    } else {
        None
    };
    Some((task, call))
}
