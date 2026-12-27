//! A tool call Claude Code holds on a `can_use_tool` ask: the question tool's ask goes to the
//! questions card and the plan tool's is held for its verdict; any other is read for what the call
//! would do and handed to the approval pipeline once its run admits it. If the run refuses it or
//! the pipeline fails to take it, deny the call while Claude Code still holds it.

use std::sync::Arc;

use serde_json::Value;
use sidekicks_contracts::approval::action::ApprovalEditFollowUp;
use sidekicks_contracts::place::Place;
use sidekicks_policy::ask_rule::CommandPattern;
use sidekicks_provider::port::permission_ask::{
    AgentNoteGrant, CommandRuleOffer, CommandSyntax, ProviderPermissionAsk,
    ProviderPermissionAskWithdrawal,
};

use super::answers::{
    ClaudeHeldAsk, ClaudeQuestionRoute, UNADMITTED_ASK_REASON, compose_claude_ask_deny,
};
use super::pending::{HeldRequest, UnsentAnswer, write_answer};
use super::{
    AdmitRefusal, ClaudeInboundRequests, ClaudeRequestAnswerError, ClaudeRequestSession,
    attribute_claude_request, read_input, record_hand_off_failure, record_unattributed,
};
use crate::delivery::ask_action::read_claude_ask_action;
use crate::delivery::file_tool_writes::ClaudeFileTool;
use crate::event_normalizer::CLAUDE_QUESTION_TOOL_NAME;
use crate::run::routes::ClaudeBoundRun;
use crate::session::transport::channel::ClaudeControlGuard;
use crate::session::transport::inbound::{ClaudeInboundRequestId, ClaudeToolUseAsk};
use crate::spawn::settings::CLAUDE_SHELL_TOOL_NAME;

