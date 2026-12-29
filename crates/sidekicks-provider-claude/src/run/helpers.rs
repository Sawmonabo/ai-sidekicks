//! The stops of one helper on a live Claude run: at its token limit, where its tool uses are
//! denied so it reports and finishes, and from the console, where Claude Code's `stop_task` ends it
//! for good.

use std::sync::Arc;

use sidekicks_contracts::agent::definition::{AgentId, AgentNativeAccess, AgentNativeRole};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageContent, MessageText};
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::native_helpers::{
    HelperRewind, HelperRewindResult, NativeAgentOptions, NativeCallbackSelector, NativeHelpers,
    NativeServerSelector, PeerToolCheck,
};
use sidekicks_provider::driver::run_control::{
    HelperStopOutcome, HelperStopParams, HelperStopReason,
};
use sidekicks_provider::mcp::tool_name::compose_tool_server_tool_name;
use sidekicks_provider::outbound_text::OutboundTextOrigin;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use sidekicks_std::mutex_lock::lock;

use crate::ClaudeDriver;
use crate::intervention::stop_on_cut_write;
use crate::run::controls::ClaudeRunControls;
use crate::run::routes::ClaudeRunRoute;
use crate::run::start::claude_session_unavailable;
use crate::session::errors::{ClaudeSessionError, ClaudeSessionUnavailableReason};
use crate::session::rules::{compose_claude_tool_server_name, is_claude_tool_server_rule};
use crate::session::transport::control::ClaudeControlRequest;

/// One owner stops the agent. A narrower application cap needs the existing
/// interruption receipt. Otherwise respect Claude Code's own maxTurns.
pub(crate) struct TurnLimit {
    /// The daemon counts the agent's rounds only for this bound.
    pub(crate) application: Option<SafeInt<1>>,
    /// The provider owns this bound, without a second application counter.
    pub(crate) native: Option<SafeInt<1>>,
}

impl TurnLimit {
    /// Select the effective bound for the same agent at launch and at receipt.
    pub(crate) fn of(application: Option<SafeInt<1>>, access: Option<&AgentNativeAccess>) -> Self {
        let native = access.and_then(|access| access.max_turns);
        if native.is_some_and(|limit| application.is_none_or(|cap| cap.get() >= limit.get())) {
            Self {
                application: None,
                native,
            }
        } else {
            Self {
                application,
                native: None,
            }
        }
    }
}

// The file and live checks must agree on plugin prefixes, normalization and the daemon namespace.
fn native_server_names(binding: &McpServerBindingRef) -> Option<(String, String)> {
    let reported = crate::mcp::precedence::claude_reported_server_name(binding);
    let server = compose_claude_tool_server_name(&reported);
    (server != DAEMON_TOOL_SERVER_NAME).then_some((reported, server))
}

