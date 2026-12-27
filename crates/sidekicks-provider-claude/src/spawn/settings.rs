//! The `--settings` document every Claude Code process starts with: how long Claude Code keeps a
//! conversation, its agent view held off, every message from another session let in, a session's
//! advisor, output style and set `Auto memory` switch, in its `env` the variables the app sets on
//! every process, a session process's command variables and the telemetry switches, the tool
//! servers a session process keeps out, the protected entry for eligible local programs at
//! Sandboxed, every hook of the person's off in a process no one watches, and
//! on an account's home what keeps the process on that account over the person's settings copy
//! there.
//! Beside it, the flag settings a session process is sent right after `initialize`: the
//! session's whole permission rules and the command sandbox at Sandboxed, which a launch value
//! would stack under every later send; for a process pre-approved nothing, no allow rule and no
//! sandbox, the person's own deny rules carried beside the session's. A process that continues an
//! interrupted turn starts that turn before `initialize` answers, so its document also holds every
//! deny rule. At Sandboxed the launch requires the sandbox, holding only permanent roots.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Serialize, Serializer};
use sidekicks_contracts::approval::RememberedRuleSense;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_platforms::PathRules;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_provider::background_work::{BackgroundWorkForms, plain_background_work_forms};
use sidekicks_provider::driver::session_control::SubagentPolicy;
use sidekicks_provider::git_folder::protected_set::ProtectedGitNames;
use sidekicks_provider::pricing::receiver::TelemetryTarget;
use sidekicks_provider::pricing::receiver::bearers::TelemetryBearer;
use sidekicks_provider::run::posture::{CredentialDenyPath, CredentialDenyPathKind};
use sidekicks_workspace::git::process::environment::{
    GIT_TERMINAL_PROMPT_OFF, NO_PROMPT_ENVIRONMENT,
};

use crate::DESCRIPTOR;
use crate::command_shape::CLAUDE_SHELL_PREFIX_COMMAND;
use crate::delivery::commands::ClaudeCommandChannel;
use crate::hooks::command_capture::CLAUDE_POWERSHELL_TOOL_NAME;
use crate::session::added_folders::ClaudeAddedFolder;
use crate::session::rules::{
    ClaudeRulesError, compose_claude_session_rule_lists, compose_path_content,
};
use crate::session::transport::control::{
    ClaudeFixedSwitch, ClaudeFlagSettings, ClaudePermissionsDocument, ClaudeSandboxFilesystem,
    ClaudeSandboxSend, ClaudeSandboxSettings, ClaudeServersAtAnAddressOnly,
};
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::spawn::settings::account_pins::ClaudeAccountPins;
use crate::spawn::settings::launch_held::ClaudeLaunchHeldRules;
use crate::spawn::settings::telemetry_switches::{
    NoOtelHeadersHelper, compose_claude_telemetry_switches,
};

pub(crate) mod account_pins;
pub(crate) mod launch_held;
pub(crate) mod private_file;
pub(crate) mod telemetry_switches;

/// How many days Claude Code keeps a conversation file before cleaning it up: long enough that a
/// session's own history never disappears under it. Written in every process's own document.
pub(crate) const CLAUDE_CLEANUP_PERIOD_DAYS: u32 = 36_500;

/// The setting that holds how many days Claude Code keeps a conversation file, as its settings
/// files and the retention notice name it.
pub(crate) const CLAUDE_CLEANUP_PERIOD_SETTING: &str = "cleanupPeriodDays";

/// Claude Code's shell tool, by the name its rules, hooks and asks carry.
pub(crate) const CLAUDE_SHELL_TOOL_NAME: &str = "Bash";

/// Claude Code's agent view, always off: background sessions it starts run outside the session's
/// agents, its Stop and Interrupt, and its receipt. It writes as `true`, the only value it takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AgentViewOff;

/// Messages from other sessions, always let in, so one the daemon delivers is never held for the
/// person's approval. It writes as `"accept"`, the only value the daemon sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CrossSessionInboundAccepted;

