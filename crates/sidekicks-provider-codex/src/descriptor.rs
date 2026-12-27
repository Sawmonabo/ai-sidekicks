//! Codex's fixed facts: its command and how it is installed and updated, folders,
//! environment, tool servers and the names it writes.

use serde::Deserialize;
use sidekicks_contracts::agent::provider_binding::AgentBindingSwitchBoundary;
use sidekicks_contracts::mcp::server::config::{McpDeclaredConfigMember, McpTransport};
use sidekicks_contracts::provider::settings::ProviderCommandRoute::{
    Answer, ServiceTier, Unavailable,
};
use sidekicks_contracts::provider::settings::ProviderVersion;
use sidekicks_contracts::voice::VoiceKind;
use sidekicks_platforms::{
    LinuxSystemFolder, MacosSystemFolder, SystemFolder, SystemFolders, WindowsSystemFolder,
};
use sidekicks_provider::cloud::{CloudCommands, CloudHelp};
use sidekicks_provider::driver::agent_tools::{
    AgentToolInstructions, AgentToolLoading, AgentToolLongCall, AgentToolWait,
};
use sidekicks_provider::driver::install_table::{
    InstallFolder, InstallFolderBase, InstallKindUpdate, LatestVersionAddress, LatestVersionMarker,
    LatestVersionReadError, ProviderCommand, ProviderCommandLookup, ProviderInstallKind,
    ProviderUpdateCommand, read_homebrew_cask_version, read_marker_version,
};
use sidekicks_provider::driver::{
    ProviderDescriptor, ProviderMemoryEstimates, ProviderSwitchBoundaries,
};

use crate::config_read::permission_profiles::SANDBOX_MODE_KEY;
use crate::mcp::server_name::CODEX_MCP_SERVER_NAMES;
use crate::output_speed::{FLEX, ULTRAFAST};
use crate::release_notes::release_notes_address;
use crate::service::registry::CODEX_SWITCHING_HOME_FOLDER;
use crate::tools::CODEX_BUILT_IN_TOOLS;
use crate::written_names::CODEX_WRITTEN_NAME_FORMS;

/// The text every Codex release tag starts with, before the release's version.
pub(crate) const RELEASE_TAG_PREFIX: &str = "rust-v";

const PRIORITY: &str = "priority";

// Codex's release channel, whose answer names the newest release by its tag.
const CHANNEL_MARKER: LatestVersionMarker = LatestVersionMarker {
    address: LatestVersionAddress::Fixed("https://releases.openai.com/codex/channels/latest"),
    read_version: read_codex_channel_version,
};

// `codex update`, which itself picks the update for the way Codex was installed, and says so in
// its own words when it cannot tell.
const CODEX_UPDATE: ProviderUpdateCommand = ProviderUpdateCommand::OwnCommand(&["update"]);

// The variable naming the release Codex's installer installs.
const CODEX_RELEASE_VARIABLE: &str = "CODEX_RELEASE";

// The variable that keeps Codex's installer and its update from asking anything.
const CODEX_NON_INTERACTIVE: &[(&str, &str)] = &[("CODEX_NON_INTERACTIVE", "1")];

// Codex's installer on Windows, as Codex gives it.
const CODEX_WINDOWS_INSTALLER: &str =
    r#"powershell -ExecutionPolicy ByPass -c "irm https://chatgpt.com/codex/install.ps1 | iex""#;

// A standalone install held at one release: rerunning its installer at the channel's release
// keeps it pinned.
const HELD_AT_RELEASE: InstallKindUpdate = InstallKindUpdate {
    kind: ProviderInstallKind::PinnedNative,
    command: ProviderUpdateCommand::InstallerAtRelease {
        release_variable: CODEX_RELEASE_VARIABLE,
    },
    marker: CHANNEL_MARKER,
};

// How each kind of install updates on macOS and Linux.
const CODEX_UNIX_KINDS: &[InstallKindUpdate] = &[
    updated_by_codex(ProviderInstallKind::Native),
    HELD_AT_RELEASE,
    updated_by_codex(ProviderInstallKind::GlobalPackage),
    InstallKindUpdate {
        kind: ProviderInstallKind::HomebrewCask("codex"),
        command: CODEX_UPDATE,
        marker: LatestVersionMarker {
            address: LatestVersionAddress::Fixed("https://formulae.brew.sh/api/cask/codex.json"),
            read_version: read_homebrew_cask_version,
        },
    },
];

// How each kind of install updates on Windows.
const CODEX_WINDOWS_KINDS: &[InstallKindUpdate] = &[
    updated_by_codex(ProviderInstallKind::Native),
    HELD_AT_RELEASE,
    updated_by_codex(ProviderInstallKind::GlobalPackage),
];

