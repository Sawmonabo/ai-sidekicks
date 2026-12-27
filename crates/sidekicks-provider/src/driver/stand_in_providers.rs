//! Two stand-in providers the tests of every crate register and look up in place of the real
//! ones: the first carries each kind of fact a provider that prefixes its shell commands, keeps
//! background work and keeps its agents' memory and sign-in in folders of its home declares, the
//! second each kind a provider with a switching home and no background work declares, and the two
//! differ in every fact a test compares between two providers.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::agent::provider_binding::AgentBindingSwitchBoundary;
use sidekicks_contracts::mcp::server::config::McpTransport;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::{KeychainSignIn, SystemFolders};

use crate::driver::agent_tools::{
    AgentToolInstructions, AgentToolLoading, AgentToolLongCall, AgentToolWait,
};
use crate::driver::contract::ProviderDriver;
use crate::driver::contract::account::{HelperModeAccountLegs, ProviderSignOutProgress};
use crate::driver::contract::error::DriverError;
use crate::driver::install_table::{
    InstallKindUpdate, LatestVersionAddress, LatestVersionMarker, ProviderCommand,
    ProviderCommandLookup, ProviderInstallKind, ProviderUpdateCommand, read_homebrew_cask_version,
};
use crate::driver::{
    BackgroundWork, DriverServices, HelperModeServices, ProviderAccountFolders, ProviderDescriptor,
    ProviderMemoryEstimates, ProviderRegistration, ProviderSwitchBoundaries, ShellPrefixCommand,
    descriptor_in,
};
use crate::tool_server_name::{DAEMON_TOOL_SERVER_NAMES, McpServerNameRule};

/// The stand-in providers, the first then the second, in the order the test registry registers
/// them.
pub const STAND_IN_PROVIDERS: &[&ProviderDescriptor] = &[&FIRST_STAND_IN, &SECOND_STAND_IN];

/// How the first stand-in starts the line it hands the command wrapper for an agent's command; the
/// rest of the line is the command, and a line that starts any other way is no agent's command.
pub const STAND_IN_AGENT_LINE_START: &str = ": stand-in agent command; ";

// How a stand-in's install updates: its own `update`, reading a cask-shaped marker.
const STAND_IN_UNKNOWN_INSTALL: InstallKindUpdate = InstallKindUpdate {
    kind: ProviderInstallKind::Unknown,
    command: ProviderUpdateCommand::OwnCommand(&["update"]),
    marker: LatestVersionMarker {
        address: LatestVersionAddress::Fixed("https://stand-in.invalid/latest.json"),
        read_version: read_homebrew_cask_version,
    },
};

