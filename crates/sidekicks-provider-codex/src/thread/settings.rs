//! The settings every Codex conversation is started, resumed and forked with: its folder, model,
//! permission level and profile, base instructions, and a `config` carrying its model's window and
//! effort level, the features it runs with, its tool servers, the daemon's hook rows beside its
//! hooks entry, its connectors' defaults, its commands' environment, its helper limit, its helpers'
//! role files and the session's memory switch. A start, reactivation and every turn select
//! the session's own environment on the daemon's executor relay as the conversation's. Also the
//! `turn/start` and `thread/settings/update` params, whose members carry absent, `null` and a value
//! as three meanings, and the Build or Plan collaboration mode they carry.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_provider::driver::agent_run::AgentSettings;
use sidekicks_provider::driver::session_control::{
    RequestedEffort, SelectedModel, SessionToolServer, SubagentPolicy,
};
use sidekicks_std::file::real_location::resolve_real_location;

use crate::app_server_protocol::{
    AdditionalContextEntry, ApprovalsReviewer, AskForApproval, CollaborationMode, ModeKind,
    ReasoningEffort, Settings, ThreadForkParams, ThreadHistoryMode, ThreadResumeParams,
    ThreadStartParams, TurnEnvironmentParams, UserInput,
};
use crate::lifecycle::naming::REASONING_EFFORT_KEY;
use crate::mcp::session_table::CodexLoadedServers;
use crate::permission_level::{
    CodexApprovalPolicy, CodexApprovalsReviewer, CodexProfileFolders,
    compose_codex_connector_defaults, compose_codex_level_settings,
    compose_codex_permission_config,
};
use crate::service::hook_listing::HookAdmission;
use crate::session::errors::CodexError;
use crate::session::helper_roles::CodexHelperRole;
use crate::tools::{CODEX_COMMAND_TOOL, CODEX_WEB_SEARCH_TOOL};

pub(crate) mod hook_rows;
mod instructions;
pub(crate) mod memories;
pub(crate) mod tool_servers;

/// The config table of the MCP servers, by name.
pub(crate) const MCP_SERVERS_KEY: &str = "mcp_servers";

/// The feature key that takes shell commands off the conversation.
pub(crate) const SHELL_TOOL_FEATURE_KEY: &str = "features.shell_tool";

/// The web search setting that turns it off.
pub(crate) const WEB_SEARCH_OFF: (&str, &str) = (CODEX_WEB_SEARCH_TOOL, "disabled");

/// Tool switches outside the agent catalog. Only a conversation with default tools can use them.
pub(crate) const ADDITIONAL_TOOL_SWITCHES: [&str; 5] = [
    "features.apps",
    "features.image_generation",
    "features.request_permissions_tool",
    "features.view_image",
    "tools.experimental_request_user_input.enabled",
];

/// Marks only this request's folder under both spellings Codex looks up. A question from
/// another session runs without the project's config, hooks or rules.
pub(crate) async fn set_codex_project_config(
    config: &mut Option<Map<String, Value>>,
    working_directory: &Path,
    is_trusted: bool,
    loaded: &CodexLoadedServers,
    level: PermissionLevel,
) {
    let config = config.get_or_insert_default();
    loaded.apply_connector_approvals(config, level);
    loaded.apply_plugin_switches(config);
    let canonical = resolve_real_location(working_directory)
        .await
        .unwrap_or_else(|_unresolved| working_directory.to_owned());
    let written = working_directory.to_string_lossy().into_owned();
    let canonical = canonical.to_string_lossy().into_owned();
    let trust = json!({ "trust_level": if is_trusted { "trusted" } else { "untrusted" } });
    config.insert(
        "projects".to_owned(),
        json!({ (canonical): trust, (written): trust }),
    );
}

