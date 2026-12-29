//! The hooks the daemon registers on the wire in each Claude Code process's `initialize`: each one
//! is answered over the same channel as a `hook_callback`, so nothing is written to any settings
//! file and the person's own hooks are untouched.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use sidekicks_contracts::agent::definition::{AgentNativeAccess, AgentNativeRole};
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_provider::driver::agent_run::AgentSettings;
use sidekicks_provider::driver::native_helpers::{HelperBehavior, HelperServer, PortableTool};
use sidekicks_provider::driver::session_control::{SubagentDefinition, SubagentPolicy};
use sidekicks_provider::mcp::tool_name::{TOOL_SERVER_TOOL_PREFIX, compose_tool_server_tool_name};
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;

use crate::event_normalizer::CLAUDE_QUESTION_TOOL_NAME;
use crate::hooks::command_capture::{CLAUDE_BASH_TOOLS, compose_command_capture_matcher};
use crate::session::rules::compose_claude_tool_server_name;
use crate::session::transport::control::{
    ClaudeAgentDefinition, ClaudeAgentEffort, ClaudeControlRequest, ClaudeHookMatcher, ClaudeHooks,
    ClaudeSdkMcpServerConfig,
};
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::tools::{ClaudeAgentTools, server_name};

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
    /// Returns the plan after compaction or its local transcript path at the next prompt.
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

/// The launch's effective switch-offs. Inline servers cannot override managed configuration.
#[derive(Clone, Copy)]
pub(crate) struct HelperServers<'a> {
    /// Resolved declarations at this launch, keyed by provider name.
    pub(crate) bindings: &'a HashMap<McpServerName, McpServerBindingRef>,
    /// Exclusions from the active account, project and chat.
    pub(crate) switches: &'a [String],
    /// Rejected declarations at this project.
    pub(crate) rejected: &'a [String],
    /// The administrator supplies the only declarations.
    pub(crate) managed: bool,
}

#[derive(Clone, Copy)]
enum ServerSource {
    Configured,
    Inline,
}

impl HelperServers<'_> {
    fn allowed(
        &self,
        name: &str,
        source: ServerSource,
        tools: Option<&ClaudeAgentTools<'_>>,
    ) -> bool {
        if name == DAEMON_TOOL_SERVER_NAME || self.switches.iter().any(|off| off == name) {
            return false;
        }
        let rejected = self.rejected.iter().any(|project| project == name);
        if !rejected && tools.is_none() {
            return true;
        }
        let binding = self
            .bindings
            .iter()
            .find_map(|(key, binding)| (key.as_str() == name).then_some(binding));
        // A rejection belongs to the project's .mcp.json entry. A reference can
        // still use a resolved winner. Inline declarations supply their own config.
        if rejected {
            let Some(loaded) = binding else {
                return false;
            };
            if self.managed
                || matches!(source, ServerSource::Inline)
                || !matches!(
                    loaded,
                    McpServerBindingRef::Local { .. } | McpServerBindingRef::User { .. }
                )
                || server_name(self.bindings, loaded, false).is_none()
            {
                return false;
            }
        }
        tools.is_none_or(|scope| {
            binding.map_or_else(
                || scope.allows_server(name),
                |loaded| scope.allows_binding(self.bindings, loaded),
            )
        })
    }

    // The app picker selects a whole server. Only a unique provider binding can
    // supply its qualified rule, including any plugin prefix or connector folding.
    fn selected_rule(&self, name: &str, tools: Option<&ClaudeAgentTools<'_>>) -> Option<String> {
        let selected = self
            .bindings
            .values()
            .find(|binding| binding.server_name().as_str() == name)?;
        let reported = server_name(self.bindings, selected, true)?;
        if !self.allowed(reported.as_str(), ServerSource::Configured, tools) {
            return None;
        }
        let server = compose_claude_tool_server_name(reported.as_str());
        Some(compose_tool_server_tool_name(&server, "*"))
    }

    fn admitted(
        &self,
        entries: &[HelperServer],
        tools: Option<&ClaudeAgentTools<'_>>,
    ) -> Vec<HelperServer> {
        entries
            .iter()
            .filter_map(|entry| match entry {
                HelperServer::Named(name) => self
                    .allowed(name, ServerSource::Configured, tools)
                    .then(|| entry.clone()),
                HelperServer::Inline(servers) if !self.managed => {
                    let mut entries = servers.clone();
                    entries.retain(|name, _| self.allowed(name, ServerSource::Inline, tools));
                    (!entries.is_empty()).then_some(HelperServer::Inline(entries))
                }
                HelperServer::Inline(_) => None,
            })
            .collect()
    }
}

/// The chosen main agent uses the original definition even after a pack refresh.
/// Hold private server declarations only until this process is initialized.
pub(crate) struct MainAgent<'a> {
    /// The selected agent's native role at launch.
    pub(crate) role: &'a AgentNativeRole,
    /// Instructions and tools for this agent.
    pub(crate) settings: &'a AgentSettings,
    /// Native restrictions that remain in force for this process.
    pub(crate) access: &'a AgentNativeAccess,
    /// Server declarations to check against this launch's grants.
    pub(crate) servers: Option<Vec<HelperServer>>,
}