/// The `--settings` document. `advisor_model` is `""` when the session's advisor is off, which
/// outranks the person's own advisor, and absent where no advisor was picked, so Claude Code's own
/// settings resolve it; `output_style` is absent where the session chose none. Only a process that
/// continues an interrupted turn carries rules and a sandbox, its deny rules alone and the sandbox
/// writable only where the session always lets it write; every other process gets them after
/// `initialize` in the flag settings. A short process's document carries
/// no advisor or style either.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClaudeSpawnSettings {
    /// Native skills disabled just for this process.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) skill_overrides: BTreeMap<String, &'static str>,
    /// [`CLAUDE_CLEANUP_PERIOD_DAYS`].
    pub(crate) cleanup_period_days: u32,
    /// The agent view, off.
    pub(crate) disable_agent_view: AgentViewOff,
    /// Messages from other sessions, let in.
    pub(crate) cross_session_inbound: CrossSessionInboundAccepted,
    /// The session's advisor model, `""` for none, absent where none was picked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) advisor_model: Option<String>,
    /// The machine's selected language, omitted to follow the provider's own settings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) language: Option<String>,
    /// The session's output style.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) output_style: Option<String>,
    /// The session's `Auto memory` switch, written as `CLAUDE_AUTO_MEMORY_SETTING`; absent where
    /// the session never set it, so Claude Code's own settings decide.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) auto_memory_enabled: Option<bool>,
    /// Only when a registered project and the provider's current settings permit sharing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) auto_memory_directory: Option<std::path::PathBuf>,
    /// The saved agent's hooks. The daemon's own callbacks are registered over the wire.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) hooks: Option<sidekicks_contracts::agent::definition::AgentHooks>,
    /// Every hook of the person's off, for a process no one watches, written only where `true`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) disable_all_hooks: bool,
    /// The variables Claude Code sets inside the process, over its starting environment and the
    /// person's own settings files: the app's own on every process, a session process's command
    /// variables, the telemetry switches, and on an account's home its sign-in and routing.
    pub(crate) env: BTreeMap<Cow<'static, str>, String>,
    /// No exporter headers helper, written with the telemetry switches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) otel_headers_helper: Option<NoOtelHeadersHelper>,
    /// The project `.mcp.json` servers kept out of a session process, by name.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) disabled_mcpjson_servers: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    denied_mcp_servers: Vec<ClaudeServerExclusion>,
    /// Local programs stay out until the launch has a protected entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) allowed_mcp_servers: Option<ClaudeServersAtAnAddressOnly>,
    /// The deny rules a process that continues an interrupted turn holds from its launch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) permissions: Option<ClaudePermissionsDocument>,
    /// The sandbox a continuing turn holds from launch, or the model catalog's availability check.
    #[serde(skip_serializing_if = "Option::is_none")]
    sandbox: Option<ClaudeLaunchSandbox>,
    /// On an account's home, what keeps the process on that account over the person's settings
    /// copy there.
    #[serde(flatten)]
    pub(crate) account_pins: Option<ClaudeAccountPins>,
}

// Claude Code takes a name match in the process's settings as an object.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeServerExclusion {
    server_name: String,
}

// A catalog requires the sandbox without granting session authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
enum ClaudeLaunchSandbox {
    Check {
        enabled: ClaudeFixedSwitch<true>,
        #[serde(rename = "failIfUnavailable")]
        fail_if_unavailable: ClaudeFixedSwitch<true>,
    },
    Session(ClaudeSandboxSettings),
}

/// The `--settings` document a process starts with: the daemon's own, or the config switch's.
#[derive(Debug)]
pub(crate) enum ClaudeLaunchSettings {
    /// The daemon's own document, the telemetry switches put in at the start.
    Daemon(Box<ClaudeSpawnSettings>),
    /// The config switch's document, nothing else written.
    ConfigSwitch(ClaudeConfigSwitchSettings),
}

/// The config switch's document, a process on the person's own config folder: every hook of the
/// person's off, and the cleanup period, so Claude Code's own default cleanup, which the person's
/// unread settings would otherwise set, never runs on the person's conversations.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClaudeConfigSwitchSettings {
    cleanup_period_days: u32,
    disable_all_hooks: bool,
}

impl ClaudeConfigSwitchSettings {
    /// The one document every config switch starts with.
    pub(crate) const fn new() -> Self {
        Self {
            cleanup_period_days: CLAUDE_CLEANUP_PERIOD_DAYS,
            disable_all_hooks: true,
        }
    }
}

impl ClaudeSpawnSettings {
    /// A short process asking Claude Code whether the command sandbox runs on this account.
    pub(crate) fn model_catalog() -> Self {
        Self {
            sandbox: Some(ClaudeLaunchSandbox::Check {
                enabled: ClaudeFixedSwitch,
                fail_if_unavailable: ClaudeFixedSwitch,
            }),
            ..Self::short_process()
        }
    }