/// Codex's fixed facts, which the daemon's table of providers lists.
pub const DESCRIPTOR: ProviderDescriptor = ProviderDescriptor {
    command_sandbox_programs: &[],
    prepare_guest_folder: Some(crate::service::supervisor::start::prepare_service_folder),
    guest_inboxes: None,
    guest_calibration: Some(sidekicks_provider::wsl::GuestCalibration {
        folder: crate::calibration::measurement::CALIBRATION_FOLDER_NAME,
        serve: crate::calibration::serve_endpoint,
    }),
    id: "codex",
    name: "Codex",
    // Its own word for `config.toml`, as its loader's messages and its app-server protocol say it.
    settings_file_word: "config file",
    allows_extended_goal_spelling: true,
    // The terminal handles these words locally. A turn with the same text cannot run them.
    command_routes: &[
        ("daybreak", Answer),
        ("fast", ServiceTier),
        (PRIORITY, ServiceTier),
        (FLEX, ServiceTier),
        (ULTRAFAST, ServiceTier),
        ("presets", Unavailable),
        ("ide", Unavailable),
        ("keymap", Unavailable),
        ("vim", Unavailable),
        ("setup-default-sandbox", Unavailable),
        ("experimental", Unavailable),
        ("approve", Unavailable),
        ("import", Unavailable),
        ("archive", Unavailable),
        ("delete", Unavailable),
        ("resume", Unavailable),
        ("app", Unavailable),
        ("init", Unavailable),
        ("recap", Unavailable),
        ("dot", Unavailable),
        ("export", Unavailable),
        ("raw", Unavailable),
        ("tui", Unavailable),
        ("mention", Unavailable),
        ("daemon", Unavailable),
        ("rc", Unavailable),
        ("remote", Unavailable),
        ("warnings", Unavailable),
        ("debug-config", Unavailable),
        ("title", Unavailable),
        ("statusline", Unavailable),
        ("theme", Unavailable),
        ("pets", Unavailable),
        ("pet", Unavailable),
        ("apps", Unavailable),
        ("plugins", Unavailable),
        ("logout", Unavailable),
        ("quit", Unavailable),
        ("exit", Unavailable),
        ("feedback", Unavailable),
        ("rollout", Unavailable),
        ("test-approval", Unavailable),
        ("debug-m-drop", Unavailable),
        ("debug-m-update", Unavailable),
    ],
    token_limits_line: None,
    release_notes_address,
    plan_words: &[
        ("free", "Free"),
        ("go", "Go"),
        ("plus", "Plus"),
        ("prolite", "Pro"),
        ("pro", "Pro (More)"),
        ("promax", "Pro (Max)"),
        ("team", "Business"),
        ("self_serve_business_usage_based", "Business"),
        ("self_serve_business_prolite", "Business Premium"),
        ("business", "Enterprise"),
        ("ent26", "Enterprise"),
        ("enterprise_cbp_usage_based", "Enterprise"),
        ("enterprise", "Enterprise"),
        ("enterprise_cbp_automation", "Enterprise (Automation)"),
        ("edu", "Edu"),
        ("edu_plus", "Edu Plus"),
        ("edu_pro", "Edu Pro"),
    ],
    built_in_tools: &CODEX_BUILT_IN_TOOLS,
    command: ProviderCommand {
        native_program: Some(crate::native_program::prepare_native_program),
        version_token: |text| text.strip_prefix("codex-cli "),
        version_arguments: Vec::new,
        cloud_help: Some(cloud_help),
        read_update: Some(sidekicks_provider::installation::ReadUpdate {
            policy: crate::self_update::read_update,
            package_path: Some(crate::self_update::package_path),
        }),
        windows: Some(ProviderCommandLookup {
            names: &["codex"],
            install_folders: &[InstallFolder {
                base: InstallFolderBase::UserPrograms,
                components: &["OpenAI", "Codex", "bin"],
            }],
            installer: CODEX_WINDOWS_INSTALLER,
            non_interactive: CODEX_NON_INTERACTIVE,
            kinds: CODEX_WINDOWS_KINDS,
            unknown: updated_by_codex(ProviderInstallKind::Unknown),
        }),
        unix: Some(ProviderCommandLookup {
            names: &["codex"],
            install_folders: &[InstallFolder {
                base: InstallFolderBase::Home,
                components: &[".local", "bin"],
            }],
            installer: "curl -fsSL https://chatgpt.com/codex/install.sh | sh",
            non_interactive: CODEX_NON_INTERACTIVE,
            kinds: CODEX_UNIX_KINDS,
            unknown: updated_by_codex(ProviderInstallKind::Unknown),
        }),
    },
    // Where its system `config.toml` and `requirements.toml` sit; macOS reads the Unix folder.
    managed_settings_folders: SystemFolders {
        macos: Some(SystemFolder {
            base: MacosSystemFolder::Etc,
            components: &["codex"],
        }),
        linux: Some(SystemFolder {
            base: LinuxSystemFolder::Etc,
            components: &["codex"],
        }),
        windows: Some(SystemFolder {
            base: WindowsSystemFolder::ProgramData,
            components: &["OpenAI", "Codex"],
        }),
    },
    // The whole service measured at 53 to 61 MB, and each conversation on a running service at
    // 1.8 to 3.0 MB more.
    memory: ProviderMemoryEstimates {
        process_bytes: 61_000_000,
        conversation_bytes: Some(3_000_000),
    },
    // Clear the thread tier with null. A single turn uses this value verbatim.
    standard_output_speed: "default",
    fast_output_speed: Some(PRIORITY),
    // It lists its service tiers on each model of its catalog.
    output_speed_levels: None,
    // Each turn carries the model, effort, service tier and window it runs on.
    switch_boundaries: ProviderSwitchBoundaries {
        model_id: AgentBindingSwitchBoundary::TurnBoundary,
        effort: AgentBindingSwitchBoundary::TurnBoundary,
        output_speed: AgentBindingSwitchBoundary::TurnBoundary,
        options: AgentBindingSwitchBoundary::TurnBoundary,
        larger_window: AgentBindingSwitchBoundary::TurnBoundary,
    },
    // It documents no update switch; the driver runs one exact build path instead.
    settings_environment: &[],
    // Carries the app-server binary's path into the launch prelude, which never interpolates it;
    // and opens the shutdown request on the lasting service's control socket, which Codex reads on
    // Windows alone.
    launch_environment_names: &["CODEX_APP_SERVER_BIN", "CODEX_DAEMON_SHUTDOWN_SOCKET"],
    // The account's own `CODEX_HOME`.
    credential_home_environment_names: &["CODEX_HOME"],
    // Its sign-in variables are withheld from Codex's own processes alone, on the homes the daemon
    // owns, so the commands it runs see what they would under Codex run directly.
    withheld_environment_names: &[],
    // Codex reads no variable a host app sets about its own session; the session and thread ids
    // it sets are on the commands it runs, over any inherited.
    host_session_environment_names: &[],
    screen_reader_environment_names: &[],
    voice_kinds: &[VoiceKind::Call],
    // It reaches no server over server-sent events.
    mcp_transports: &[McpTransport::Stdio, McpTransport::Http],
    mcp_config_members: &[
        McpDeclaredConfigMember::EnvVars,
        McpDeclaredConfigMember::Required,
        McpDeclaredConfigMember::StartupTimeoutSec,
        McpDeclaredConfigMember::ToolTimeoutSec,
        McpDeclaredConfigMember::BearerTokenEnvVar,
        McpDeclaredConfigMember::EnvHttpHeaders,
        McpDeclaredConfigMember::OauthScopes,
        McpDeclaredConfigMember::OauthResource,
    ],
    mcp_server_names: CODEX_MCP_SERVER_NAMES,
    // Only sessions of this project receive its private declarations from the daemon.
    is_mcp_local_scope_emulated: true,
    mcp_connector_group_name: Some("ChatGPT"),
    mcp_connector_place_name: Some("ChatGPT app"),
    // Each call's `mcp_servers` table carries the session's set.
    takes_session_tool_servers: true,
    // Codex's own limit on a skill's name.
    skill_name_max_length: Some(64),
    skill_call_sigil: "$",
    agent_call_prefix: "",
    agent_roots: &[".codex/agents"],
    agent_file_extension: "toml",
    skill_files: Some(crate::skills::FILES),
    tool_stand_ins: crate::tools::TOOL_STAND_INS,
    written_name_forms: &CODEX_WRITTEN_NAME_FORMS,
    permission_identifiers: &[
        "sandbox_permissions",
        SANDBOX_MODE_KEY,
        "request_user_input",
        "<proposed_plan>",
    ],
    background_work: None,
    callback_tools_asked: false,
    terminal_tool_level: None,
    // Its tool search defers a whole tool-server entry, never one tool of it.
    agent_tool_changes: sidekicks_provider::driver::agent_tools::AgentToolChanges::Reopen,
    agent_tool_loading: AgentToolLoading::EntryPerLoading,
    // It pastes a server's `instructions` into every tool's description, so the rules go as the
    // conversation's `developerInstructions`.
    agent_tool_instructions: AgentToolInstructions::OnConversation,
    // A held call costs it a model pass about a minute, so a wait answers at once and wakes it.
    agent_tool_wait: AgentToolWait::AnsweredThenWoken,
    // It cuts a call at its entry's `tool_timeout_sec`, so the daemon answers a long one with a
    // task handle.
    agent_tool_long_call: AgentToolLongCall::DaemonHandle,
    offers_helper_depth: false,
    // It has no wake-up tool of its own.
    own_wake_up_tool: None,
    // Its login runs its own loopback listener for the browser's return.
    can_mcp_sign_in_return_to_daemon_receiver: false,
    // Each thread's rollout, a spawned child thread's under its own id.
    account_home_conversation_folders: &[&["sessions"]],
    // Its memories stay each home's own, read in by the memory import.
    account_home_memory_folder: None,
    // The home of the one service every session that follows the current account runs in.
    switching_home_folder: Some(CODEX_SWITCHING_HOME_FOLDER),
    storage_folders: &[
        "codex",
        crate::lifecycle::CODEX_HELPER_ROLES_FOLDER_NAME,
        crate::calibration::measurement::CALIBRATION_FOLDER_NAME,
        crate::service::record::RECORD_FOLDER_NAME,
        crate::service::supervisor::start::CODEX_SERVICE_WORKING_FOLDER,
        crate::service::registry::CODEX_CAPABILITY_READ_FOLDER,
        crate::service::registry::CODEX_MCP_SIGN_IN_FOLDER,
        crate::service::registry::personal_folder::read::CODEX_ABSENT_FOLDER_READ_FOLDER,
    ],
    // `auth.json` sits in the home `CODEX_HOME` names.
    account_home_credential_store_folder: &[],
    shell_prefix_command: None,
    terminal_resume_command: "codex resume",
};

