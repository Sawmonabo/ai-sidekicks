//! The hooks the daemon registers on the wire in each Claude Code process's `initialize`: each one
//! is answered over the same channel as a `hook_callback`, so nothing is written to any settings
//! file and the person's own hooks are untouched.

use std::collections::BTreeMap;
use std::time::Duration;

use sidekicks_provider::driver::session_control::{SubagentDefinition, SubagentPolicy};
use sidekicks_provider::mcp::tool_name::TOOL_SERVER_TOOL_PREFIX;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;

use crate::event_normalizer::CLAUDE_QUESTION_TOOL_NAME;
use crate::hooks::command_capture::{CLAUDE_BASH_TOOLS, compose_command_capture_matcher};
use crate::session::transport::control::{
    ClaudeAgentDefinition, ClaudeControlRequest, ClaudeHookMatcher, ClaudeHooks,
    ClaudeSdkMcpServerConfig,
};

/// Claude Code's own cap on a wait it times, in milliseconds: about 24.8 days.
const CLAUDE_CODE_TIMEOUT_CAP_MILLISECONDS: u64 = 2_147_483_647;

/// How long Claude Code waits on a held callback, in seconds: the largest whole second under
/// Claude Code's own cap. Without it a callback left unanswered is canceled after Claude Code's own
/// ten minutes.
const CLAUDE_HOOK_HOLD_TIMEOUT_SECONDS: u64 = CLAUDE_CODE_TIMEOUT_CAP_MILLISECONDS / 1000;

/// How long a paused helper's call is held before the daemon answers it to be made again: one day
/// short of the timeout, so a clock set back or a late wake still answers it in time.
pub(crate) const CLAUDE_HOOK_HOLD_RENEWAL_AFTER: Duration =
    Duration::from_secs(CLAUDE_HOOK_HOLD_TIMEOUT_SECONDS - 24 * 60 * 60);

/// The helper tool's name on the wire. The process's `system/init` advertises it as `Task`, but a
/// matcher written against that name never fires.
pub(crate) const CLAUDE_HELPER_TOOL_NAME: &str = "Agent";

/// The tool a lead or a helper sends a message to a helper with, which may resume it.
pub(crate) const CLAUDE_MESSAGE_TOOL_NAME: &str = "SendMessage";

/// The settings files whose change the daemon reads Claude Code's settings again after, by the
/// source the change hook names: every one but the skills folder.
const CLAUDE_SETTINGS_SOURCES_MATCHER: &str = "^(user|project|local|policy)_settings$";

/// A hook the daemon registers, by what answers it; its callback id names it on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeHookCallback {
    /// Returns the destination's plan after Claude Code compacts its context.
    ResupplyPlan,
    /// Holds a tool call while the run is paused.
    PauseBeforeTool,
    /// Holds the turn after a batch of tool calls while the run is paused.
    PauseAfterBatch,
    /// Answers the question tool and lets the daemon's own tools run.
    QuestionBridge,
    /// Sends a call with an MCP override to the daemon's approval gate.
    McpToolCheck,
    /// Records a tool call the provider denied.
    PermissionDenied,
    /// Refuses a Bash or Monitor command that starts a separate unmanaged provider session.
    BackgroundWork,
    /// Adds delivery notes at the head of the next turn.
    DeliveryAtPrompt,
    /// Adds delivery notes when a failed tool ends a step.
    DeliveryAfterFailure,
    /// Hands the lead its delivery notes or a helper its waiting words after its tool call.
    HelperSteerAfterTool,
    /// Hands a helper the person's waiting words as it finishes, so it goes on.
    HelperSteerAtStop,
    /// Closes the window of a command that ran with no wrapper once its call ends.
    CaptureAfterTool,
    /// Closes the window of a command that ran with no wrapper once its call fails.
    CaptureAfterFailedTool,
    /// Forgets what a helper call asked for once the call fails, so no start will take it.
    HelperCallFailed,
    /// Reads the settings Claude Code dropped again once a settings file changes.
    SettingsChanged,
    /// Refuses a message call aimed at another session, pointing the model at `session_send`.
    PeerSend,
    /// Hands the idle sleep the session's jobs Claude Code lists as the session's turn ends.
    ReadJobsAtStop,
}