    /// The document of a process no one watches: the cleanup period, the agent view off, messages
    /// from other sessions let in, the app's variables and every hook of the person's off, with no
    /// advisor or style.
    pub(crate) fn short_process() -> Self {
        Self {
            skill_overrides: BTreeMap::new(),
            cleanup_period_days: CLAUDE_CLEANUP_PERIOD_DAYS,
            disable_agent_view: AgentViewOff,
            cross_session_inbound: CrossSessionInboundAccepted,
            advisor_model: None,
            language: None,
            output_style: None,
            auto_memory_enabled: None,
            auto_memory_directory: None,
            hooks: None,
            disable_all_hooks: true,
            env: compose_app_variables(),
            otel_headers_helper: None,
            disabled_mcpjson_servers: Vec::new(),
            denied_mcp_servers: Vec::new(),
            allowed_mcp_servers: None,
            permissions: None,
            sandbox: None,
            account_pins: None,
        }
    }

    /// The document a Claude Code subcommand run outside the launcher carries inline, every
    /// exporter and every hook of the person's off: it holds no token, so it needs no file of its
    /// own.
    pub(crate) fn export_off() -> Self {
        let mut settings = Self::short_process();
        settings.set_telemetry_switches(None);
        settings
    }

    /// Puts the telemetry switches into the document: the export to the target's receiver under
    /// the process's own bearer where both are given, every exporter off where they are not, and
    /// no exporter headers helper.
    pub(crate) fn set_telemetry_switches(
        &mut self,
        export: Option<(&TelemetryTarget, &TelemetryBearer)>,
    ) {
        self.env.extend(
            compose_claude_telemetry_switches(export)
                .into_iter()
                .map(|(name, value)| (Cow::Borrowed(name), value)),
        );
        self.otel_headers_helper = Some(NoOtelHeadersHelper);
    }

    /// Keeps names out of this process only when the config is shared or not writable.
    pub(crate) fn exclude_mcp_servers(&mut self, names: Vec<String>) {
        self.denied_mcp_servers = names
            .into_iter()
            .map(|server_name| ClaudeServerExclusion { server_name })
            .collect();
    }

    /// Keeps the project `.mcp.json` servers named `disabled_mcpjson` out of the process, each
    /// name once.
    pub(crate) fn keep_out_mcpjson_servers(&mut self, disabled_mcpjson: &[String]) {
        for name in disabled_mcpjson {
            if !self.disabled_mcpjson_servers.contains(name) {
                self.disabled_mcpjson_servers.push(name.clone());
            }
        }
    }

    /// Discovery has finished under the address-only policy. Replace that
    /// restriction only for the actual provider launch. The credential
    /// switches, including a refusal to prompt, remain unchanged.
    pub(crate) fn protect_programs(&mut self, held: &mut ClaudeLaunchHeldRules, program: &str) {
        self.env.insert(
            Cow::Borrowed(CLAUDE_SHELL_PREFIX_COMMAND.variable),
            program.to_owned(),
        );
        self.allowed_mcp_servers = None;
        held.keeps_out_stdio_servers = false;
    }

    /// Puts into the document what a process of `legs` holds from its launch, `start_permissions`
    /// being the flags it gets after `initialize`. Sandboxed requires a sandbox from startup,
    /// writable only in the git and command channel folders until the first send. The probe bars
    /// local programs and confines the file tools to the working directories. A turn continuing
    /// before `initialize` also needs the deny rules from startup, but no irrevocable allow.
    pub(crate) fn hold_from_launch(
        &mut self,
        legs: &ClaudeSpawnBoundLegs,
        start_permissions: &ClaudeFlagSettings,
    ) -> ClaudeLaunchHeldRules {
        let posture = legs.execution_posture.as_ref();
        let keeps_out_stdio_servers =
            posture.map(ExecutionPosture::permission_level) == Some(PermissionLevel::Sandboxed);
        self.allowed_mcp_servers = keeps_out_stdio_servers.then_some(ClaudeServersAtAnAddressOnly);
        let held_document = start_permissions.permissions.as_ref();
        // The start's send carries it, and no later send lifts it.
        let blocks_writes_outside = held_document.is_some_and(|permissions| {
            permissions
                .block_writes_outside_working_directories
                .is_some()
        });
        let sandbox = match &start_permissions.sandbox {
            Some(ClaudeSandboxSend::On(sandbox)) => {
                let mut held = sandbox.clone();
                held.filesystem.allow_write.retain(|root| {
                    let path = Path::new(root);
                    legs.git_common_folder.as_deref() == Some(path)
                        || legs
                            .command_channel
                            .as_ref()
                            .is_some_and(|channel| channel.folder() == path)
                });
                Some(held)
            }
            Some(ClaudeSandboxSend::Off | ClaudeSandboxSend::Removed) | None => None,
        };
        self.sandbox = sandbox.clone().map(ClaudeLaunchSandbox::Session);
        if !legs.continues_interrupted_turn {
            return ClaudeLaunchHeldRules {
                keeps_out_stdio_servers,
                blocks_writes_outside,
                sandbox,
                ..ClaudeLaunchHeldRules::default()
            };
        }
        let deny = held_document.map_or_default(|permissions| permissions.deny.clone());
        self.permissions = Some(ClaudePermissionsDocument {
            allow: Vec::new(),
            deny: deny.clone(),
            additional_directories: held_document
                .map_or_default(|permissions| permissions.additional_directories.clone()),
            block_writes_outside_working_directories: held_document
                .and_then(|permissions| permissions.block_writes_outside_working_directories),
        });
        ClaudeLaunchHeldRules {
            uses_launch_switches: false,
            withheld_users: Vec::new(),
            sandbox_switch_offs: None,
            keeps_out_stdio_servers,
            blocks_writes_outside,
            deny,
            sandbox,
        }
    }
}