/// Everything one conversation's thread settings are composed from.
#[derive(Clone)]
pub(crate) struct CodexThreadSettings {
    /// Local planning transcript for this lead's resume and later reactivations.
    pub(crate) planning_transcript: Option<sidekicks_provider::hand_over::PlanningTranscript>,
    /// Authorization captured before preparing this opening, shared by resends.
    pub(crate) hook_admission: Option<std::sync::Arc<HookAdmission>>,
    /// The account's installed project pack and its native skill overrides.
    pub(crate) skill_pack: std::sync::Arc<sidekicks_provider::driver::session_pack::SkillPack>,
    /// The fixed configuration of an agent working apart from the session's lead.
    pub(crate) agent:
        Option<std::sync::Arc<sidekicks_provider::driver::agent_run::AgentRunSettings>>,
    /// The conversation's working folder, absolute.
    pub(crate) working_directory: PathBuf,
    /// The fixed definition of the agent leading this conversation.
    pub(crate) agent_settings: Option<AgentSettings>,
    /// The same saved definitions supply the thread's rows and the handlers they reach.
    pub(crate) agent_hooks: Option<std::sync::Arc<crate::hooks::agents::CodexAgentHooks>>,
    /// The model the conversation runs.
    pub(crate) model: String,
    /// The larger window the session chose for its model, in tokens, sent as
    /// `model_context_window`; `None` runs the model's default window and sends none.
    pub(crate) model_context_window: Option<u64>,
    /// The effective window settings and the provider's per-conversation limit.
    pub(crate) compaction: crate::compaction::bound::CodexCompactionSettings,
    /// The session's choice. An explicit Auto uses the model default even if the
    /// person configured an effort in their own home.
    pub(crate) effort: Option<RequestedEffort>,
    /// The effort Codex applied to this selection. An explicit native null is
    /// distinct from having received no reading.
    pub(crate) applied_effort: Option<RequestedEffort>,
    /// The person's layered setting for this project, outside the isolated service home.
    pub(crate) personal_effort: Option<ProviderToken>,
    /// The session's permission level.
    pub(crate) level: PermissionLevel,
    /// The folders and denies the level's profiles are built from.
    pub(crate) profile_folders: CodexProfileFolders,
    /// The whole environment each command the conversation runs receives, nothing inherited.
    pub(crate) command_environment: std::sync::Arc<[(String, String)]>,
    /// The session's helper policy; `None` runs no helpers.
    pub(crate) subagent_policy: Option<SubagentPolicy>,
    /// The role file of each helper the policy defines, written before the conversation starts.
    pub(crate) helper_roles: Vec<CodexHelperRole>,
    /// Every tool server the session can reach, each with the person's switch.
    pub(crate) tool_servers: Vec<SessionToolServer>,
    /// The instructions the conversation runs under; sent on every start, resume and fork.
    pub(crate) base_instructions: Option<String>,
    /// The session choice or shared app default, preserved across a temporary restriction.
    pub(crate) auto_memory: Option<bool>,
    /// The attached checkout and any project grant installed on this thread.
    pub(crate) project: Option<crate::session::establishment::settings::CodexProjectNotes>,
    /// Managed disablement on the applicable homes at the last launch or refresh.
    pub(crate) memory_restriction: Option<ComposedText>,
}

// The command environment, tool servers and saved hook arguments can all hold credentials.
impl std::fmt::Debug for CodexThreadSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CodexThreadSettings")
            .field("model", &self.model)
            .field("level", &self.level)
            .field("has_agent_hooks", &self.agent_hooks.is_some())
            .finish_non_exhaustive()
    }
}

/// The members `thread/start`, `thread/resume` and `thread/fork` all carry.
struct CodexThreadMembers {
    cwd: String,
    model: Option<String>,
    permissions: String,
    approval_policy: AskForApproval,
    approvals_reviewer: ApprovalsReviewer,
    base_instructions: Option<String>,
    developer_instructions: Option<String>,
    config: Map<String, Value>,
}

#[derive(Clone, Copy)]
enum ThreadOpening<'a> {
    Start {
        model: Option<&'a str>,
        token_limit: Option<u64>,
    },
    ResumeOrFork,
}

/// A thread request's service tier as the daemon sets it: `None` returns the thread to the standard
/// tier, sent as `null`, and a tier id sets that tier; a request that leaves the tier as it is
/// carries no member.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct CodexServiceTierChange(pub(crate) Option<String>);

/// The active client context shared by turn starts and steers.
pub(crate) type CodexInputContext = HashMap<String, AdditionalContextEntry>;