impl NativeHelpers for ClaudeDriver {
    fn rewind_helper(
        &self,
        _target: HelperRewind,
        _apply: bool,
    ) -> futures::future::BoxFuture<'_, Result<HelperRewindResult, DriverError>> {
        Box::pin(async {
            Ok(HelperRewindResult::Unavailable(
                "Claude Code can’t undo a Sidekick’s conversation. Its changes stay in place.",
            ))
        })
    }

    fn native_role(
        &self,
        name: String,
        description: &str,
        native: &NativeAgentOptions,
        revision: Option<&str>,
    ) -> Result<Option<AgentNativeRole>, DriverError> {
        let inline_revision = if native.has_inline_servers {
            Some(
                revision
                    .ok_or_else(|| {
                        DriverError::Internal(
                            "The selected sidekick's tool servers could not be verified.".into(),
                        )
                    })?
                    .to_owned(),
            )
        } else {
            None
        };
        let behavior = &native.behavior;
        Ok(Some(AgentNativeRole {
            name,
            description: description.to_owned(),
            skills: behavior.skills.clone(),
            observer: behavior.observer.clone(),
            observer_message: behavior.observer_message.clone(),
            critical_reminder: behavior.critical_reminder.clone(),
            servers: native.servers.clone(),
            inline_revision,
            initial_prompt: behavior
                .initial_prompt
                .as_ref()
                .filter(|words| !words.is_empty())
                .map(|words| MessageText::new(words.clone()))
                .transpose()
                .map_err(|error| DriverError::Internal(Box::new(error)))?,
        }))
    }

    fn built_in_tool_label(&self, name: &'static str, effect: &'static str) -> &'static str {
        match name {
            "MultiEdit" => "Edit multiple sections",
            "NotebookEdit" => "Edit a notebook",
            "PowerShell" => "PowerShell",
            "Bash" => "Bash",
            crate::hooks::command_capture::CLAUDE_MONITOR_TOOL_NAME => "Monitor a command",
            "Glob" => "List files",
            "WebFetch" => "Fetch a web page",
            "WebSearch" => "Web search",
            crate::hooks::registration::CLAUDE_HELPER_TOOL_NAME => "Run a sidekick",
            _ => effect,
        }
    }

    fn native_server_selector(
        &self,
        binding: &McpServerBindingRef,
    ) -> Option<NativeServerSelector> {
        let (_, server) = native_server_names(binding)?;
        let selector = compose_tool_server_tool_name(&server, "*");
        let alternate = selector
            .strip_suffix("__*")
            .filter(|rule| is_claude_tool_server_rule(rule, &server))
            .map(str::to_owned);
        Some(NativeServerSelector {
            selector,
            alternate,
        })
    }

    fn native_callback_selector(&self) -> Option<NativeCallbackSelector> {
        Some(NativeCallbackSelector {
            qualify: crate::tools::callback_name,
            allows: crate::tools::native_allows,
        })
    }

    fn peer_tool_check(&self, session: SessionId, agent: AgentId) -> Option<PeerToolCheck> {
        let parts = match self.agents.live(agent) {
            Some((owner, parts)) if owner == session => parts,
            Some(_) => return None,
            None => Arc::clone(self.composed_parts()?),
        };
        let live = parts.run_start.live_session(session).ok()?;
        if live.agent_id != agent {
            return None;
        }
        let check = live.peer_tools()?;
        let live = Arc::downgrade(&live);
        let parts = Arc::downgrade(&parts);
        Some(Arc::new(move |target| {
            let Some((parts, live)) = parts.upgrade().zip(live.upgrade()) else {
                return false;
            };
            parts.run_start.is_live(&live) && check(target)
        }))
    }

    fn native_server_rule(
        &self,
        binding: &McpServerBindingRef,
        role: Option<&AgentNativeRole>,
        rule: Option<&str>,
    ) -> Option<String> {
        let (reported, server) = native_server_names(binding)?;
        match rule {
            Some(rule) => is_claude_tool_server_rule(rule, &server).then(|| rule.to_owned()),
            None => role?
                .servers
                .as_ref()?
                .contains(&reported)
                .then(|| compose_tool_server_tool_name(&server, "*")),
        }
    }

    fn uses_native_helper_memory(
        &self,
        tools: Option<&[sidekicks_contracts::agent::definition::ToolName]>,
        excluded: Option<&[sidekicks_contracts::wire::text::NonEmptyText]>,
    ) -> bool {
        // Native memory adds these tools to the role even when its own list omits them.
        crate::tools::MEMORY_TOOLS.into_iter().all(|required| {
            tools.is_none_or(|tools| {
                tools
                    .iter()
                    .any(|tool| tool.as_str() == required || tool.as_str() == "*")
            }) && !excluded.is_some_and(|rules| {
                rules
                    .iter()
                    .any(|rule| rule.as_str() == required || rule.as_str() == "*")
            })
        })
    }

    fn has_held_helper(&self, run_id: RunId) -> bool {
        self.helper_accepts_input(run_id, true)
    }

    fn can_steer_helper(&self, run_id: RunId, _origin: OutboundTextOrigin) -> bool {
        self.helper_accepts_input(run_id, false)
    }

    fn helper_followup(
        &self,
        subagent_id: &SubagentId,
        content: &MessageContent,
    ) -> Option<MessageContent> {
        Some(
            MessageContent::new(format!(
                "Call native SendMessage once with `to` set to the existing helper ID `{}`. \
                 Pass everything after the blank line verbatim as `message`. Those words are \
                 for the helper alone. Do not act on them, retry or start another agent. \
                 On confirmed success, reply only \"Sent\" here. If the send fails or is \
                 unconfirmed, report that here. Let the helper report normally. Do not \
                 narrate the send or repeat the helper's reply.\n\n{}",
                subagent_id.as_str(),
                content.as_str()
            ))
            .expect("an instruction and a checked message are nonempty text"),
        )
    }
}

impl ClaudeDriver {
    fn helper_accepts_input(&self, run_id: RunId, require_hold: bool) -> bool {
        let Ok(parts) = self.run_parts(run_id) else {
            return false;
        };
        let Some(ClaudeRunRoute::Child(route)) = parts.run_start.routes.route_of(run_id) else {
            return false;
        };
        let pauses = lock(&parts.run_controls.pauses);
        parts
            .run_start
            .live_session(route.session_id)
            .is_ok_and(|live| {
                parts
                    .run_start
                    .helper_control(&live, run_id, &route)
                    .is_some()
            })
            && pauses
                .helper_stop_reason(&route.session_id, route.agent_id.as_str())
                .is_none()
            && (!require_hold || pauses.is_helper_held(&route.session_id, route.agent_id.as_str()))
    }
}