/// What a session's permission rules are composed from.
pub(crate) struct ClaudePermissionsRequest<'a> {
    /// The curated credential paths, denied to every file-reading tool.
    pub(crate) credential_deny_paths: &'a [CredentialDenyPath],
    /// Only the memory folders the process authorized for the file tools.
    pub(crate) memory_folders: &'a [PathBuf],
    /// Each spelling of the session's working folder, whose files an agent edits unasked at
    /// Sandboxed.
    pub(crate) working_folders: &'a [PathBuf],
    /// The session's own rules.
    pub(crate) session_rules: &'a [ProviderAskRule],
    /// How the place the process runs in spells paths.
    pub(crate) path_rules: PathRules,
    /// Every provider's background work, denied written plainly at the levels that never ask.
    pub(crate) background_work: &'a BackgroundWorkForms,
    /// The folders the person's own settings add, as Claude Code reports them.
    pub(crate) added_folders: &'a [ClaudeAddedFolder],
}

/// What a process may do unasked.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ClaudePreApprovals<'a> {
    /// What its level, the session's rules and the person's settings files allow.
    Kept,
    /// Nothing: no settings file of the person's loads, no rule allows and no sandbox runs a
    /// command unasked; only deny rules hold, the process's own and these, the person's own read
    /// from the files it does not load.
    DenyRulesOnly(&'a [String]),
}

/// The advisor a session's processes start with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeSessionAdvisor {
    /// Neither the session nor the app picked one, so Claude Code's own settings resolve it.
    Unpicked,
    /// No advisor.
    Off,
    /// This advisor model.
    Model(String),
}

impl Serialize for AgentViewOff {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(true)
    }
}

impl Serialize for CrossSessionInboundAccepted {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("accept")
    }
}

// `env` carries the telemetry token's header, so only its names are written.
impl fmt::Debug for ClaudeSpawnSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClaudeSpawnSettings")
            .field("skill_overrides", &self.skill_overrides)
            .field("cleanup_period_days", &self.cleanup_period_days)
            .field("disable_agent_view", &self.disable_agent_view)
            .field("cross_session_inbound", &self.cross_session_inbound)
            .field("advisor_model", &self.advisor_model)
            .field("language", &self.language)
            .field("output_style", &self.output_style)
            .field("auto_memory_enabled", &self.auto_memory_enabled)
            .field("has_agent_hooks", &self.hooks.is_some())
            .field("disable_all_hooks", &self.disable_all_hooks)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("otel_headers_helper", &self.otel_headers_helper)
            .field("disabled_mcpjson_servers", &self.disabled_mcpjson_servers)
            .field("excluded_server_count", &self.denied_mcp_servers.len())
            .field("allowed_mcp_servers", &self.allowed_mcp_servers)
            .field("permissions", &self.permissions)
            .field("sandbox", &self.sandbox)
            .field("account_pins", &self.account_pins)
            .finish()
    }
}

impl ClaudeSessionAdvisor {
    /// The advisor a picked or resolved `advisorModel` names; `None` and `""` are off.
    pub(crate) fn of(advisor_model: Option<&str>) -> Self {
        match advisor_model {
            Some(model) if !model.is_empty() => Self::Model(model.to_owned()),
            Some(_) | None => Self::Off,
        }
    }

    /// The advisor model, `None` when off or unpicked.
    pub(crate) fn model(&self) -> Option<&str> {
        match self {
            Self::Model(model) => Some(model),
            Self::Unpicked | Self::Off => None,
        }
    }