/// The `turn/start` params the daemon sends: the turn's input and the overrides it carries from
/// that turn on. `service_tier` keeps its three meanings: absent keeps the thread's tier, `null`
/// returns it to standard, a value sets it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexTurnStartParams {
    /// The model’s listed program for this turn. Authorization stays with the server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cyber_access_program: Option<crate::app_server_protocol::CyberAccessProgram>,
    /// Resolve exclusions at serialization so a prepared turn also sees late installs.
    #[serde(
        rename = "disabledPluginIds",
        serialize_with = "crate::session_pack::serialize_exclusions"
    )]
    pub(crate) skill_pack: std::sync::Arc<sidekicks_provider::driver::session_pack::SkillPack>,
    /// The conversation the turn runs on.
    pub(crate) thread_id: String,
    /// The turn's input.
    pub(crate) input: Vec<UserInput>,
    /// Omission keeps Codex's active context. A map replaces the entire set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) additional_context: Option<CodexInputContext>,
    /// Who answers the turn's asks, from this turn on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) approvals_reviewer: Option<ApprovalsReviewer>,
    /// The collaboration mode the turn runs in, carrying its model and effort.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) collaboration_mode: Option<CollaborationMode>,
    /// The model the turn runs, from this turn on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    /// The id the person's message was sent with, which Codex keeps on the message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) client_user_message_id: Option<String>,
    /// Who starts the turn, as Codex classifies its caller; the daemon names only its recovery's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) turn_trigger: Option<String>,
    /// The first turn in the chain of work that led to this one; omitted, the turn is its own
    /// root.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) root_turn_id: Option<String>,
    /// The JSON Schema the turn's final message must follow.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) output_schema: Option<Value>,
    /// The reasoning effort the turn runs at, from this turn on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) effort: Option<ReasoningEffort>,
    /// The thread's service tier from this turn on.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[expect(
        clippy::option_option,
        reason = "absent, `null` and a tier are three meanings the wire keeps apart"
    )]
    pub(crate) service_tier: Option<Option<String>>,
    /// The service tier of this turn alone, leaving the thread's as it is; `default` is standard.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) service_tier_for_turn: Option<String>,
    /// The environments the turn's commands run in, from this turn on; an empty list runs none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) environments: Option<Vec<TurnEnvironmentParams>>,
}

/// The `thread/settings/update` params the daemon sends, each member changing the thread from its
/// next turn. `service_tier` keeps its three meanings: absent leaves the tier, `null` clears it, a
/// value sets it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexThreadSettingsUpdateParams {
    /// The conversation to update.
    pub(crate) thread_id: String,
    /// The explicit model choice, also carried by the active collaboration mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    /// Replace the thread’s selection after a resume or fork. Omission preserves it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) environments: Option<Vec<TurnEnvironmentParams>>,
    /// The collaboration mode its turns run in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) collaboration_mode: Option<CollaborationMode>,
    /// The permission profile id its turns run under.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) permissions: Option<String>,
    /// When it asks before acting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) approval_policy: Option<AskForApproval>,
    /// Who answers its asks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) approvals_reviewer: Option<ApprovalsReviewer>,
    /// Its service tier.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[expect(
        clippy::option_option,
        reason = "absent, `null` and a tier are three meanings the wire keeps apart"
    )]
    pub(crate) service_tier: Option<Option<String>>,
}

/// Start on the relay with the current attempt's compaction limit and only the user's
/// explicit or remembered choices. The MCP table alone supplies the daemon's tools.
pub(crate) fn compose_codex_thread_start_params(
    settings: &CodexThreadSettings,
    model: Option<&str>,
    token_limit: Option<u64>,
    mcp_servers: Map<String, Value>,
    environment_id: &str,
    loaded: &CodexLoadedServers,
) -> ThreadStartParams {
    let members = compose_thread_members(
        settings,
        mcp_servers,
        loaded,
        ThreadOpening::Start { model, token_limit },
    );
    ThreadStartParams {
        // Paginated forks reference their source and prevent a parent session's purge.
        history_mode: Some(ThreadHistoryMode::Legacy),
        environments: Some(compose_codex_relay_environments(
            environment_id,
            &settings.working_directory,
        )),
        cwd: Some(members.cwd),
        model: members.model,
        permissions: Some(members.permissions),
        approval_policy: Some(members.approval_policy),
        approvals_reviewer: Some(members.approvals_reviewer),
        base_instructions: members.base_instructions,
        developer_instructions: members.developer_instructions,
        config: Some(members.config),
        ..ThreadStartParams::default()
    }
}

