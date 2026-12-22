//! A tool call Claude Code holds on a `can_use_tool` ask: the question tool's ask goes to the
//! questions card and the plan tool's is held for its verdict; any other is read for what the call
//! would do and handed to the approval pipeline once its run admits it. An ask its run does not
//! admit is denied, so Claude Code never waits on an ask no card will answer.

use serde_json::Value;
use sidekicks_provider::port::permission_ask::ProviderPermissionAsk;

use super::answers::{
    ClaudeHeldAsk, ClaudeQuestionRoute, UNADMITTED_ASK_REASON, compose_claude_ask_deny,
};
use super::pending::HeldRequest;
use super::{
    AdmitRefusal, ClaudeInboundRequests, ClaudeRequestSession, attribute_claude_request,
    read_input, record_hand_off_failure, record_unattributed,
};
use crate::delivery::ask_action::read_claude_ask_action;
use crate::event_normalizer::{CLAUDE_PLAN_EXIT_TOOL_NAME, CLAUDE_QUESTION_TOOL_NAME};
use crate::session::transport::inbound::ClaudeToolUseAsk;

impl ClaudeInboundRequests {
    /// Takes Claude Code's `can_use_tool` ask `request_id`, attributed to its run: the question
    /// and plan tools go their own ways, and any other call is admitted on its run and handed to
    /// the approval pipeline; one its run does not admit is denied and its command's window closed,
    /// since the call never runs.
    pub(super) async fn take_tool_ask(
        &self,
        session: &ClaudeRequestSession<'_>,
        request_id: String,
        ask: ClaudeToolUseAsk,
    ) {
        let session_id = session.stream.session_id();
        let run = attribute_claude_request(
            &self.dependencies.routes,
            session_id,
            ask.agent_id.as_deref(),
        );
        let (Some(tool_name), Some(run)) = (ask.tool_name.filter(|name| !name.is_empty()), run)
        else {
            record_unattributed(session, "can_use_tool", &request_id);
            return;
        };
        let input = read_input(ask.input.as_deref());
        let tool_call_id = ask.tool_use_id.filter(|id| !id.is_empty());
        if tool_name == CLAUDE_QUESTION_TOOL_NAME {
            self.ask_question(session, request_id, &run, ClaudeQuestionRoute::Ask, input)
                .await;
            return;
        }
        // A plan is held for its verdict, never put to the approval pipeline.
        if tool_name == CLAUDE_PLAN_EXIT_TOOL_NAME {
            self.hold_plan(session, request_id, &run, tool_call_id.as_deref(), input)
                .await;
            return;
        }
        let is_flagged = ask.suppress_always_allow_rule == Some(true);
        let reason = ask.decision_reason_type.as_deref();
        let reading = read_claude_ask_action(&tool_name, &input, is_flagged, reason);
        let prompt = ask.title.filter(|title| !title.is_empty()).or(ask
            .description
            .filter(|description| !description.is_empty()));
        let held = HeldRequest::Ask(ClaudeHeldAsk {
            input: input.clone(),
            action: reading.action.clone(),
            tool_use_id: tool_call_id.clone(),
        });
        let admitted = match self
            .admit(
                session,
                &request_id,
                &run,
                tool_call_id.as_deref(),
                held,
                "control_request/can_use_tool",
            )
            .await
        {
            Ok((admitted, _admission, _let_go)) => admitted,
            // Its run did not take it, yet Claude Code still waits on it, so the call is denied.
            Err(AdmitRefusal::Refused) => {
                self.answer(
                    session,
                    request_id,
                    &compose_claude_ask_deny(UNADMITTED_ASK_REASON),
                )
                .await;
                if let Some(tool_use_id) = &tool_call_id {
                    self.close_unrun(session_id, tool_use_id);
                }
                return;
            }
            Err(AdmitRefusal::LetGo) => return,
        };
        let Some(port) = self.dependencies.permission_asks.port().cloned() else {
            return;
        };
        let mcp_tool = session.live.mcp_tool_ask(
            ask.mcp_server
                .as_ref()
                .and_then(|server| server.name.as_deref()),
            ask.mcp_server
                .as_ref()
                .and_then(|server| server.source.as_deref()),
            tool_call_id.as_deref(),
        );
        let must_ask = mcp_tool
            .as_ref()
            .is_some_and(|tool| tool.approval_mode.is_some());
        let permission_ask = ProviderPermissionAsk {
            session_id,
            run_id: run.run_id,
            request_id,
            tool_name,
            input: Value::Object(input),
            action: reading.action,
            mcp_tool,
            rule_scopes: if must_ask {
                Vec::new()
            } else {
                reading.rule_scopes
            },
            is_provider_flagged: reading.is_provider_flagged,
            is_asked_by_rule: reading.is_asked_by_rule,
            tool_call_id,
            prompt,
            correction_of: None,
        };
        tokio::spawn(async move {
            if let Err(error) = port.take_ask(permission_ask).await {
                record_hand_off_failure(session_id, admitted, error.as_ref());
            }
        });
    }
}