    /// The `advisorModel` setting: `""` when off, which Claude Code reads as no advisor and which
    /// outranks the person's own advisor in their Claude Code settings; `None` when unpicked.
    pub(crate) fn setting(&self) -> Option<String> {
        match self {
            Self::Unpicked => None,
            Self::Off => Some(String::new()),
            Self::Model(model) => Some(model.clone()),
        }
    }
}

/// The `--settings` document for a session process from its `legs`: the session's advisor, output
/// style and `Auto memory` switch where set, its commands reaching the legs' command channel where
/// one opened, asking no one for a credential unless the legs may, and every variable the app sets.
pub(crate) fn compose_claude_spawn_settings(legs: &ClaudeSpawnBoundLegs) -> ClaudeSpawnSettings {
    let mut env = compose_app_variables();
    if legs.agent.is_some() {
        for name in [
            "CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS",
            "CLAUDE_CODE_BG_TASKS_REPORT_RUNNING",
        ] {
            env.insert(Cow::Borrowed(name), "1".to_owned());
        }
    }
    if let Some(SubagentPolicy::Enabled {
        helpers_at_once,
        helper_depth,
        ..
    }) = &legs.subagent_policy
    {
        for (name, limit) in [
            ("CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS", helpers_at_once),
            ("CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH", helper_depth),
        ] {
            if let Some(limit) = limit {
                env.insert(Cow::Borrowed(name), limit.get().to_string());
            }
        }
    }
    env.extend(
        compose_command_variables(
            legs.command_channel.as_deref(),
            legs.can_ask_for_credentials,
        )
        .into_iter()
        .map(|(name, value)| (Cow::Borrowed(name), value)),
    );
    ClaudeSpawnSettings {
        skill_overrides: BTreeMap::new(),
        cleanup_period_days: CLAUDE_CLEANUP_PERIOD_DAYS,
        disable_agent_view: AgentViewOff,
        cross_session_inbound: CrossSessionInboundAccepted,
        advisor_model: legs.advisor.setting(),
        language: legs.language.clone(),
        output_style: legs.output_style.clone(),
        auto_memory_enabled: legs.auto_memory,
        auto_memory_directory: legs
            .project_notes
            .as_ref()
            .map(|notes| notes.folder().to_owned()),
        hooks: legs
            .agent_settings
            .as_ref()
            .and_then(|agent| agent.hooks.clone()),
        disable_all_hooks: false,
        env,
        otel_headers_helper: None,
        disabled_mcpjson_servers: Vec::new(),
        denied_mcp_servers: Vec::new(),
        allowed_mcp_servers: None,
        permissions: None,
        sandbox: None,
        account_pins: None,
    }
}

/// The flag settings a session process is sent right after `initialize`, at the session's current
/// `posture` and own rules, pre-approved what `pre_approvals` keeps: the whole permission rules,
/// and the command sandbox at Sandboxed. Commands reach `command_channel` where one opened,
/// and cannot write `write_denials` regardless of any file grants.
/// Fails as [`compose_claude_permissions`] does.
pub(crate) fn compose_claude_start_permissions(
    request: &ClaudePermissionsRequest<'_>,
    posture: Option<&ExecutionPosture>,
    command_channel: Option<&ClaudeCommandChannel>,
    write_denials: &[PathBuf],
    pre_approvals: ClaudePreApprovals<'_>,
    git: Option<&ProtectedGitNames>,
) -> Result<ClaudeFlagSettings, ClaudeRulesError> {
    let writable_roots = posture.map_or_default(ExecutionPosture::writable_roots);
    let level = posture.map(ExecutionPosture::permission_level);
    let mut permissions = compose_claude_permissions(request, writable_roots, level)?;
    let sandbox = match pre_approvals {
        ClaudePreApprovals::Kept => (level == Some(PermissionLevel::Sandboxed)).then(|| {
            compose_claude_sandbox_settings(writable_roots, command_channel, write_denials, git)
        }),
        // The sandbox runs a command unasked, so a process pre-approved nothing runs without it.
        ClaudePreApprovals::DenyRulesOnly(person_deny_rules) => {
            permissions.allow.clear();
            permissions.deny.extend_from_slice(person_deny_rules);
            None
        }
    };
    Ok(ClaudeFlagSettings {
        permissions: Some(permissions),
        // An absent setting leaves the provider's own sandbox untouched.
        sandbox: sandbox.map(ClaudeSandboxSend::On),
        ..ClaudeFlagSettings::default()
    })
}

