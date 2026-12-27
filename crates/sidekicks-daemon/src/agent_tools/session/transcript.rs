//! The visible part of an approved session tool. Provider tool events keep their native ids,
//! allowing the transcript to update the existing row when the answer arrives.

use std::collections::HashMap;

use sidekicks_agent::tools::session::{self, ask, send, start, update};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::session::tool::{SessionToolUpdate, SessionToolUpdatedPayload};
use sidekicks_provider::callback_tools::host::CallbackToolPortError;
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;
use sidekicks_provider::tool_call_action::tool_word;
use sidekicks_session::directory::lookups::session_exists_statement;
use sidekicks_session::transcript::tool::session_subject;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};

use super::remote::Reports;
use super::{Selected, SessionDirectoryListing, SessionToolExecutor, ToolResult};
use crate::agent_tools::AgentToolError;

/// The model and the visible transcript can receive different words for the same outcome.
pub(super) struct SessionReply {
    /// Full model reply, including any addresses or continuation.
    pub(super) words: String,
    /// Visible text for the transcript, Find and copy.
    pub(super) display: String,
}

impl SessionToolExecutor {
    /// Start the tool row only for calls made in a hosted session.
    pub(in crate::agent_tools) async fn start_row(
        &self,
        call: &CallbackToolInvocation,
        waiting: bool,
    ) -> Result<Option<SessionToolUpdatedPayload>, CallbackToolPortError> {
        let name = call.tool_name.as_str();
        if call.terminal.is_some()
            || !session::TOOLS
                .iter()
                .any(|tool| tool.description.name == name)
        {
            return Ok(None);
        }
        let row = SessionToolUpdatedPayload {
            run_id: call.run_id,
            tool_call_id: call.tool_call_id.clone(),
            word: tool_word(name)
                .expect("every registered session tool has its own name")
                .into_string(),
            subject: session_subject(&call.arguments),
            result: waiting.then(|| "Waiting".to_owned()),
            body: None,
            output_items: None,
            wait_answer_start: None,
            task_answer_start: None,
            failed: false,
        };
        // The previous call can already have an answer. A send writes
        // this opening only after checking its immutable delivery receipt.
        // Addressed calls open once selection supplies actual titles. A failed
        // lookup ends with the same input text, never the requested address.
        if name != send::DESCRIPTION.name
            && name != start::DESCRIPTION.name
            && ![
                "session",
                "sessions",
                "related_to",
                "project_session",
                "add",
                "remove",
            ]
            .iter()
            .any(|key| call.arguments.contains_key(*key))
        {
            self.write_row(call, row.clone()).await?;
        }
        Ok(Some(row))
    }

    /// Keep the user words independent of routing. A delivery can arrive long after
    /// the call and a refusal may be the only ending for this opening.
    pub(super) async fn address_row(
        &self,
        call: &CallbackToolInvocation,
        row: Option<&mut SessionToolUpdatedPayload>,
        labels: String,
    ) -> ToolResult<()> {
        if let Some(row) = row {
            address(row, labels);
            self.write_row(call, row.clone())
                .await
                .map_err(AgentToolError::Failed)?;
        }
        Ok(())
    }

    /// Keep a handler's visible result when its reply to the agent includes extra details.
    pub(in crate::agent_tools) async fn end_row(
        &self,
        call: &CallbackToolInvocation,
        mut row: SessionToolUpdatedPayload,
        outcome: &ToolResult,
        waiting: bool,
    ) -> Result<(), CallbackToolPortError> {
        if row.failed {
            return self.write_row(call, row).await;
        }
        let tool = call.tool_name.as_str();
        row.failed = outcome.is_err();
        let result = match outcome {
            Err(AgentToolError::Failed(_)) => "Failed".into(),
            Err(AgentToolError::Refused(words) | AgentToolError::Denied(words)) => words.clone(),
            // An answer's first line can itself be "Waiting". Only the actual wait
            // remains open for the separate wake-up event.
            Ok(_) if tool == ask::DESCRIPTION.name => return self.write_row(call, row).await,
            Ok(_) if waiting => return Ok(()),
            Ok(_) if row.result.is_some() => {
                return self.write_row(call, row).await;
            }
            Ok(_) if tool == start::DESCRIPTION.name => "Started".into(),
            Ok(_) if tool == send::DESCRIPTION.name => "Sent".into(),
            Ok(_) if tool == update::DESCRIPTION.name => "Updated".into(),
            Ok(words) => words.clone(),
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

/// Preserve the input words while adding the selected sessions to the heading.
pub(super) fn address(row: &mut SessionToolUpdatedPayload, labels: String) {
    row.subject = if row.subject.is_empty() {
        format!("@{labels}")
    } else {
        format!("@{labels} · {}", row.subject)
    };
}

/// The first line remains visible while the rest can be opened and copied.
pub(super) fn record_result(row: &mut SessionToolUpdatedPayload, result: &str) {
    row.output_items = None;
    if let Some((first, rest)) = result.split_once('\n') {
        row.result = Some(first.to_owned());
        row.body = Some(rest.to_owned());
    } else {
        row.result = Some(result.to_owned());
        row.body = None;
    }
}

impl<'a> Selected<'a, 'a> {
    /// Keep the selected identity for disambiguation only.
    pub(super) fn title(self) -> (&'a str, &'a str) {
        match self {
            Self::Local(entry) => (&entry.id, entry.label()),
            Self::Peer(choice) => (&choice.session.line.id, &choice.session.line.name),
        }
    }
}

/// Distinguish title collisions against the same snapshot that selected the target.
pub(super) struct SessionLabels<'a>(HashMap<&'a str, Option<&'a str>>);

impl SessionDirectoryListing {
    /// Index the identities behind titles in this lookup.
    pub(super) fn labels<'a>(&'a self, reports: &'a Reports) -> SessionLabels<'a> {
        let mut titles = HashMap::new();
        let local = self.entries.iter().map(Selected::Local);
        let remote = reports.sessions.iter().map(Selected::Peer);
        for (id, title) in local.chain(remote).map(Selected::title) {
            let only = titles.entry(title).or_insert(Some(id));
            if *only != Some(id) {
                *only = None;
            }
        }
        SessionLabels(titles)
    }
}

impl SessionLabels<'_> {
    /// A newly created session or offline destination may not be in the original listing.
    pub(super) fn label(&self, target: (&str, &str)) -> String {
        self.label_with_id(target, target.0)
    }

    /// A peer may have a different address for the same identity.
    pub(super) fn label_with_id(&self, (id, title): (&str, &str), display_id: &str) -> String {
        if self.0.get(title).is_some_and(|only| *only != Some(id)) {
            format!("{title} · {display_id}")
        } else {
            title.to_owned()
        }
    }
}