/// A dialog the daemon declares it draws, by the choice it asks the person.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeDialogKind {
    /// Retry a refused reply on a fallback model, or not.
    Refusal,
    /// Spend usage credits past the plan's limit, or not.
    UsageCredits,
}

/// Brings up a process with the daemon's hooks, helper definitions, dialogs and tool servers.
pub(crate) fn compose_claude_initialize_request(
    subagent_policy: Option<&SubagentPolicy>,
    agent_pack: &[sidekicks_provider::driver::native_helpers::PackAgent],
    in_process_servers: Vec<String>,
    wrapped: bool,
    has_hand_off_plan: bool,
) -> ClaudeControlRequest {
    let held = |matcher: Option<String>, hook: ClaudeHookCallback| ClaudeHookMatcher {
        matcher,
        hook_callback_ids: vec![hook.id()],
        timeout: Some(CLAUDE_HOOK_HOLD_TIMEOUT_SECONDS),
    };
    let unheld = |matcher: Option<String>, hook: ClaudeHookCallback| ClaudeHookMatcher {
        matcher,
        hook_callback_ids: vec![hook.id()],
        timeout: None,
    };
    // The question tool and every daemon tool, which at Sandboxed run only through this hook.
    let question_bridge_matcher = format!(
        "^({CLAUDE_QUESTION_TOOL_NAME}|{TOOL_SERVER_TOOL_PREFIX}{DAEMON_TOOL_SERVER_NAME}__.*)$"
    );
    let pre_tool_use = vec![
        held(None, ClaudeHookCallback::PauseBeforeTool),
        unheld(
            Some(format!("^{TOOL_SERVER_TOOL_PREFIX}")),
            ClaudeHookCallback::McpToolCheck,
        ),
        held(
            Some(question_bridge_matcher),
            ClaudeHookCallback::QuestionBridge,
        ),
        unheld(
            Some(format!("^({})$", CLAUDE_BASH_TOOLS.join("|"))),
            ClaudeHookCallback::BackgroundWork,
        ),
        held(
            Some(format!("^{CLAUDE_MESSAGE_TOOL_NAME}$")),
            ClaudeHookCallback::PeerSend,
        ),
    ];
    let mut agents = match subagent_policy {
        Some(SubagentPolicy::Enabled { definitions, .. }) => compose_claude_agents(definitions),
        _ => BTreeMap::new(),
    };
    if !matches!(subagent_policy, Some(SubagentPolicy::Disabled {})) {
        agents.extend(agent_pack.iter().map(crate::agent_list::stand_in));
    }
    ClaudeControlRequest::Initialize {
        disallowed_tools: None,
        hooks: Some(ClaudeHooks {
            session_start: if has_hand_off_plan {
                vec![unheld(
                    Some("compact".to_owned()),
                    ClaudeHookCallback::ResupplyPlan,
                )]
            } else {
                Vec::new()
            },
            user_prompt_submit: vec![unheld(None, ClaudeHookCallback::DeliveryAtPrompt)],
            pre_tool_use,
            post_tool_use: vec![
                unheld(None, ClaudeHookCallback::HelperSteerAfterTool),
                unheld(
                    Some(compose_command_capture_matcher(wrapped)),
                    ClaudeHookCallback::CaptureAfterTool,
                ),
            ],
            post_tool_use_failure: vec![
                unheld(None, ClaudeHookCallback::DeliveryAfterFailure),
                unheld(
                    Some(compose_command_capture_matcher(wrapped)),
                    ClaudeHookCallback::CaptureAfterFailedTool,
                ),
                unheld(
                    Some(format!("^{CLAUDE_HELPER_TOOL_NAME}$")),
                    ClaudeHookCallback::HelperCallFailed,
                ),
            ],
            post_tool_batch: vec![unheld(None, ClaudeHookCallback::PauseAfterBatch)],
            permission_denied: vec![unheld(None, ClaudeHookCallback::PermissionDenied)],
            subagent_stop: vec![unheld(None, ClaudeHookCallback::HelperSteerAtStop)],
            config_change: vec![unheld(
                Some(CLAUDE_SETTINGS_SOURCES_MATCHER.to_owned()),
                ClaudeHookCallback::SettingsChanged,
            )],
            stop: vec![unheld(None, ClaudeHookCallback::ReadJobsAtStop)],
        }),
        agents: (!agents.is_empty()).then_some(agents),
        supported_dialog_kinds: Some(
            ClaudeDialogKind::ALL
                .into_iter()
                .map(ClaudeDialogKind::as_str)
                .collect(),
        ),
        per_task_stop_affordance: Some(true),
        sdk_mcp_server_configs: in_process_servers
            .iter()
            .any(|name| name == DAEMON_TOOL_SERVER_NAME)
            .then(|| {
                BTreeMap::from([(
                    DAEMON_TOOL_SERVER_NAME.to_owned(),
                    ClaudeSdkMcpServerConfig {
                        timeout: CLAUDE_CODE_TIMEOUT_CAP_MILLISECONDS,
                    },
                )])
            }),
        sdk_mcp_servers: (!in_process_servers.is_empty()).then_some(in_process_servers),
    }
}