/// The session's whole permission rules at `level` with `writable_roots`: the credential paths
/// denied to every file-reading tool, a writable git folder's `hooks/` and `config` denied to every
/// editing tool, unmanaged provider launches denied in PowerShell and at Sandboxed and YOLO in Bash,
/// and the session's own rules; no ask rule, so at Reviewed Claude Code's own reviewer decides
/// every call no rule of the person's asks for. At Sandboxed the file tools are held to the working
/// directories, the agent-memory folder one of them, with the memory folder, the working folder and
/// each folder the person's own settings add as a working directory allowed to the editing tools,
/// and none of the session's own file-change allows. Claude Code
/// replaces the document whole at each flag-settings send, so a process's start, a level move and
/// a rule's grant or revoke each send all of it. Fails as the session's own rules fail to compose.
pub(crate) fn compose_claude_permissions(
    request: &ClaudePermissionsRequest<'_>,
    writable_roots: &[FilesystemPath],
    level: Option<PermissionLevel>,
) -> Result<ClaudePermissionsDocument, ClaudeRulesError> {
    let path_rules = request.path_rules;
    let is_sandboxed = level == Some(PermissionLevel::Sandboxed);
    // A file allow opens its folder to sandboxed commands, so none stands at Sandboxed.
    let kept_rules: Vec<ProviderAskRule>;
    let session_rules = if is_sandboxed {
        kept_rules = request
            .session_rules
            .iter()
            .filter(|rule| {
                !(rule.action == ToolCallActionKind::FileChange
                    && rule.sense == RememberedRuleSense::Allow)
            })
            .cloned()
            .collect();
        &kept_rules[..]
    } else {
        request.session_rules
    };
    let own = compose_claude_session_rule_lists(session_rules, path_rules)?;
    let mut deny: Vec<String> = request
        .credential_deny_paths
        .iter()
        .map(|denied| {
            let path = denied.path.to_string_lossy();
            match denied.kind {
                // A folder's rule covers everything under it; a file's names the file itself.
                CredentialDenyPathKind::Folder => path_rule("Read", &path, Some("**"), path_rules),
                CredentialDenyPathKind::File => path_rule("Read", &path, None, path_rules),
            }
        })
        .collect();
    deny.extend(own.deny);
    // Claude Code parses PowerShell itself. Bash and Monitor also share the Bash pre-tool
    // check. Keep their native denials at levels where no tool ask reaches the daemon.
    for form in plain_background_work_forms(request.background_work) {
        deny.push(format!("{CLAUDE_POWERSHELL_TOOL_NAME}({form})"));
        deny.push(format!("{CLAUDE_POWERSHELL_TOOL_NAME}({form} *)"));
        if is_sandboxed || level == Some(PermissionLevel::Yolo) {
            deny.push(format!("{CLAUDE_SHELL_TOOL_NAME}({form})"));
            deny.push(format!("{CLAUDE_SHELL_TOOL_NAME}({form} *)"));
        }
    }
    // A writable root is the repository's git folder, which the sandbox lets a command write but
    // for its hooks and config; the editing tools get the same exclusions.
    for root in writable_roots {
        deny.push(path_rule(
            "Edit",
            root.as_str(),
            Some("hooks/**"),
            path_rules,
        ));
        deny.push(path_rule("Edit", root.as_str(), Some("config"), path_rules));
    }
    let mut allow = Vec::new();
    let mut additional_directories = Vec::new();
    if is_sandboxed {
        // `Edit` covers every editing tool; Claude Code never reads a `Write` path rule.
        for folder in request.memory_folders {
            let folder = folder.to_string_lossy();
            allow.push(path_rule("Read", &folder, Some("**"), path_rules));
            allow.push(path_rule("Edit", &folder, Some("**"), path_rules));
            additional_directories.push(folder.into_owned());
        }
        // `dontAsk` refuses an edit no rule allows. The git folder gets none: Claude Code's
        // protected-path check refuses the editing tools there before any allow rule, so only
        // commands write it, through the sandbox.
        for folder in request.working_folders {
            let folder = folder.to_string_lossy();
            allow.push(path_rule("Edit", &folder, Some("**"), path_rules));
        }
        // Claude Code counts these as working directories, so the file tools write there as in
        // the worktree; a folder only the sandbox's own list names stays the commands' alone, and
        // one the daemon cannot place gets no grant that could land on another folder.
        for added in request.added_folders {
            if added.is_granted_file_tools() {
                allow.push(path_rule(
                    "Edit",
                    added.folder.path.as_str(),
                    Some("**"),
                    path_rules,
                ));
            }
        }
    }
    allow.extend(own.allow);
    Ok(ClaudePermissionsDocument {
        allow,
        deny,
        additional_directories,
        block_writes_outside_working_directories: is_sandboxed.then_some(ClaudeFixedSwitch),
    })
}