/// The `thread/resume` params that resume `thread_id` under `settings` with `mcp_servers`, the
/// call's tool-server table, without the output speed, which the caller sets per request.
pub(crate) fn compose_codex_thread_resume_params(
    settings: &CodexThreadSettings,
    mcp_servers: Map<String, Value>,
    loaded: &CodexLoadedServers,
    thread_id: String,
) -> ThreadResumeParams {
    let members =
        compose_thread_members(settings, mcp_servers, loaded, ThreadOpening::ResumeOrFork);
    ThreadResumeParams {
        thread_id,
        cwd: Some(members.cwd),
        model: members.model,
        permissions: Some(members.permissions),
        approval_policy: Some(members.approval_policy),
        approvals_reviewer: Some(members.approvals_reviewer),
        base_instructions: members.base_instructions,
        developer_instructions: members.developer_instructions,
        config: Some(members.config),
        exclude_turns: None,
        history: None,
        initial_turns_page: None,
        model_provider: None,
        path: None,
        personality: None,
        runtime_workspace_roots: None,
        sandbox: None,
        service_tier: None,
        use_search_mcp: None,
    }
}

/// The `thread/resume` params that load `thread_id` as it stands, with no setting, its turns left
/// out of the reply.
pub(crate) fn compose_codex_bare_thread_resume_params(thread_id: String) -> ThreadResumeParams {
    ThreadResumeParams {
        approval_policy: None,
        approvals_reviewer: None,
        base_instructions: None,
        config: None,
        cwd: None,
        developer_instructions: None,
        exclude_turns: Some(true),
        history: None,
        initial_turns_page: None,
        model: None,
        model_provider: None,
        path: None,
        permissions: None,
        personality: None,
        runtime_workspace_roots: None,
        sandbox: None,
        service_tier: None,
        thread_id,
        use_search_mcp: None,
    }
}

/// The `thread/fork` params that fork `thread_id` under `settings` with `mcp_servers`, the call's
/// tool-server table, without the output speed, which the caller sets per request, or the turn
/// the fork keeps up to.
pub(crate) fn compose_codex_thread_fork_params(
    settings: &CodexThreadSettings,
    mcp_servers: Map<String, Value>,
    loaded: &CodexLoadedServers,
    thread_id: String,
) -> ThreadForkParams {
    let members =
        compose_thread_members(settings, mcp_servers, loaded, ThreadOpening::ResumeOrFork);
    ThreadForkParams {
        thread_id,
        cwd: Some(members.cwd),
        model: members.model,
        permissions: Some(members.permissions),
        approval_policy: Some(members.approval_policy),
        approvals_reviewer: Some(members.approvals_reviewer),
        base_instructions: members.base_instructions,
        developer_instructions: members.developer_instructions,
        config: Some(members.config),
        attach_to_source: None,
        before_turn_id: None,
        defer_goal_continuation: None,
        ephemeral: None,
        exclude_turns: None,
        experimental_disable_prediction_mcp: None,
        experimental_prediction_mode: None,
        last_turn_id: None,
        model_provider: None,
        path: None,
        runtime_workspace_roots: None,
        sandbox: None,
        service_tier: None,
        thread_source: None,
        use_search_mcp: None,
    }
}

/// Select only this relay and checkout on start, on reactivation and on every turn.
pub(crate) fn compose_codex_relay_environments(
    environment_id: &str,
    working_directory: &Path,
) -> Vec<TurnEnvironmentParams> {
    vec![TurnEnvironmentParams {
        cwd: working_directory.to_string_lossy().into_owned().into(),
        environment_id: environment_id.to_owned(),
        runtime_workspace_roots: None,
    }]
}

/// The `config` members a level sets, which only a start, resume or fork carries, so a level move
/// that changes them reaches the conversation through a fork.
pub(crate) fn compose_codex_level_config(
    level: PermissionLevel,
    folders: &CodexProfileFolders,
) -> Map<String, Value> {
    let mut config = into_object(&compose_codex_permission_config(level, folders));
    config.extend(into_object(&compose_codex_connector_defaults(level)));
    config
}