// A provider that runs every shell command through the wrapper's link, keeps background work, and
// keeps its agents' memory and its sign-in in folders of each account home.
const FIRST_STAND_IN: ProviderDescriptor = ProviderDescriptor {
    command_sandbox_programs: &[],
    prepare_guest_folder: None,
    guest_inboxes: None,
    guest_calibration: None,
    id: "stand-in-a",
    name: "Stand-in A",
    settings_file_word: "settings",
    allows_extended_goal_spelling: false,
    command_routes: &[],
    token_limits_line: None,
    release_notes_address: first_release_notes_address,
    plan_words: &[],
    built_in_tools: &[],
    command: ProviderCommand {
        native_program: None,
        version_token: |text| text.strip_prefix("tool "),
        version_arguments: Vec::new,
        cloud_help: None,
        read_update: None,
        windows: Some(ProviderCommandLookup {
            names: &["stand-in-a"],
            install_folders: &[],
            installer: "stand-in-a-install",
            non_interactive: &[],
            kinds: &[],
            unknown: STAND_IN_UNKNOWN_INSTALL,
        }),
        unix: Some(ProviderCommandLookup {
            names: &["stand-in-a"],
            install_folders: &[],
            installer: "stand-in-a-install",
            non_interactive: &[],
            kinds: &[],
            unknown: STAND_IN_UNKNOWN_INSTALL,
        }),
    },
    managed_settings_folders: NO_SYSTEM_FOLDERS,
    memory: ProviderMemoryEstimates {
        process_bytes: 100_000_000,
        conversation_bytes: None,
    },
    standard_output_speed: "standard",
    fast_output_speed: Some("fast"),
    output_speed_levels: Some(&["standard", "fast"]),
    switch_boundaries: TURN_BOUNDARY_SWITCHES,
    settings_environment: &[],
    launch_environment_names: &[],
    credential_home_environment_names: &["STAND_IN_A_HOME"],
    withheld_environment_names: &["STAND_IN_A_TOKEN"],
    host_session_environment_names: &[],
    screen_reader_environment_names: &["STAND_IN_A_SCREEN_READER"],
    voice_kinds: &[],
    mcp_transports: &[McpTransport::Stdio, McpTransport::Http],
    mcp_config_members: &[],
    mcp_server_names: STAND_IN_SERVER_NAMES,
    mcp_connector_group_name: None,
    mcp_connector_place_name: None,
    is_mcp_local_scope_emulated: false,
    takes_session_tool_servers: false,
    skill_name_max_length: None,
    skill_call_sigil: "/",
    agent_call_prefix: "@agent-",
    agent_roots: &[],
    agent_file_extension: "md",
    skill_files: None,
    tool_stand_ins: &[],
    offers_helper_depth: true,
    written_name_forms: &[],
    permission_identifiers: &[],
    background_work: Some(BackgroundWork {
        subcommands: &["agents", "daemon"],
        flags: &["--bg", "--background"],
        refusal: "`stand-in-a agents`, `stand-in-a daemon` and `stand-in-a --bg` start work \
                  outside this session and are refused inside it.",
        off_switch: ("STAND_IN_A_BACKGROUND_WORK", "off"),
    }),
    callback_tools_asked: true,
    terminal_tool_level: None,
    agent_tool_changes: crate::driver::agent_tools::AgentToolChanges::Relist,
    agent_tool_loading: AgentToolLoading::MarkedOnListing {
        meta_key: "stand-in-a/loadUpFront",
    },
    agent_tool_instructions: AgentToolInstructions::OnConnection,
    agent_tool_wait: AgentToolWait::Held,
    agent_tool_long_call: AgentToolLongCall::ProviderBackgrounds,
    own_wake_up_tool: Some("StandInWakeUp"),
    can_mcp_sign_in_return_to_daemon_receiver: true,
    account_home_conversation_folders: &[&["projects"]],
    account_home_memory_folder: Some(&["agent-memory"]),
    switching_home_folder: None,
    storage_folders: &[],
    account_home_credential_store_folder: &["store"],
    shell_prefix_command: Some(ShellPrefixCommand {
        variable: "STAND_IN_A_SHELL_PREFIX",
        shell_variable: "SHELL",
        read_agent_command: read_stand_in_agent_command,
    }),
    terminal_resume_command: "stand-in-a --resume",
};

// A provider that runs one switching service in a home of its own, starts its commands through
// the daemon's relay, keeps no background work, and keeps its sign-in in the home itself.
const SECOND_STAND_IN: ProviderDescriptor = ProviderDescriptor {
    command_sandbox_programs: &[],
    prepare_guest_folder: None,
    guest_inboxes: None,
    guest_calibration: None,
    id: "stand-in-b",
    name: "Stand-in B",
    settings_file_word: "config file",
    allows_extended_goal_spelling: false,
    command_routes: &[],
    token_limits_line: None,
    release_notes_address: second_release_notes_address,
    plan_words: &[],
    built_in_tools: &[],
    command: ProviderCommand {
        native_program: None,
        version_token: |text| text.strip_prefix("tool "),
        version_arguments: Vec::new,
        cloud_help: None,
        read_update: None,
        windows: Some(ProviderCommandLookup {
            names: &["stand-in-b"],
            install_folders: &[],
            installer: "stand-in-b-install",
            non_interactive: &[],
            kinds: &[],
            unknown: STAND_IN_UNKNOWN_INSTALL,
        }),
        unix: Some(ProviderCommandLookup {
            names: &["stand-in-b"],
            install_folders: &[],
            installer: "stand-in-b-install",
            non_interactive: &[],
            kinds: &[],
            unknown: STAND_IN_UNKNOWN_INSTALL,
        }),
    },
    managed_settings_folders: NO_SYSTEM_FOLDERS,
    memory: ProviderMemoryEstimates {
        process_bytes: 50_000_000,
        conversation_bytes: Some(2_000_000),
    },
    standard_output_speed: "default",
    fast_output_speed: None,
    output_speed_levels: None,
    switch_boundaries: TURN_BOUNDARY_SWITCHES,
    settings_environment: &[],
    launch_environment_names: &[],
    credential_home_environment_names: &["STAND_IN_B_HOME"],
    withheld_environment_names: &[],
    host_session_environment_names: &[],
    screen_reader_environment_names: &[],
    voice_kinds: &[],
    mcp_transports: &[McpTransport::Stdio],
    mcp_config_members: &[],
    mcp_server_names: STAND_IN_SERVER_NAMES,
    mcp_connector_group_name: None,
    mcp_connector_place_name: None,
    is_mcp_local_scope_emulated: true,
    takes_session_tool_servers: true,
    skill_name_max_length: Some(64),
    skill_call_sigil: "$",
    agent_call_prefix: "",
    agent_roots: &[],
    agent_file_extension: "md",
    skill_files: None,
    tool_stand_ins: &[],
    offers_helper_depth: false,
    written_name_forms: &[],
    permission_identifiers: &[],
    background_work: None,
    callback_tools_asked: false,
    terminal_tool_level: None,
    agent_tool_changes: crate::driver::agent_tools::AgentToolChanges::Reopen,
    agent_tool_loading: AgentToolLoading::EntryPerLoading,
    agent_tool_instructions: AgentToolInstructions::OnConversation,
    agent_tool_wait: AgentToolWait::AnsweredThenWoken,
    agent_tool_long_call: AgentToolLongCall::DaemonHandle,
    own_wake_up_tool: None,
    can_mcp_sign_in_return_to_daemon_receiver: false,
    account_home_conversation_folders: &[&["sessions"]],
    account_home_memory_folder: None,
    switching_home_folder: Some("stand-in-b-switching"),
    storage_folders: &[],
    account_home_credential_store_folder: &[],
    shell_prefix_command: None,
    terminal_resume_command: "stand-in-b resume",
};