/// The command sandbox at Sandboxed, running each command it wraps unasked, writable in
/// `writable_roots` and in `command_channel`'s folder, where the wrapper and askpass a command runs
/// under write their records, but not in its requests folder, which only the daemon writes, nor in
/// the protected tools and memory folders. Sent in the flag settings right after a
/// process's `initialize`, at a live move into Sandboxed and at the launch of a process that
/// continues a turn. `allowUnsandboxedCommands: false` leaves no escape from it and keeps a
/// repository's own settings files from loosening it, the person's own user settings still opening
/// what they name; the empty exclusion list adds none of the daemon's own.
pub(crate) fn compose_claude_sandbox_settings(
    writable_roots: &[FilesystemPath],
    command_channel: Option<&ClaudeCommandChannel>,
    write_denials: &[PathBuf],
    git: Option<&ProtectedGitNames>,
) -> ClaudeSandboxSettings {
    let folder_text = |folder: &Path| folder.to_string_lossy().into_owned();
    ClaudeSandboxSettings {
        enabled: ClaudeFixedSwitch,
        fail_if_unavailable: ClaudeFixedSwitch,
        auto_allow_bash_if_sandboxed: ClaudeFixedSwitch,
        allow_unsandboxed_commands: ClaudeFixedSwitch,
        excluded_commands: Vec::new(),
        filesystem: ClaudeSandboxFilesystem {
            allow_write: writable_roots
                .iter()
                .map(|root| root.as_str().to_owned())
                .chain(command_channel.map(|channel| folder_text(channel.folder())))
                .collect(),
            deny_write: command_channel
                .map(|channel| folder_text(&channel.requests_folder()))
                .into_iter()
                .chain(write_denials.iter().map(|folder| folder_text(folder)))
                .chain(
                    git.into_iter()
                        .flat_map(|git| {
                            let pointer =
                                git.worktree_record.as_ref().map(|_| git.pointer.as_path());
                            git.protected_paths().chain(pointer)
                        })
                        .map(sidekicks_platforms::wsl::process_path),
                )
                .collect(),
        },
    }
}

// The variables the app sets on every Claude Code process, from its descriptor: in the
// document's `env` they outrank an `env` in the person's own settings files, which would overwrite
// them in the starting environment.
fn compose_app_variables() -> BTreeMap<Cow<'static, str>, String> {
    DESCRIPTOR
        .settings_environment
        .iter()
        .map(|(name, value)| (Cow::Borrowed(*name), (*value).to_owned()))
        .collect()
}

// The variables a session process's commands run with: git kept from asking on a terminal, and
// `command_channel`'s wrapper and askpass where one opened; for a process that may ask no one, the
// variables that fail a git or ssh question at once. In the document's `env` they outrank an `env`
// in the person's own settings files, which would unwrap the commands in the starting environment.
fn compose_command_variables(
    command_channel: Option<&ClaudeCommandChannel>,
    can_ask_for_credentials: bool,
) -> Vec<(&'static str, String)> {
    if !can_ask_for_credentials {
        return NO_PROMPT_ENVIRONMENT
            .iter()
            .map(|(name, value)| (*name, (*value).to_owned()))
            .collect();
    }
    let (prompt_variable, prompt_off) = GIT_TERMINAL_PROMPT_OFF;
    std::iter::once((prompt_variable, prompt_off.to_owned()))
        .chain(
            command_channel
                .into_iter()
                .flat_map(|channel| channel.environment().iter().cloned()),
        )
        .collect()
}