impl CodexThreadSettings {
    /// Only pending conversation settings can supply authority for a new
    /// hook read. Installed settings no longer hold a login.
    pub(crate) fn hook_admission(&self) -> Result<&std::sync::Arc<HookAdmission>, CodexError> {
        self.hook_admission
            .as_ref()
            .ok_or_else(crate::service::command::changed_command_home)
    }

    /// Apply the same restriction to native flags, agent prompts and writable folders.
    pub(crate) fn effective_auto_memory(&self) -> Option<bool> {
        if self.memory_restriction.is_some() {
            Some(false)
        } else {
            self.auto_memory
        }
    }

    /// Capture the previous selection together for a checked rollback.
    pub(crate) fn selected_model(&self) -> SelectedModel {
        SelectedModel {
            model: self.model.clone(),
            effort: self.effort.clone(),
            larger_window: self.model_context_window.and_then(SafeInt::new),
        }
    }

    /// A new window or a model-dependent compaction point needs a configuration fork.
    pub(crate) fn needs_model_fork(&self, model: &str, larger_window: Option<SafeInt<1>>) -> bool {
        self.model_context_window != larger_window.map(SafeInt::get)
            || (model != self.model
                && self.compaction.percent.is_some()
                && !self.compaction.config.limit_unknown)
    }

    /// Keep the model, effort and window together through the next resume or fork.
    pub(crate) fn select_model(&mut self, selected: &SelectedModel) {
        if self.changes_mode_settings(selected) {
            self.applied_effort = None;
        }
        let window = selected.larger_window.map(SafeInt::get);
        if selected.model != self.model || window != self.model_context_window {
            self.model.clone_from(&selected.model);
            self.model_context_window = window;
            self.compaction.reported_window = None;
        }
        self.effort.clone_from(&selected.effort);
    }

    /// An explicit choice overrides the applied effort until that choice changes.
    pub(crate) fn thread_effort(&self) -> Option<&RequestedEffort> {
        self.effort.as_ref().or(self.applied_effort.as_ref())
    }

    /// Only the same model and request can retain the last native effort reading.
    pub(crate) fn changes_mode_settings(&self, selected: &SelectedModel) -> bool {
        selected.model != self.model || selected.effort != self.effort
    }

    /// The current effort to carry into an allowance move or a mode update.
    pub(crate) fn mode_effort(&self) -> Option<&str> {
        resolve_effort(self.thread_effort(), self.personal_effort.as_ref())
    }

    /// Codex applies the mode's model and effort together and ahead of turn overrides.
    /// A new destination can inherit the personal setting but never another model's reading.
    pub(crate) fn collaboration_mode(
        &self,
        mode: SessionMode,
        destination: Option<&SelectedModel>,
    ) -> CollaborationMode {
        let (model, effort) = match destination {
            Some(selected) if self.changes_mode_settings(selected) => (
                &selected.model,
                resolve_effort(selected.effort.as_ref(), self.personal_effort.as_ref()),
            ),
            _ => (&self.model, self.mode_effort()),
        };
        CollaborationMode {
            mode: match mode {
                SessionMode::Build => ModeKind::Default,
                SessionMode::Plan => ModeKind::Plan,
            },
            settings: Settings {
                developer_instructions: None,
                model: model.clone(),
                reasoning_effort: effort.and_then(|value| value.parse().ok()),
            },
        }
    }

    /// An internal copy must restore the same implicit level in its mode update,
    /// even when the new conversation picked a different default from its config.
    pub(crate) fn restored_effort(
        &self,
        reply: &serde_json::value::RawValue,
    ) -> Option<RequestedEffort> {
        if self.effort.is_none() && self.applied_effort.is_some() {
            return self.applied_effort.clone();
        }
        crate::thread::view::read_thread_reasoning_effort(reply, &self.model)
    }
}

/// Auto selects the model default. Only omission can reuse a native reading or personal setting.
fn resolve_effort<'a>(
    requested: Option<&'a RequestedEffort>,
    native: Option<&'a ProviderToken>,
) -> Option<&'a str> {
    match requested {
        Some(RequestedEffort::Level(level)) => Some(level.as_str()),
        Some(RequestedEffort::ModelDefault) => None,
        None => native.map(ProviderToken::as_str),
    }
}