impl MainAgent<'_> {
    fn definition(
        self,
        legs: &ClaudeSpawnBoundLegs,
        grants: Option<&HelperServers<'_>>,
    ) -> ClaudeAgentDefinition {
        // The queue delivers initialPrompt as its own turn after permission and
        // binding checks. Claude's automatic submission would precede those checks.
        let observers = !matches!(legs.subagent_policy, Some(SubagentPolicy::Disabled {}));
        ClaudeAgentDefinition {
            description: self.role.description.clone(),
            prompt: self.settings.instructions().into_owned(),
            behavior: HelperBehavior {
                skills: self.role.skills.clone(),
                observer: self.role.observer.clone().filter(|_| observers),
                observer_message: self.role.observer_message.clone().filter(|_| observers),
                critical_reminder: self.role.critical_reminder.clone(),
                ..HelperBehavior::default()
            },
            mcp_servers: self.servers.map(|entries| {
                grants.map_or_default(|grants| {
                    grants.admitted(&entries, ClaudeAgentTools::of(legs).as_ref())
                })
            }),
            tools: self
                .settings
                .tool_allowlist
                .as_ref()
                .map(|tools| tools.iter().map(|name| name.as_str().to_owned()).collect()),
            disallowed_tools: self.access.disallowed_tools.clone(),
            // The existing launch owns the actual model, effort, turn bound
            // and hooks. The prompt already includes the authorized memory head.
            max_turns: None,
            hooks: None,
            memory: None,
            model: None,
            effort: None,
        }
    }
}

/// Brings up a process with the daemon's hooks, helper definitions, dialogs and tool servers.
pub(crate) fn compose_claude_initialize_request(
    legs: &ClaudeSpawnBoundLegs,
    servers: Option<HelperServers<'_>>,
    main: Option<MainAgent<'_>>,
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
    let subagent_policy = legs.subagent_policy.as_ref();
    let mut agents = match subagent_policy {
        Some(SubagentPolicy::Enabled { definitions, .. }) => {
            let callbacks = if in_process_servers
                .iter()
                .any(|server| server == DAEMON_TOOL_SERVER_NAME)
            {
                crate::agent_list::bridge_listing(legs, None).callbacks
            } else {
                Vec::new()
            };
            compose_claude_agents(definitions, servers.as_ref(), legs, &callbacks)
        }
        _ => BTreeMap::new(),
    };
    if let Some(main) = main {
        agents.insert(
            main.role.name.clone(),
            main.definition(legs, servers.as_ref()),
        );
    }
    // A resume can reuse a saved system prompt. Supply the local path at prompt submission,
    // separately from delivery notes so their response and acknowledgment stay exact.
    let mut user_prompt_submit = vec![unheld(None, ClaudeHookCallback::DeliveryAtPrompt)];
    if has_hand_off_plan && legs.planning_transcript.is_some() {
        user_prompt_submit.push(unheld(None, ClaudeHookCallback::ResupplyPlan));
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
            user_prompt_submit,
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
        forward_subagent_text: None,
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
fn compose_claude_agents(
    definitions: &[SubagentDefinition],
    servers: Option<&HelperServers<'_>>,
    legs: &ClaudeSpawnBoundLegs,
    admitted_callbacks: &[String],
) -> BTreeMap<String, ClaudeAgentDefinition> {
    let tools = ClaudeAgentTools::of(legs);
    definitions
        .iter()
        .map(|definition| {
            let native = definition.native.as_ref();
            (
                definition.name.clone(),
                ClaudeAgentDefinition {
                    behavior: native.map_or_default(|fields| fields.behavior.clone()),
                    disallowed_tools: native
                        .and_then(|fields| fields.access.disallowed_tools.clone()),
                    max_turns: crate::run::helpers::TurnLimit::of(
                        definition.turn_cap,
                        native.map(|fields| &fields.access),
                    )
                    .native,
                    mcp_servers: definition.servers.as_ref().map(|entries| {
                        servers.map_or_default(|grants| grants.admitted(entries, tools.as_ref()))
                    }),
                    description: definition.description.clone(),
                    prompt: definition.prompt(),
                    model: definition
                        .model
                        .as_ref()
                        .map(|model| model.as_str().to_owned()),
                    tools: definition.tools.as_ref().map(|names| {
                        if native.is_some() {
                            return names.clone();
                        }
                        names
                            .iter()
                            .filter_map(|name| match legs.portable_tool(name) {
                                PortableTool::Builtin => Some(name.clone()),
                                PortableTool::Callback => admitted_callbacks
                                    .contains(name)
                                    .then(|| crate::tools::callback_name(name)),
                                PortableTool::Server => {
                                    servers?.selected_rule(name, tools.as_ref())
                                }
                            })
                            .collect()
                    }),
                    hooks: definition.hooks.clone(),
                    memory: definition.memory.as_ref().and_then(
                        sidekicks_provider::driver::agent_run::memory::AgentMemory::native_scope,
                    ),
                    effort: definition.effort.as_ref().map(|effort| {
                        match effort.as_str().parse::<i64>() {
                            Ok(tokens) => ClaudeAgentEffort::Tokens(tokens),
                            Err(_) => ClaudeAgentEffort::Level(effort.as_str().to_owned()),
                        }
                    }),
                },
            )
        })
        .collect()
}