impl ClaudeInboundRequests {
    /// Takes Claude Code's `can_use_tool` ask `request_id`, attributed to its run: the question
    /// and plan tools go their own ways, and any other call is admitted on its run and handed to
    /// the approval pipeline; one its run does not admit is denied and its command's window closed,
    /// since the call never runs.
    pub(super) async fn take_tool_ask(
        &self,
        session: &ClaudeRequestSession<'_>,
        request_id: ClaudeInboundRequestId,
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
            record_unattributed(session, "can_use_tool", &request_id.wire);
            return;
        };
        let tool_call_id = ask.tool_use_id.filter(|id| !id.is_empty());
        // A plan is held for its verdict, never put to the approval pipeline.
        if let Some(plan) = ask.plan {
            self.hold_plan(session, request_id, &run, tool_call_id.as_deref(), *plan)
                .await;
            return;
        }
        let input = read_input(ask.input.as_deref());
        if tool_name == CLAUDE_QUESTION_TOOL_NAME {
            self.ask_question(session, request_id, &run, ClaudeQuestionRoute::Ask, input)
                .await;
            return;
        }
        let is_flagged = ask.suppress_always_allow_rule == Some(true);
        let reason = ask.decision_reason_type.as_deref();
        let reading = read_claude_ask_action(&tool_name, &input, is_flagged, reason);
        let prompt = ask.title.filter(|title| !title.is_empty()).or(ask
            .description
            .filter(|description| !description.is_empty()));
        let (command_rule, suggestions) = if tool_name == CLAUDE_SHELL_TOOL_NAME
            && reading.action.command_line().is_some()
            && !is_flagged
        {
            ask.permission_suggestions
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Vec<Value>>(raw.get()).ok())
                .and_then(command_suggestions)
                .map_or_else(
                    || (None, Vec::new()),
                    |(offer, suggestions)| (Some(offer), suggestions),
                )
        } else {
            (None, Vec::new())
        };
        let agent_notes = if tool_name == "Read"
            || matches!(
                ClaudeFileTool::of(&tool_name),
                Some(ClaudeFileTool::Edit | ClaudeFileTool::Write)
            ) {
            self.agent_notes(session, &run, ask.agent_id.as_deref())
        } else {
            None
        };
        let edit_follow_up = (reading.action.command_syntax() == Some(CommandSyntax::PowerShell))
            .then_some(ApprovalEditFollowUp::CheckAgain);
        let mcp_grant = session
            .live
            .mcp_tool_ask(
                ask.mcp_server
                    .as_ref()
                    .and_then(|server| server.name.as_deref()),
                ask.mcp_server
                    .as_ref()
                    .and_then(|server| server.source.as_deref()),
                tool_call_id.as_deref(),
                ask.agent_id.as_deref(),
                Some(&tool_name),
            )
            .await;
        let mcp_tool = mcp_grant.as_ref().map(|grant| grant.tool.clone());
        let held = HeldRequest::Ask(ClaudeHeldAsk {
            mcp_grant: mcp_grant.map(Arc::new),
            edit_follow_up,
            suggestions,
            input: input.clone(),
            editable_member: reading.editable_member,
            tool_use_id: tool_call_id.clone(),
        });
        let (admitted, admission, let_go) = match self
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
            Ok(held) => held,
            // Its run did not take it, yet Claude Code still waits on it, so the call is denied.
            Err(AdmitRefusal::Refused) => {
                let refusal = self.dependencies.command_windows.begin_refusal(
                    session_id,
                    session.live.process_identity,
                    tool_call_id.as_deref(),
                );
                let written = self
                    .answer(
                        session,
                        request_id,
                        &compose_claude_ask_deny(UNADMITTED_ASK_REASON),
                    )
                    .await;
                if written && let Some(refusal) = refusal {
                    refusal.written();
                }
                return;
            }
            Err(AdmitRefusal::LetGo) => return,
        };
        let port = self.dependencies.permission_asks.require_port().cloned();
        let cannot_remember = mcp_tool.as_ref().is_some_and(|tool| !tool.can_remember())
            || ((tool_name == CLAUDE_SHELL_TOOL_NAME || reading.action.command_line().is_some())
                && command_rule.is_none());
        let permission_ask = ProviderPermissionAsk {
            agent_notes,
            session_id,
            run_id: run.run_id,
            request_id: admission.to_string(),
            tool_name,
            input: Value::Object(input),
            action: reading.action,
            command_rule,
            mcp_tool,
            rule_scopes: if cannot_remember {
                Vec::new()
            } else {
                reading.rule_scopes
            },
            is_provider_flagged: reading.is_provider_flagged,
            is_asked_by_rule: reading.is_asked_by_rule,
            tool_call_id: tool_call_id.clone(),
            prompt,
            edit_follow_up,
            correction_of: None,
        };
        let tables = Arc::clone(&self.tables);
        let channel = Arc::clone(&session.channel);
        let windows = Arc::clone(&self.dependencies.command_windows);
        let process = session.live.process_identity;
        tokio::spawn(async move {
            if let_go.is_cancelled() {
                return;
            }
            match &port {
                Ok(port) => match port.take_ask(permission_ask).await {
                    Ok(()) if !let_go.is_cancelled() => return,
                    Ok(()) => {}
                    Err(error) => record_hand_off_failure(session_id, admitted, error.as_ref()),
                },
                Err(error) => record_hand_off_failure(session_id, admitted, error),
            }

            // Intake can fail after an automatic answer or while a person answers a recovered
            // card. Only the original admission can still need a refusal.
            if !let_go.is_cancelled() {
                let refusal = windows.begin_refusal(session_id, process, tool_call_id.as_deref());
                let denial =
                    compose_claude_ask_deny("The approval service could not answer this call.");
                match write_answer(
                    &tables,
                    &*channel,
                    session_id,
                    &request_id.wire,
                    admission,
                    &denial,
                    UnsentAnswer::StopProcess,
                )
                .await
                {
                    Ok(()) => {
                        if let Some(refusal) = refusal {
                            refusal.written();
                        }
                    }
                    Err(ClaudeRequestAnswerError::NotHeld { sent: false, .. }) => {
                        if !let_go.is_cancelled() {
                            return;
                        }
                    }
                    Err(error) => record_hand_off_failure(session_id, admitted, &error),
                }
            }
            // A withdrawal may have raced the card opening, or intake failed with a card held.
            if let Ok(port) = port
                && let Err(error) = port
                    .withdraw_ask(ProviderPermissionAskWithdrawal {
                        session_id,
                        request_id: admission.to_string(),
                    })
                    .await
            {
                record_hand_off_failure(session_id, admitted, error.as_ref());
            }
        });
    }

    // Capture the original agent and memory setting before admission can wait.
    // A helper without its own declaration cannot inherit the lead's notes.
    fn agent_notes(
        &self,
        session: &ClaudeRequestSession<'_>,
        run: &ClaudeBoundRun,
        helper: Option<&str>,
    ) -> Option<Arc<AgentNoteGrant>> {
        let live = session.live;
        let session_id = live.session_id;
        let legs = &live.spawn_bound_legs;
        let memory = live.inspector_reads.memory_grant(live)?;
        let routes = Arc::clone(&self.dependencies.routes);
        let (folders, current): (_, ClaudeControlGuard) = match helper {
            Some(id) => {
                let (run_id, route) = routes.child_route_for(session_id, id)?;
                if run_id != run.run_id || route.binding_id != run.binding_id || route.is_refused {
                    return None;
                }
                let active = routes.watch_helper(run_id, &route);
                (
                    legs.user_memory_folders(Some(route.role.as_deref()?)),
                    Arc::new(move || memory() && active()),
                )
            }
            None => {
                let turn = routes.watch_lead(session_id);
                let run = run.clone();
                (
                    legs.user_memory_folders(None),
                    Arc::new(move || {
                        memory()
                            && matches!(turn.has_changed(), Ok(false))
                            && routes.lead_run_on(session_id).as_ref() == Some(&run)
                    }),
                )
            }
        };
        let mut folders = folders.into_iter();
        Some(Arc::new(AgentNoteGrant {
            folder: folders.next()?,
            alias: folders.next(),
            place: legs
                .guest
                .as_ref()
                .map(|guest| Place::Wsl(guest.place.clone())),
            current,
        }))
    }
}

// Keep only command allows. A change of mode or an added directory would grant more than
// the button names. Preserve the update groups and native syntax for the actual answer.
fn command_suggestions(suggestions: Vec<Value>) -> Option<(CommandRuleOffer, Vec<Value>)> {
    let updates: Vec<_> = suggestions
        .into_iter()
        .filter(|update| update["type"] == "addRules" && update["behavior"] == "allow")
        .collect();
    let mut patterns = Vec::new();
    for update in &updates {
        for rule in update["rules"].as_array()? {
            if rule["toolName"] != CLAUDE_SHELL_TOOL_NAME {
                return None;
            }
            let pattern = rule["ruleContent"]
                .as_str()
                .filter(|text| !text.trim().is_empty())?;
            let prefix = pattern
                .strip_suffix(":*")
                .or_else(|| pattern.strip_suffix(" *"));
            patterns.push(CommandPattern {
                native: pattern.to_owned(),
                prefix: prefix.map(str::to_owned),
            });
        }
    }
    if patterns.is_empty() {
        return None;
    }
    Some((CommandRuleOffer::Suggested { patterns }, updates))
}