/// Apply the conversation's choice to a start, resume or independent copy.
pub(crate) fn apply_thread_effort(
    config: &mut Map<String, Value>,
    requested: Option<&RequestedEffort>,
) {
    if let Some(RequestedEffort::Level(level)) = requested {
        config.insert(REASONING_EFFORT_KEY.to_owned(), json!(level.as_str()));
    }
}

impl From<CodexApprovalPolicy> for AskForApproval {
    fn from(policy: CodexApprovalPolicy) -> Self {
        match policy {
            CodexApprovalPolicy::OnRequest => Self::OnRequest,
            CodexApprovalPolicy::Never => Self::Never,
        }
    }
}

impl From<CodexApprovalsReviewer> for ApprovalsReviewer {
    fn from(reviewer: CodexApprovalsReviewer) -> Self {
        match reviewer {
            CodexApprovalsReviewer::User => Self::User,
            CodexApprovalsReviewer::AutoReview => Self::AutoReview,
        }
    }
}

fn compose_thread_members(
    settings: &CodexThreadSettings,
    mcp_servers: Map<String, Value>,
    loaded: &CodexLoadedServers,
    opening: ThreadOpening<'_>,
) -> CodexThreadMembers {
    let level_settings = compose_codex_level_settings(settings.level, &settings.profile_folders);
    let (model, token_limit, effort) = match opening {
        ThreadOpening::Start { model, token_limit } => {
            (model, token_limit, settings.effort.as_ref())
        }
        ThreadOpening::ResumeOrFork => (
            Some(settings.model.as_str()),
            settings.compaction.token_limit,
            settings.thread_effort(),
        ),
    };
    let mut config =
        compose_thread_config(settings, mcp_servers, loaded.is_legacy_memories_key_set());
    if let Some(limit) = token_limit {
        config.insert("model_auto_compact_token_limit".to_owned(), json!(limit));
    }
    if let Some(window) = model.and(settings.model_context_window) {
        config.insert("model_context_window".to_owned(), json!(window));
    }
    apply_thread_effort(&mut config, effort);
    CodexThreadMembers {
        cwd: settings.working_directory.to_string_lossy().into_owned(),
        model: model.map(str::to_owned),
        permissions: level_settings.permissions,
        approval_policy: level_settings.approval_policy.into(),
        approvals_reviewer: level_settings.approvals_reviewer.into(),
        base_instructions: settings.base_instructions.clone(),
        developer_instructions: settings.developer_instructions(loaded),
        config,
    }
}

// The `config` a start, resume and fork carry. Dotted keys are Codex's own paths into its config.
// Codex merges each table into the person's own config by name and by member, so none replaces
// theirs: `agents` and `permissions` add the daemon's roles and profiles beside the person's, and
// `mcp_servers` switches off by name each of their servers the session leaves out. The daemon's
// hook rows go only beside its hooks entry, whose tools they call.
fn compose_thread_config(
    settings: &CodexThreadSettings,
    mcp_servers: Map<String, Value>,
    is_legacy_memories_key_set: bool,
) -> Map<String, Value> {
    let mut config = Map::new();
    crate::session_pack::apply_skill_config(&mut config, &settings.skill_pack);
    config.insert("model_reasoning_summary".to_owned(), json!("auto"));
    settings.apply_lead_access(&mut config);
    // The service attaches hook rows only after it can read the final server policy.
    config.insert(MCP_SERVERS_KEY.to_owned(), Value::Object(mcp_servers));
    config.insert(
        "shell_environment_policy".to_owned(),
        compose_shell_environment_policy(&settings.command_environment),
    );
    config.extend(compose_codex_level_config(
        settings.level,
        &settings.profile_folders,
    ));
    config.extend(memories::compose_codex_memory_config(
        settings.effective_auto_memory(),
        is_legacy_memories_key_set,
    ));
    config
}

impl CodexThreadSettings {
    fn restricted_agent(&self) -> Option<&AgentSettings> {
        self.agent_settings
            .as_ref()
            .filter(|agent| agent.tool_allowlist.is_some())
    }

