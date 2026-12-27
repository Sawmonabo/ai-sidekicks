//! The visible part of an approved session tool. Provider tool events keep their native ids,
//! allowing the transcript to update the existing row when the answer arrives.

use serde_json::{Map, Value};
use sidekicks_agent::tools::session::{self, ask, send, start, update, wait};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::session::tool::{SessionToolUpdate, SessionToolUpdatedPayload};
use sidekicks_provider::callback_tools::host::CallbackToolPortError;
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;
use sidekicks_provider::tool_call_action::tool_word;
use sidekicks_session::directory::lookups::session_exists_statement;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};

use super::{SessionToolExecutor, ToolResult};
use crate::agent_tools::AgentToolError;

impl SessionToolExecutor {
    /// Start the tool row only for calls made in a hosted session.
    pub(in crate::agent_tools) async fn start_row(
        &self,
        call: &CallbackToolInvocation,
    ) -> Result<Option<SessionToolUpdatedPayload>, CallbackToolPortError> {
        let name = call.tool_name.as_str();
        if call.terminal.is_some()
            || !session::TOOLS
                .iter()
                .any(|tool| tool.description.name == name)
        {
            return Ok(None);
        }
        let waiting = call.arguments.get("wait").and_then(Value::as_bool) == Some(true)
            || (name == wait::DESCRIPTION.name && call.arguments.contains_key("sessions"));
        let row = SessionToolUpdatedPayload {
            run_id: call.run_id,
            tool_call_id: call.tool_call_id.clone(),
            word: tool_word(name)
                .expect("every registered session tool has its own name")
                .into_string(),
            subject: subject(&call.arguments),
            result: waiting.then(|| "Waiting".to_owned()),
            body: None,
            task_answer_start: None,
            failed: false,
        };
        // The previous call can already have an answer. A send writes
        // this opening only after checking its immutable delivery receipt.
        if name != send::DESCRIPTION.name && name != start::DESCRIPTION.name {
            self.write_row(call, row.clone()).await?;
        }
        Ok(Some(row))
    }

    /// Keep a handler's visible result when its reply to the agent includes extra details.
    pub(in crate::agent_tools) async fn end_row(
        &self,
        call: &CallbackToolInvocation,
        mut row: SessionToolUpdatedPayload,
        outcome: &ToolResult,
    ) -> Result<(), CallbackToolPortError> {
        if row.failed {
            return self.write_row(call, row).await;
        }
        let tool = call.tool_name.as_str();
        row.failed = outcome.is_err();
        let result = match outcome {
            Err(AgentToolError::Failed(_)) => "Failed".into(),
            // An answer's first line can itself be "Waiting". Only the actual wait
            // remains open for the separate wake-up event.
            Ok(_) if tool == ask::DESCRIPTION.name => return self.write_row(call, row).await,
            Ok(_) if row.result.as_deref() == Some("Waiting") => return Ok(()),
            Ok(_) if row.result.is_some() => {
                return self.write_row(call, row).await;
            }
            Ok(_) if tool == start::DESCRIPTION.name => "Started".into(),
            Ok(_) if tool == send::DESCRIPTION.name => "Sent".into(),
            Ok(_) if tool == update::DESCRIPTION.name => "Updated".into(),
            Ok(words) | Err(AgentToolError::Refused(words) | AgentToolError::Denied(words)) => {
                words.clone()
            }
        };
        record_result(&mut row, &result);
        self.write_row(call, row).await
    }

    pub(super) async fn write_row(
        &self,
        call: &CallbackToolInvocation,
        row: SessionToolUpdatedPayload,
    ) -> Result<(), CallbackToolPortError> {
        let draft = SessionEventDraft::of_session(
            call.session_id,
            &SessionEvent::SessionToolUpdated(SessionToolUpdate::Call(row)),
        )?;
        self.actions
            .messages
            .appender
            .append(
                draft,
                SessionEventLinkage {
                    transactional_prelude: vec![session_exists_statement(&call.session_id)],
                    ..SessionEventLinkage::default()
                },
            )
            .await?;
        Ok(())
    }
}

/// The first line remains visible while the rest can be opened and copied.
pub(super) fn record_result(row: &mut SessionToolUpdatedPayload, result: &str) {
    if let Some((first, rest)) = result.split_once('\n') {
        row.result = Some(first.to_owned());
        row.body = Some(rest.to_owned());
    } else {
        row.result = Some(result.to_owned());
    }
}

fn subject(arguments: &Map<String, Value>) -> String {
    if let Some(sessions) = arguments.get("sessions").and_then(Value::as_array) {
        return sessions
            .iter()
            .filter_map(Value::as_str)
            .map(|name| format!("@{name}"))
            .collect::<Vec<_>>()
            .join(", ");
    }
    if let Some(to) = arguments.get("to").and_then(Value::as_str) {
        return addressed(to, arguments.get("message").and_then(Value::as_str));
    }
    if let Some(session) = arguments.get("session").and_then(Value::as_str) {
        return addressed(session, arguments.get("question").and_then(Value::as_str));
    }
    ["note", "name", "group", "project", "query", "message"]
        .into_iter()
        .find_map(|field| arguments.get(field)?.as_str())
        .unwrap_or_default()
        .to_owned()
}

fn addressed(name: &str, words: Option<&str>) -> String {
    match words {
        Some(words) => format!("@{name} · {words}"),
        None => format!("@{name}"),
    }
}
