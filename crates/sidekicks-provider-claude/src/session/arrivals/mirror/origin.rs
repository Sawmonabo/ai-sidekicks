//! Claude Code stores its own scheduled prompts and idle Monitor notifications as
//! user messages. Neither can acknowledge a send, even when the record is malformed.

use serde::{Deserialize, de::IgnoredAny};
use serde_json::value::RawValue;
use sidekicks_provider::driver::contract::error::read_provider_words;
use sidekicks_std::text_cut::cut_to_code_points;
use uuid::Uuid;

use super::wakes::{MAX_NOTIFICATION_BYTES, notification_bodies};
use super::{ClaudeOwnDelivery, ClaudeSessionArrival, ClaudeSessionListener, MirrorEntry};
use crate::delivery::messages::read_content_text;
use crate::delivery::system::ClaudeProviderWords;

/// Only the visible content and its native identity travel to the session task.
pub(crate) enum ProviderPrompt {
    /// The command UUID and the prompt the model scheduled.
    Scheduled(Uuid, ClaudeProviderWords),
    /// One transcript entry can group several Monitor events.
    Monitor(Uuid, Vec<ClaudeProviderWords>),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderEntry<'a> {
    prompt_source: &'a str,
    #[serde(default)]
    is_synthetic: bool,
    #[serde(alias = "parent_tool_use_id")]
    parent_tool_use_id: Option<IgnoredAny>,
    forked_from: Option<IgnoredAny>,
    #[serde(borrow)]
    message: Message<'a>,
}

#[derive(Deserialize)]
struct Message<'a> {
    role: &'a str,
    content: &'a RawValue,
}

impl ClaudeSessionListener {
    pub(super) fn take_mirrored_user(&self, entry: &MirrorEntry<'_>, uuid: Uuid) {
        let scheduled = match entry.turn_origin {
            Some("scheduled") => true,
            Some("task_notification") => false,
            None | Some("sdk") => return self.take_mirrored_prompt(entry),
            Some(_) => return,
        };
        let Ok(row) = serde_json::from_str::<ProviderEntry>(entry.raw) else {
            return;
        };
        if row.prompt_source != "system"
            || row.message.role != "user"
            || row.is_synthetic
            || row.parent_tool_use_id.is_some()
            || row.forked_from.is_some()
        {
            return;
        }
        let content = row.message.content;
        let prompt = if scheduled {
            let Some(words) = read_provider_words(&read_content_text(Some(content), "\n")) else {
                return;
            };
            ProviderPrompt::Scheduled(uuid, words)
        } else {
            if content.get().len() > MAX_NOTIFICATION_BYTES {
                return;
            }
            let text = read_content_text(Some(content), "");
            let events: Vec<_> = notification_bodies(&text)
                .filter_map(monitor_event)
                .collect();
            if events.is_empty() {
                return;
            }
            ProviderPrompt::Monitor(uuid, events)
        };
        self.arrivals.push(ClaudeSessionArrival::Deliver(
            ClaudeOwnDelivery::ProviderPrompt(prompt),
        ));
    }
}

// A task's completion already arrived through system/task_notification. Keep
// only the Monitor summary and its event line, never task ids or output paths.
fn monitor_event(body: &str) -> Option<ClaudeProviderWords> {
    if body.contains("<status>") {
        return None;
    }
    let (_, summary) = body.split_once("<summary>")?;
    let (summary, rest) = summary.split_once("</summary>")?;
    let summary = summary.trim();
    let title = summary
        .strip_prefix("Monitor event:")
        .unwrap_or(summary)
        .trim();
    if title.is_empty() || title.contains('<') {
        return None;
    }
    let Some((_, event)) = rest.split_once("<event>") else {
        return read_provider_words(title);
    };
    let (event, _) = event.split_once("</event>")?;
    let event = event.trim();
    let line = cut_to_code_points(event, 2000);
    let detail = if line.len() < event.len() {
        format!("{}…", cut_to_code_points(line, 1999).trim_end())
    } else {
        line.to_owned()
    };
    read_provider_words(&format!("{title}\n{detail}"))
}