// Both stand-ins name no managed settings folder on any system.
const NO_SYSTEM_FOLDERS: SystemFolders = SystemFolders {
    macos: None,
    linux: None,
    windows: None,
};

// Every in-place switch of either stand-in applies at the next turn.
const TURN_BOUNDARY_SWITCHES: ProviderSwitchBoundaries = ProviderSwitchBoundaries {
    model_id: AgentBindingSwitchBoundary::TurnBoundary,
    effort: AgentBindingSwitchBoundary::TurnBoundary,
    output_speed: AgentBindingSwitchBoundary::TurnBoundary,
    options: AgentBindingSwitchBoundary::TurnBoundary,
    larger_window: AgentBindingSwitchBoundary::TurnBoundary,
};

// Letters, digits, hyphens and underscores, the whole name matched against the daemon's own
// server names, so `sidekicks` is refused and `docs` taken.
const STAND_IN_SERVER_NAMES: McpServerNameRule = McpServerNameRule::new(
    is_stand_in_server_name_character,
    "letters, digits, hyphens and underscores",
    |name| Some(name),
    &[],
    &[],
    DAEMON_TOOL_SERVER_NAMES,
);

/// The descriptor of the stand-in provider whose id is `provider_id`, `None` for any other id: the
/// lookup a test hands a reader in place of the daemon's lookup of the real table.
pub fn stand_in_descriptor_of(provider_id: &str) -> Option<&'static ProviderDescriptor> {
    descriptor_in(STAND_IN_PROVIDERS, provider_id)
}

/// The registration of the stand-in `descriptor`, its driver built by `build`; its helper mode's
/// account legs keep no keychain item and sign out at once, and it records no services.
pub fn stand_in_registration(
    descriptor: &'static ProviderDescriptor,
    build: fn(&DriverServices) -> Arc<dyn ProviderDriver>,
) -> ProviderRegistration {
    ProviderRegistration {
        guest_steps: |_| panic!("stand-in providers have no WSL server"),
        descriptor,
        build,
        helper_mode_account_legs: stand_in_helper_mode_account_legs,
        rule_files: |_, _| Box::pin(async { Err(std::io::Error::other("no guest files")) }),
        agent_command: None,
        recorded_services: None,
    }
}

// The command an agent ran that the first stand-in's `line` runs.
fn read_stand_in_agent_command(line: &str) -> Option<String> {
    line.strip_prefix(STAND_IN_AGENT_LINE_START)
        .map(str::to_owned)
}

fn first_release_notes_address(version: &str) -> String {
    format!("https://example.test/stand-in-a/releases/{version}")
}

fn second_release_notes_address(version: &str) -> String {
    format!("https://example.test/stand-in-b/releases/{version}")
}

fn is_stand_in_server_name_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '-' | '_')
}

fn stand_in_helper_mode_account_legs(
    _services: &HelperModeServices,
) -> Arc<dyn HelperModeAccountLegs> {
    Arc::new(StandInHelperModeLegs)
}

// A stand-in's helper-mode legs: no sign-in sits in a keychain, and a sign-out has nothing to do.
struct StandInHelperModeLegs;

impl HelperModeAccountLegs for StandInHelperModeLegs {
    fn keychain_sign_in(
        &self,
        _folders: &ProviderAccountFolders,
    ) -> Result<Option<KeychainSignIn>, DriverError> {
        Ok(None)
    }

    fn sign_out_home<'call>(
        &'call self,
        _provider_account_id: ProviderAccountId,
        _folders: ProviderAccountFolders,
        progress: &'call mut ProviderSignOutProgress,
    ) -> BoxFuture<'call, Result<(), DriverError>> {
        async move {
            progress.confirmed();
            Ok(())
        }
        .boxed()
    }
}