// A `tool` rule on the absolute `path`, as Claude Code matches it (`Read(//c/Users/a/**)`), with
// `glob` under it where given.
fn path_rule(tool: &str, path: &str, glob: Option<&str>, path_rules: PathRules) -> String {
    let content = compose_path_content(path, path_rules);
    match glob {
        Some(glob) => format!("{tool}({}/{glob})", content.trim_end_matches('/')),
        None => format!("{tool}({content})"),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use rstest::rstest;
    use serde_json::Value;
    use sidekicks_contracts::session::controls::methods::PermissionLevel;
    use sidekicks_contracts::wire::integer::SafeInt;
    use sidekicks_platforms::PathRules;
    use sidekicks_provider::background_work::BackgroundWorkForms;
    use sidekicks_provider::driver::session_control::SubagentPolicy;
    use sidekicks_provider::driver::test_registry::new_session_id;
    use sidekicks_provider::pricing::receiver::TelemetryTarget;
    use sidekicks_provider::pricing::receiver::bearers::{TelemetryBearers, TelemetryHolderId};
    use sidekicks_provider::run::posture::{CredentialDenyPath, CredentialDenyPathKind};

    use super::{
        ClaudePermissionsRequest, ClaudeSpawnSettings, compose_claude_permissions,
        compose_claude_spawn_settings,
    };
    use crate::DESCRIPTOR;
    use crate::session::memory::CLAUDE_AUTO_MEMORY_SETTING;
    use crate::session::scripted::channel::ScriptedChannel;
    use crate::session::scripted::scripted_live_session;
    use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;

    // A session's set `Auto memory` switch reaches the `--settings` document its process starts
    // with as `autoMemoryEnabled`, and a switch never set sends no key. Killed by the legs' switch
    // left out of the document, and by a switch never set sending a value, which would turn auto
    // memory on over the person's own settings.
    #[rstest]
    #[case::on(Some(true))]
    #[case::off(Some(false))]
    #[case::never_set(None)]
    #[tokio::test]
    async fn a_set_switch_reaches_the_settings_document_as_auto_memory_enabled(
        #[case] auto_memory: Option<bool>,
    ) {
        let live = scripted_live_session(new_session_id(), Arc::new(ScriptedChannel::default()));
        let legs = ClaudeSpawnBoundLegs {
            auto_memory,
            ..live.spawn_bound_legs
        };

        let document = serde_json::to_value(compose_claude_spawn_settings(&legs))
            .expect("the document serializes");

        assert_eq!(
            document.get(CLAUDE_AUTO_MEMORY_SETTING),
            auto_memory.map(Value::Bool).as_ref()
        );
    }

    // The process inherits the person's own limits unless the session overrides them.
    #[tokio::test]
    async fn only_configured_helper_limits_reach_the_settings_document() {
        let live = scripted_live_session(new_session_id(), Arc::new(ScriptedChannel::default()));
        let mut legs = live.spawn_bound_legs;
        for (count, depth) in [(Some(4), Some(1)), (None, None)] {
            legs.subagent_policy = Some(SubagentPolicy::from_helper_limit(
                count.and_then(SafeInt::new),
                depth.and_then(SafeInt::new),
                Vec::new(),
            ));
            let document = serde_json::to_value(compose_claude_spawn_settings(&legs))
                .expect("the document serializes");
            let env = &document["env"];
            assert_eq!(
                env.get("CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS"),
                count.map(|value| Value::String(value.to_string())).as_ref()
            );
            assert_eq!(
                env.get("CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH"),
                depth.map(|value| Value::String(value.to_string())).as_ref()
            );
        }
    }

    // Killed by the derived `Debug`, which writes the export's `Authorization` value into any log
    // line or panic that prints the document.
    #[test]
    fn a_printed_document_names_its_variables_without_the_token() {
        let bearers = Arc::new(TelemetryBearers::default());
        let bearer = bearers
            .mint(DESCRIPTOR.provider_id(), TelemetryHolderId::new(1))
            .expect("a token mints");
        let target = TelemetryTarget::new(43_210, bearers);
        let mut settings = ClaudeSpawnSettings::short_process();
        settings.set_telemetry_switches(Some((&target, &bearer)));

        let printed = format!("{settings:?}");

        assert!(printed.contains("OTEL_EXPORTER_OTLP_HEADERS"));
        assert!(!printed.contains(bearer.exporter_headers().as_str()));
    }

    // Killed by dropping the credential paths from `permissions.deny`, which lets every
    // file-reading tool read them, by a folder's rule that leaves out what is under it, and by a
    // file's rule widened to a folder's.
    #[test]
    fn each_credential_path_is_denied_to_the_file_reading_tools() {
        let denied = |path: &str, kind| CredentialDenyPath {
            path: PathBuf::from(path),
            kind,
        };
        let credential_deny_paths = [
            denied("/Users/alice/.ssh", CredentialDenyPathKind::Folder),
            denied("/Users/alice/.aws", CredentialDenyPathKind::Folder),
            denied("/Users/alice/.netrc", CredentialDenyPathKind::File),
        ];
        let request = ClaudePermissionsRequest {
            credential_deny_paths: &credential_deny_paths,
            memory_folders: &[],
            working_folders: &[],
            session_rules: &[],
            path_rules: PathRules::Posix,
            background_work: &BackgroundWorkForms::of_providers(&[]),
            added_folders: &[],
        };

        let document = compose_claude_permissions(&request, &[], Some(PermissionLevel::Ask))
            .expect("the rules compose");

        assert_eq!(
            document.deny,
            [
                "Read(//Users/alice/.ssh/**)",
                "Read(//Users/alice/.aws/**)",
                "Read(//Users/alice/.netrc)",
            ]
        );
    }
}