// An install of `kind` that `codex update` keeps on the channel's newest release.
const fn updated_by_codex(kind: ProviderInstallKind) -> InstallKindUpdate {
    InstallKindUpdate {
        kind,
        command: CODEX_UPDATE,
        marker: CHANNEL_MARKER,
    }
}

// The channel's answer as its release's version, the tag less its prefix.
fn read_codex_channel_version(body: &[u8]) -> Result<ProviderVersion, LatestVersionReadError> {
    let release: CodexChannelRelease =
        serde_json::from_slice(body).map_err(LatestVersionReadError::NotJson)?;
    let version = release
        .tag_name
        .strip_prefix(RELEASE_TAG_PREFIX)
        .ok_or(LatestVersionReadError::UnknownTag)?;
    read_marker_version(version)
}

// The one member of the channel's answer the marker reads.
#[derive(Deserialize)]
struct CodexChannelRelease {
    tag_name: String,
}

// The interactive --cloud option addresses a thread. Only the task subcommand has attempts.
fn cloud_help(help: &str) -> CloudHelp {
    if has_command(help, "cloud") {
        CloudHelp::Topic {
            name: "cloud",
            read: |topic| CloudCommands::Tasks {
                submit: has_command(topic, "exec"),
                list: has_command(topic, "list"),
                diff: has_command(topic, "diff"),
            },
        }
    } else {
        CloudHelp::Known(CloudCommands::Tasks {
            submit: false,
            list: false,
            diff: false,
        })
    }
}