    /// Only helpers admitted for this launch can inherit its tools.
    pub(crate) fn effective_helper_policy(&self) -> Option<&SubagentPolicy> {
        self.subagent_policy
            .as_ref()
            .filter(|_| self.restricted_agent().is_none())
    }

    /// Apply the same tool restrictions and helper policy to starts and cold lead reopens.
    pub(crate) fn apply_lead_access(&self, config: &mut Map<String, Value>) {
        let restricted = self.restricted_agent();
        config.insert(
            "features.default_mode_request_user_input".to_owned(),
            Value::Bool(restricted.is_none()),
        );
        config.insert(
            "tools.update_plan.enabled".to_owned(),
            Value::Bool(restricted.is_none()),
        );
        config.extend(compose_helper_limit(self.effective_helper_policy()));
        if let Some(agent) = restricted {
            for key in ADDITIONAL_TOOL_SWITCHES {
                config.insert(key.to_owned(), Value::Bool(false));
            }
            if !agent.allows_tool(CODEX_COMMAND_TOOL) {
                config.insert(SHELL_TOOL_FEATURE_KEY.to_owned(), Value::Bool(false));
            }
            if !agent.allows_tool(CODEX_WEB_SEARCH_TOOL) {
                disable_web_search(config);
            }
        } else if let Some(roles) = compose_helper_roles(self) {
            config.insert("agents".to_owned(), roles);
        }
    }
}

/// Disable both hosted and standalone search on a thread accepting its own overrides.
pub(crate) fn disable_web_search(config: &mut Map<String, Value>) {
    let (key, value) = WEB_SEARCH_OFF;
    config.insert(key.to_owned(), json!(value));
}

// V1 counts helpers. V2 and V3 count the lead too. Zero disables delegation.
fn compose_helper_limit(policy: Option<&SubagentPolicy>) -> Map<String, Value> {
    let mut members = Map::new();
    match policy {
        None | Some(SubagentPolicy::Disabled {}) => {
            members.insert("features.multi_agent_v2".to_owned(), json!(false));
            members.insert("agents.enabled".to_owned(), json!(false));
        }
        Some(SubagentPolicy::Enabled {
            helpers_at_once, ..
        }) => {
            let mut feature = json!({"enabled": true});
            if let Some(helpers) = helpers_at_once {
                members.insert(
                    "agents.max_concurrent_threads_per_session".to_owned(),
                    json!(helpers.get()),
                );
                feature["max_concurrent_threads_per_session"] = json!(helpers.get() + 1);
            }
            members.insert("features.multi_agent_v2".to_owned(), feature);
        }
    }
    members
}

// Each helper's entry as a nested `agents` table, which Codex merges with the roles the person's
// own config defines and which carries any name, a dot included; the helper's instructions stay
// in its file, so none reach the lead. `None` when no helper runs.
fn compose_helper_roles(settings: &CodexThreadSettings) -> Option<Value> {
    match settings.effective_helper_policy() {
        None | Some(SubagentPolicy::Disabled {}) => None,
        Some(SubagentPolicy::Enabled { .. }) if settings.helper_roles.is_empty() => None,
        Some(SubagentPolicy::Enabled { .. }) => Some(Value::Object(
            settings
                .helper_roles
                .iter()
                .map(|role| {
                    let entry = json!({
                        "description": role.description,
                        "config_file": role.config_file.to_string_lossy(),
                    });
                    (role.name.clone(), entry)
                })
                .collect(),
        )),
    }
}

// Each command gets exactly the conversation's environment: nothing inherited from the service.
// Codex merges the policy into the person's own, so the empty `include_only` replaces theirs and
// sets aside their older `filters`, either of which would strip the conversation's variables.
fn compose_shell_environment_policy(command_environment: &[(String, String)]) -> Value {
    let set: Map<String, Value> = command_environment
        .iter()
        .map(|(name, value)| (name.clone(), Value::String(value.clone())))
        .collect();
    json!({ "inherit": "none", "include_only": [], "set": set })
}