impl ClaudeHookCallback {
    /// Every hook, so a callback id is read back against each.
    const ALL: [Self; 17] = [
        Self::ResupplyPlan,
        Self::PauseBeforeTool,
        Self::PauseAfterBatch,
        Self::QuestionBridge,
        Self::McpToolCheck,
        Self::PermissionDenied,
        Self::BackgroundWork,
        Self::DeliveryAtPrompt,
        Self::DeliveryAfterFailure,
        Self::HelperSteerAfterTool,
        Self::HelperSteerAtStop,
        Self::CaptureAfterTool,
        Self::CaptureAfterFailedTool,
        Self::HelperCallFailed,
        Self::SettingsChanged,
        Self::PeerSend,
        Self::ReadJobsAtStop,
    ];

    /// The callback id the hook is registered under.
    pub(crate) const fn id(self) -> &'static str {
        match self {
            Self::ResupplyPlan => "sidekicks-resupply-plan",
            Self::PauseBeforeTool => "sidekicks-pause-before-tool",
            Self::PauseAfterBatch => "sidekicks-pause-after-batch",
            Self::QuestionBridge => "sidekicks-question-bridge",
            Self::McpToolCheck => "sidekicks-mcp-tool-check",
            Self::PermissionDenied => "sidekicks-permission-denied",
            Self::BackgroundWork => "sidekicks-background-claude",
            Self::DeliveryAtPrompt => "sidekicks-delivery-at-prompt",
            Self::DeliveryAfterFailure => "sidekicks-delivery-after-failure",
            Self::HelperSteerAfterTool => "sidekicks-helper-steer-after-tool",
            Self::HelperSteerAtStop => "sidekicks-helper-steer-at-stop",
            Self::CaptureAfterTool => "sidekicks-capture-after-tool",
            Self::CaptureAfterFailedTool => "sidekicks-capture-after-failed-tool",
            Self::HelperCallFailed => "sidekicks-helper-call-failed",
            Self::SettingsChanged => "sidekicks-settings-changed",
            Self::PeerSend => "sidekicks-peer-send",
            Self::ReadJobsAtStop => "sidekicks-read-jobs-at-stop",
        }
    }

    /// The hook a `hook_callback`'s `callback_id` names, or `None` for an id the daemon never
    /// registered.
    pub(crate) fn of(callback_id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|hook| hook.id() == callback_id)
    }
}

impl ClaudeDialogKind {
    /// Every dialog the daemon declares.
    pub(crate) const ALL: [Self; 2] = [Self::Refusal, Self::UsageCredits];

    /// The dialog kind as Claude Code's wire names it.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Refusal => "refusal_fallback_prompt",
            Self::UsageCredits => "fable_overage_consent_prompt",
        }
    }
}

/// The named helper definitions for session initialization and the resting session listing.
pub(crate) fn compose_claude_agents(
    definitions: &[SubagentDefinition],
) -> BTreeMap<String, ClaudeAgentDefinition> {
    definitions
        .iter()
        .map(|definition| {
            (
                definition.name.clone(),
                ClaudeAgentDefinition {
                    description: definition.description.clone(),
                    prompt: definition.prompt(),
                    model: definition
                        .model
                        .as_ref()
                        .map(|model| model.as_str().to_owned()),
                    tools: definition.tools.clone(),
                    hooks: definition.hooks.clone(),
                    memory: definition.memory.as_ref().and_then(
                        sidekicks_provider::driver::agent_run::memory::AgentMemory::native_scope,
                    ),
                    effort: definition
                        .effort
                        .as_ref()
                        .map(|effort| effort.as_str().to_owned()),
                },
            )
        })
        .collect()
}