fn has_command(help: &str, name: &str) -> bool {
    help.lines()
        .skip_while(|line| line.trim() != "Commands:")
        .skip(1)
        .take_while(|line| line.starts_with(' '))
        .any(|line| line.split_ascii_whitespace().next() == Some(name))
}

/// Codex's descriptor for its own id, `None` for any other: the lookup the driver's tests hand an
/// account registry, so a home they mint is furnished as Codex's.
#[cfg(test)]
pub(crate) fn find_codex_descriptor(provider_id: &str) -> Option<&'static ProviderDescriptor> {
    (provider_id == DESCRIPTOR.id).then_some(&DESCRIPTOR)
}

#[cfg(test)]
mod tests {
    use super::read_codex_channel_version;

    // The channel's answer reads as its tag less `rust-v`, not as an asset's name. Killed by a
    // read of another member or a tag kept whole.
    #[test]
    fn channel_answer_reads_as_its_tag_version() {
        let body = br#"{
            "assets": [{"name": "openai_codex_cli_bin-0.166.0-py3-none-win_arm64.whl"}],
            "tag_name": "rust-v0.166.0"
        }"#;
        let version = read_codex_channel_version(body).expect("the channel's answer reads");
        assert_eq!(version.as_str(), "0.166.0");
    }
}