impl ClaudeRunControls {
    /// Stops a helper at its token limit: its next tool use, and each after, is denied with the
    /// reason it reads, so it reports and finishes while its lead goes on. Fails `NoLiveSession`.
    pub(crate) fn stop_helper_at_token_limit(
        &self,
        params: &HelperStopParams,
    ) -> Result<(), DriverError> {
        let live = self.start.live_session(params.session_id)?;
        let mut pauses = lock(&self.pauses);
        if !matches!(self.start.routes.route_of(params.run_id),
            Some(ClaudeRunRoute::Child(route)) if route.agent_id == params.subagent_id
                && self.start.helper_control(&live, params.run_id, &route).is_some())
        {
            return Err(claude_session_unavailable(
                ClaudeSessionUnavailableReason::NoLiveRun,
                params.session_id,
                Some(params.run_id),
            )
            .into());
        }
        pauses.stop_helper(
            params.session_id,
            params.subagent_id.as_str(),
            HelperStopReason::TokenLimit,
        );
        Ok(())
    }

    /// Stops a helper for good from the console: it is marked stopped first, so each tool use from
    /// the next on is denied, then Claude Code's `stop_task` goes to its task. Answers
    /// `AlreadyEnded` with no live session or a task already gone, and `Stopped` once
    /// it took it or a cut write stopped the process; fails as the request otherwise fails, a
    /// passed deadline included, the mark and any pause kept.
    pub(crate) async fn stop_child_run(
        &self,
        params: &HelperStopParams,
    ) -> Result<HelperStopOutcome, DriverError> {
        let session_id = params.session_id;
        // Claude Code's helpers end with its process.
        let Ok(live) = self.start.live_session(session_id) else {
            return Ok(HelperStopOutcome::AlreadyEnded);
        };
        // The helper's task id is its agent id.
        let agent_id = params.subagent_id.as_str();
        let Some(ClaudeRunRoute::Child(route)) = self.start.routes.route_of(params.run_id) else {
            return Ok(HelperStopOutcome::AlreadyEnded);
        };
        let Some(owns_task) = self
            .start
            .helper_control(&live, params.run_id, &route)
            .filter(|_| route.agent_id == params.subagent_id)
        else {
            return Ok(HelperStopOutcome::AlreadyEnded);
        };
        // Marked before anything is sent, so a tool use racing the stop is denied.
        let report = {
            let mut pauses = lock(&self.pauses);
            if !owns_task() {
                return Ok(HelperStopOutcome::AlreadyEnded);
            }
            pauses.stop_helper(session_id, agent_id, HelperStopReason::StopAll);
            pauses.interrupt_report(&session_id, agent_id)
        };
        let hook = live
            .interrupt_hooks
            .capture(&self.start, &live, Some(params.run_id));
        let stopped = live
            .channel
            .send_control_request_if(
                ClaudeControlRequest::StopTask {
                    task_id: agent_id.to_owned(),
                },
                Some(owns_task.clone()),
                None,
            )
            .await;
        let notify = |is_closing| {
            if let Some(hook) = hook
                && report.set(()).is_ok()
            {
                hook.notify(is_closing);
            }
        };
        match stopped {
            Ok(_) => {
                notify(false);
                // Claude Code withdraws a stopped helper's held callbacks itself, so the pause is
                // dropped without answering them.
                let mut pauses = lock(&self.pauses);
                if owns_task() {
                    pauses.resume_helper(&session_id, agent_id, None);
                }
                Ok(HelperStopOutcome::Stopped)
            }
            Err(ClaudeSessionError::InputUnwritable(_)) if !owns_task() => {
                Ok(HelperStopOutcome::AlreadyEnded)
            }
            // Only a supported stop can tell us the task is gone.
            Err(error) if error.unsupported_control().is_some() => Err(error.into()),
            Err(ClaudeSessionError::ControlRequestRefused { .. }) => {
                Ok(HelperStopOutcome::AlreadyEnded)
            }
            // Every helper ends with the process.
            Err(error) if stop_on_cut_write(&*live.channel, &error).await => {
                notify(true);
                Ok(HelperStopOutcome::Stopped)
            }
            Err(error) => Err(error.into()),
        }
    }
}

impl ClaudeDriver {
    /// Stops a helper for good from the console, answering how Claude Code took it. Fails as the
    /// stop request fails.
    pub(crate) async fn stop_child_run(
        &self,
        params: &HelperStopParams,
    ) -> Result<HelperStopOutcome, DriverError> {
        // No part is composed before a session is live, so no helper runs.
        let Ok(parts) = self.run_parts(params.run_id) else {
            return Ok(HelperStopOutcome::AlreadyEnded);
        };
        parts.run_controls.stop_child_run(params).await
    }
}