// A level's config members, a struct of string-keyed maps and plain values, as one JSON object's
// members.
fn into_object(members: &impl Serialize) -> Map<String, Value> {
    let value = serde_json::to_value(members)
        .expect("a level's config members are string-keyed maps and plain values");
    serde_json::from_value(value).expect("a struct serializes as a JSON object")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rstest::rstest;
    use serde_json::{Map, Value, json};
    use sidekicks_contracts::agent::definition::binding::ProviderToken;
    use sidekicks_contracts::session::controls::methods::SessionMode;
    use sidekicks_provider::driver::context_window::CompactionSetting;
    use sidekicks_provider::driver::session_control::RequestedEffort;

    use super::{
        CodexThreadSettings, compose_codex_thread_fork_params, compose_codex_thread_resume_params,
        compose_codex_thread_start_params,
    };
    use crate::exec_relay::CODEX_RELAY_ENVIRONMENT_ID;
    use crate::lifecycle::naming::REASONING_EFFORT_KEY;
    use crate::mcp::session_table::CodexLoadedServers;
    use crate::model_windows::CodexModelWindow;
    use crate::session::test_fixture::test_thread_settings;

    // All three requests carry the chosen effort and the same limit on the whole window.
    #[rstest]
    #[case::a_level(Some("high"), Some("high"), Some(55), Some(55_000))]
    #[case::the_models_default(Some("auto"), None, Some(95), Some(86_000))]
    #[case::no_effort(None, None, None, None)]
    fn a_level_rides_every_start_resume_and_fork(
        #[case] stored: Option<&str>,
        #[case] sent: Option<&str>,
        #[case] percent: Option<u8>,
        #[case] expected_limit: Option<u64>,
    ) {
        let mut settings = CodexThreadSettings {
            skill_pack: Arc::default(),
            effort: stored.map(read_stored_effort),
            ..test_thread_settings()
        };
        let window = CodexModelWindow {
            context_window: Some(100_000),
            max_context_window: None,
            usable_percent: 95,
            auto_compact_token_limit: None,
        };
        settings.compaction.percent = percent.map(|percent| {
            CompactionSetting::Provider(
                serde_json::from_value(json!(percent)).expect("a provider step"),
            )
        });
        settings.compaction.token_limit = settings
            .compaction
            .bound(Some(&window), None, Some(86_000))
            .expect("the window is known")
            .token_limit;
        let thread_id = "thread".to_owned();
        let loaded = CodexLoadedServers::default();

        let configs = [
            compose_codex_thread_start_params(
                &settings,
                Some(&settings.model),
                settings.compaction.token_limit,
                Map::new(),
                CODEX_RELAY_ENVIRONMENT_ID,
                &loaded,
            )
            .config,
            compose_codex_thread_resume_params(&settings, Map::new(), &loaded, thread_id.clone())
                .config,
            compose_codex_thread_fork_params(&settings, Map::new(), &loaded, thread_id).config,
        ];

        for config in configs {
            let config = config.expect("every start, resume and fork carries its config");
            assert_eq!(
                config.get("model_auto_compact_token_limit"),
                expected_limit.map(Value::from).as_ref()
            );
            assert_eq!(
                config.get(REASONING_EFFORT_KEY).and_then(Value::as_str),
                sent
            );
        }
    }

    // Killed by the reported level sent for the model's default or for a level the session asked
    // for, and by a session that asked for none not sending the reported one.
    #[rstest]
    #[case::a_level_over_the_reported_one(Some("high"), Some("low"), json!("high"))]
    #[case::the_models_default_over_the_reported_one(Some("auto"), Some("high"), Value::Null)]
    #[case::the_reported_level_where_none_was_asked(None, Some("high"), json!("high"))]
    fn a_mode_carries_the_level_asked_over_the_one_reported(
        #[case] asked: Option<&str>,
        #[case] reported: Option<&str>,
        #[case] sent: Value,
    ) {
        let settings = CodexThreadSettings {
            effort: asked.map(read_stored_effort),
            applied_effort: reported.map(read_stored_effort),
            ..test_thread_settings()
        };

        let mode = settings.collaboration_mode(SessionMode::Build, None);

        let wire = serde_json::to_value(&mode).expect("a mode serializes");
        // Codex reads an absent effort as it reads `null`: the model's own default.
        assert_eq!(wire["settings"]["reasoning_effort"], sent);
    }

    fn read_stored_effort(word: &str) -> RequestedEffort {
        RequestedEffort::from_token(
            ProviderToken::new(word.to_owned()).expect("the word is a token"),
        )
    }
}
