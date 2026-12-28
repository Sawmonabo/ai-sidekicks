//! The driver every provider implements, the facts each one declares about itself, their registry
//! and the shared turn machinery. Each provider's driver is a crate of its own over this one, and
//! the daemon holds the table that joins them.

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use secrecy::SecretString;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::agent::provider_binding::AgentBindingSwitchBoundary;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::EnvironmentRow;
use sidekicks_contracts::mcp::server::config::{
    McpDeclaredConfigMember, McpTransport, ProviderMcpDeclaration,
};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountId, ProviderAuthMode,
};
use sidekicks_contracts::provider::driver::output_speed::{
    OutputSpeedKind, ProviderOutputSpeedLevel,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::settings::{
    ProviderCommandRoute, ProviderPlanWord, ProviderVersion,
};
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::events::SessionNotice;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::voice::VoiceKind;
use sidekicks_contracts::web_address::HttpsAddress;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::UniqueList;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::caller_process::contract::CallerProcessReader;
use sidekicks_ipc::caller_process::provider_services::ProviderServiceProcesses;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::{PathRules, Spawner, SystemFolders};
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::credential_store::os::KeychainTurn;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_workspace::git::worktree::staged_changes::StagedChangesWorktrees;

use crate::background_work::BackgroundWorkForms;
use crate::command::waiting_checks::InputWaitReader;
use crate::command_search::ProviderCommandSearch;
use crate::compaction_wait::PendingCompactionRegistry;
use crate::driver::agent_tools::{
    AgentToolInstructions, AgentToolLoading, AgentToolLongCall, AgentToolWait,
};
use crate::driver::attachments::AttachmentResolver;
use crate::driver::child_records::DaemonChildRecords;
use crate::driver::contract::ProviderDriver;
use crate::driver::contract::account::HelperModeAccountLegs;
use crate::driver::contract::error::DriverError;
use crate::driver::daemon_stop::RecordedServices;
use crate::driver::install_table::{ProviderCommand, ProviderCommandLookup};
use crate::driver::ports::DriverPorts;
use crate::driver::session_control::ProviderBuildChange;
use crate::process_registry::ProviderProcessRegistry;
use crate::run::posture::ExecutionPostureService;
use crate::runtime_binding::writer::RuntimeBindingWriter;
use crate::spawn_environment::ReservedEnvironmentNames;
use crate::tool_server_name::McpServerNameRule;

pub mod agent_run;
pub mod agent_tools;
pub mod attachments;
pub mod binding_switch;
pub mod callback_tool;
pub mod capabilities;
pub mod child_records;
pub mod command_sandbox;
pub mod context_window;
pub mod contract;
pub mod daemon_stop;
pub mod default_model;
pub mod delivery_dispatch;
pub mod diagnostics;
pub mod error_causes;
pub mod hook_pauses;
pub mod idle_sleep;
pub mod import;
pub mod install_table;
pub mod mcp_server;
pub mod message_handing;
pub mod native_helpers;
pub mod plugin;
pub mod ports;
pub mod prior_usage;
pub mod question_answers;
pub mod record_reading;
pub mod registry;
pub mod reorder_buffer;
pub mod rewind;
pub mod run_control;
pub mod saved_secret;
pub mod schema;
pub mod session_control;
pub mod session_inspector;
pub mod session_messages;
pub mod session_pack;
pub mod skill;
#[cfg(any(test, feature = "test-support"))]
pub mod stand_in_providers;
pub mod streamed_text;
pub mod task_list;
#[cfg(any(test, feature = "test-support"))]
pub mod test_registry;
pub mod unified_diff;
pub mod written_name;

// Process-local comparisons keep private evidence out of action tokens, even for
// low-entropy values. Each consumer supplies its own evidence and typed failure.
fn private_revision(
    evidence: impl serde::Serialize,
    unavailable: impl FnOnce() -> DriverError,
) -> Result<blake3::Hash, DriverError> {
    static KEY: std::sync::LazyLock<Option<[u8; 32]>> = std::sync::LazyLock::new(|| {
        let mut bytes = [0_u8; 32];
        if let Err(error) = getrandom::fill(&mut bytes) {
            tracing::debug!(
                error = &error as &(dyn Error + 'static),
                "the private revision key could not be created"
            );
            return None;
        }
        Some(bytes)
    });
    let key = KEY.as_ref().ok_or_else(unavailable)?;
    let mut hash = blake3::Hasher::new_keyed(key);
    serde_json::to_writer(&mut hash, &evidence)
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    Ok(hash.finalize())
}

/// The fixed facts a provider's driver declares about itself, the same for every installed build,
/// account, model and session; what depends on those comes from the driver's methods.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is one fact the driver declares about itself"
)]
pub struct ProviderDescriptor {
    /// Fallback programs the provider can use in its own command sandbox.
    pub command_sandbox_programs:
        &'static [sidekicks_platforms::sandbox_programs::SandboxProgram],
    /// Prepares a service's working directory inside the selected distribution.
    pub prepare_guest_folder: Option<crate::wsl::PrepareGuestFolder>,
    /// Serves a driver's own session inboxes in the distribution that owns their sockets.
    pub guest_inboxes: Option<crate::wsl::GuestInboxes>,
    /// Serves the provider's local calibration endpoint for one measurement inside a distribution.
    pub guest_calibration: Option<crate::wsl::GuestCalibration>,
    /// The provider's id: a lowercase letter, then up to 31 lowercase letters, digits or hyphens.
    pub id: &'static str,
    /// The provider's name as a person reads it.
    pub name: &'static str,
    /// The provider's own word for its settings file, as its own messages name it, which the
    /// conversation's ignored-settings line names when the provider's report names no file.
    pub settings_file_word: &'static str,
    /// Whether the native command accepts one or more `o` characters in `/goal`.
    pub allows_extended_goal_spelling: bool,
    /// Reserved spellings with no ordinary turn dispatch, even before discovery.
    pub command_routes: &'static [(&'static str, ProviderCommandRoute)],
    /// What checking limits costs a person who registers a pasted token, where it costs them.
    pub token_limits_line: Option<&'static str>,
    /// The address of the provider's official release notes for a version as its command printed
    /// it: that version's own notes where it is a canonical semantic version, else the notes' first
    /// page.
    pub release_notes_address: fn(&str) -> String,
    /// Each plan id the provider sends and the word a person reads it as.
    pub plan_words: &'static [(&'static str, &'static str)],
    /// The provider's built-in tools in its own spelling, each with its shared execution effect.
    pub built_in_tools: &'static [(&'static str, &'static str)],
    /// How the provider's command is found, installed and updated on each kind of operating
    /// system.
    pub command: ProviderCommand,
    /// The folder on each operating system the provider reads the settings an administrator
    /// manages for everyone on the computer from; `None` where its documentation names none.
    pub managed_settings_folders: SystemFolders,
    /// What one start of the provider costs in memory before this machine has measured it.
    pub memory: ProviderMemoryEstimates,
    /// The provider's reset value, also used when it explicitly declares no tier.
    pub standard_output_speed: &'static str,
    /// The canonical Fast request value when the provider defines one.
    pub fast_output_speed: Option<&'static str>,
    /// A fixed request vocabulary, where the driver knows one before reading individual models.
    pub output_speed_levels: Option<&'static [&'static str]>,
    /// Where a switch of each axis that settles in place applies on the provider: the next turn,
    /// or the end of the run in flight where the axis takes a new process.
    pub switch_boundaries: ProviderSwitchBoundaries,
    /// The variables the app sets inside every one of the provider's processes, each with its
    /// value, which its driver hands over in the settings each process starts with, so neither the
    /// person's own settings files nor their environment override them; the auto-update opt-out is
    /// among them.
    pub settings_environment: &'static [(&'static str, &'static str)],
    /// The variables the daemon sets on the provider's launch alone, their values per launch.
    pub launch_environment_names: &'static [&'static str],
    /// The variables that point the provider at one account's own folders, which only the daemon
    /// sets.
    pub credential_home_environment_names: &'static [&'static str],
    /// The variables taken off the provider's processes even when the person's shell sets them; a
    /// command the person's project runs keeps them.
    pub withheld_environment_names: &'static [&'static str],
    /// The variables a host app that runs the provider sets about its own session, which the
    /// daemon drops from the environment every process it starts is built on.
    pub host_session_environment_names: &'static [&'static str],
    /// The variables a Terminal pane's shell is given while `Simplify for a screen reader` is on.
    pub screen_reader_environment_names: &'static [&'static str],
    /// The voice kinds the provider offers, each at most once.
    pub voice_kinds: &'static [VoiceKind],
    /// The transports its tool servers are reached over, at least one, each once.
    pub mcp_transports: &'static [McpTransport],
    /// The tool-server declaration members it reads beyond the shared ones, each once.
    pub mcp_config_members: &'static [McpDeclaredConfigMember],
    /// Which tool-server names a person may write for it, and which it and the daemon keep.
    pub mcp_server_names: McpServerNameRule,
    /// The provider's name for connectors from a linked account.
    pub mcp_connector_group_name: Option<&'static str>,
    /// The product that supplies the account's connectors.
    pub mcp_connector_place_name: Option<&'static str>,
    /// Whether the daemon, rather than a provider file, holds private project servers.
    pub is_mcp_local_scope_emulated: bool,
    /// Whether the driver starts a session with the session's own set of tool servers, each
    /// switched as the person set it; where it does not, no set is composed for its sessions.
    pub takes_session_tool_servers: bool,
    /// The most characters it takes in a skill's name, where it sets a limit of its own.
    pub skill_name_max_length: Option<u64>,
    /// The prefix before a skill's name in a prompt.
    pub skill_call_sigil: &'static str,
    /// Before an agent's pack identifier in a message, empty when the provider takes its name.
    pub agent_call_prefix: &'static str,
    /// Relative folders containing saved agents, in the home and in each project.
    pub agent_roots: &'static [&'static str],
    /// The file extension of saved provider agents, without the dot.
    pub agent_file_extension: &'static str,
    /// Where the provider discovers skills and how it reads them, if it loads folders.
    pub skill_files: Option<skill::ProviderSkillFiles>,
    /// Shared tool words handled by another tool when a skill crosses providers.
    pub tool_stand_ins: &'static [(&'static str, &'static str)],
    /// Every form the provider writes a name of each kind in when it writes text; a kind with no
    /// form is one it never writes.
    pub written_name_forms: &'static [written_name::WrittenNameForm],
    /// The provider's own words for its permission machinery; a crossing seed drops a line that
    /// names one.
    pub permission_identifiers: &'static [&'static str],
    /// The forms of the provider's own command whose work would outlive the call, which no agent
    /// in a session may run, and the switch that turns them off; `None` where it has none.
    pub background_work: Option<BackgroundWork>,
    /// Whether the driver sets up the daemon's tool server so the provider asks before each call of
    /// the app's own tools itself; where it does not, the daemon raises the call's card.
    pub callback_tools_asked: bool,
    /// Reads the permission mode of an approved terminal tool call. Absent when this driver
    /// offers no terminal bridge.
    pub terminal_tool_level: Option<fn(&str) -> Option<PermissionLevel>>,
    /// How the provider loads the daemon's agent tools up front rather than behind its tool search.
    pub agent_tool_loading: AgentToolLoading,
    /// How a running conversation picks up changes on its tool servers.
    pub agent_tool_changes: agent_tools::AgentToolChanges,
    /// Where the provider takes the shared rules of the daemon's agent tools.
    pub agent_tool_instructions: AgentToolInstructions,
    /// How the provider waits on another session for a call of the daemon's agent tools.
    pub agent_tool_wait: AgentToolWait,
    /// What happens to a call of the daemon's agent tools past the provider's time limit.
    pub agent_tool_long_call: AgentToolLongCall,
    /// Whether a person can set the number of helper layers below the lead.
    pub offers_helper_depth: bool,
    /// The provider's own tool for waking itself later, in its own spelling; a provider with one is
    /// not offered the daemon's reminder tool.
    pub own_wake_up_tool: Option<&'static str>,
    /// Whether the provider's own MCP sign-in can take the browser's return at the daemon's
    /// loopback receiver; where it cannot, its own listener takes it and the daemon binds none.
    pub can_mcp_sign_in_return_to_daemon_receiver: bool,
    /// The folders, as components under an account home, the provider keeps its conversations
    /// and their files in, which hold no credential; a backup keeps them in each account home the
    /// app manages.
    pub account_home_conversation_folders: &'static [&'static [&'static str]],
    /// The folder, as components under an account home, the provider keeps its agents' memory in
    /// across every project, which each home the app manages links to the daemon's own
    /// agent-memory folder; `None` where the provider keeps no such folder in its home.
    pub account_home_memory_folder: Option<&'static [&'static str]>,
    /// The folder under the daemon's data folder of the home the provider's one switching service
    /// runs in, apart from every account home, carrying every session that follows the current
    /// account; `None` where the provider runs no such service. A backup includes its
    /// conversation folders as it would for an account home.
    pub switching_home_folder: Option<&'static str>,
    /// Other top-level folders in service storage that this driver owns and erase can remove.
    pub storage_folders: &'static [&'static str],
    /// The folder, as components under an account home, the provider keeps the account's sign-in
    /// in, apart from the configuration folder a session reads; empty where the home is both.
    pub account_home_credential_store_folder: &'static [&'static str],
    /// How the provider runs every shell command through the command wrapper's link, as one line
    /// handed over as the link's one argument; `None` where the provider starts its commands
    /// through the daemon's relay instead.
    pub shell_prefix_command: Option<ShellPrefixCommand>,
    /// The command a person types in a terminal to pick up one of the provider's sessions typed
    /// there again.
    pub terminal_resume_command: &'static str,
}

/// Where a switch of each in-place axis applies on one provider, as its driver takes the axis; a
/// provider move is not among them, since it always starts a different program.
pub struct ProviderSwitchBoundaries {
    /// The model.
    pub model_id: AgentBindingSwitchBoundary,
    /// The reasoning effort.
    pub effort: AgentBindingSwitchBoundary,
    /// The output speed.
    pub output_speed: AgentBindingSwitchBoundary,
    /// The session options.
    pub options: AgentBindingSwitchBoundary,
    /// The model's larger context window.
    pub larger_window: AgentBindingSwitchBoundary,
}

/// A provider's contract with the command wrapper's link when it prefixes every shell command it
/// runs with it: the variable it reads the link's path from, the variable it names the shell an
/// agent's line was written for in, and how a line it hands the link tells an agent's command from
/// its hooks', status line's and tool servers' starts.
pub struct ShellPrefixCommand {
    /// The variable the provider reads the link's absolute path from.
    pub variable: &'static str,
    /// The variable the provider sets, in an agent's command's environment, to the absolute path
    /// of the shell it wrote the command's line for, which runs the line.
    pub shell_variable: &'static str,
    /// The command an agent ran that `line` runs, as the line runs it; `None` for a line that is no
    /// agent's command, which the wrapper runs as it is at once.
    pub read_agent_command: fn(&str) -> Option<String>,
}

/// The forms of a provider's own command that start work outside the session that runs them:
/// work no agent of the session holds, that `Stop` and `Interrupt` never reach and that its
/// receipt never shows.
pub struct BackgroundWork {
    /// The subcommands whose work outlives the call, whatever follows them.
    pub subcommands: &'static [&'static str],
    /// The options, alone or with `=<value>`, that send a prompt to the background.
    pub flags: &'static [&'static str],
    /// The reason an agent reads when one of these commands is refused.
    pub refusal: &'static str,
    /// The variable and value that turn the provider's background work off, set on every
    /// provider's process and on the commands its conversation runs, so a nested run inherits it.
    pub off_switch: (&'static str, &'static str),
}

/// What one start of a provider costs in memory before this machine has measured it, each figure
/// the top of the range measured, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderMemoryEstimates {
    /// A new process of the provider.
    pub process_bytes: u64,
    /// One more conversation on a process of the provider already running; `None` where each
    /// conversation is a process of its own.
    pub conversation_bytes: Option<u64>,
}

/// The shared services every driver's build takes, one bundle, so adding a provider never edits the
/// daemon's start. Each field is a handle a driver reads, every one provider-neutral: a provider's
/// own folders and settings stay in its driver, and what the daemon builds after the drivers is a
/// port in `ports`.
pub struct DriverServices {
    /// The one thread every child process is spawned from.
    pub spawner: Spawner,
    /// The daemon's data folder.
    pub data_folder: PathBuf,
    /// The folder each provider keeps its homes' scratch folders in, which
    /// [`crate::scratch_folder::provider_scratch_folder`] resolves at the daemon's start.
    pub provider_scratch_folder: PathBuf,
    /// The person's home folder.
    pub home_folder: PathBuf,
    /// The read pool every driver's database read goes through.
    pub pool: Arc<DatabaseReadPool>,
    /// Binds a message's attachments to their stored copies.
    pub attachments: Arc<dyn AttachmentResolver>,
    /// Opens temporary worktrees of a folder's staged changes.
    pub staged_changes: StagedChangesWorktrees,
    /// Resolves each posture's curated credential list.
    pub execution_postures: Arc<ExecutionPostureService>,
    /// The current login environment, every provider process's base.
    pub base_environment: sidekicks_platforms::LoginEnvironment,
    /// The names every provider sets on its processes, which no environment row may set.
    pub reserved_names: Arc<ReservedEnvironmentNames>,
    /// The search a provider's command falls back to once its spawn environment's `PATH` holds
    /// none.
    pub command_search: Arc<ProviderCommandSearch>,
    /// The compactions waiting for their provider's evidence, keyed by each driver's binding.
    pub pending_compactions: PendingCompactionRegistry,
    /// Which provider process runs each session, which each driver writes at spawn and exit.
    pub processes: Arc<ProviderProcessRegistry>,
    /// The daemon's record of its own children, which every provider process a driver starts as
    /// the daemon's child is recorded in, so a start after the daemon died ends it.
    pub child_records: Arc<dyn DaemonChildRecords>,
    /// The processes serving the provider services the daemon holds a connection to, which each
    /// driver's dial holds and the daemon's caller check reads.
    pub provider_services: Arc<ProviderServiceProcesses>,
    /// Points a session's binding at the conversation a driver moved it onto.
    pub runtime_bindings: Arc<dyn RuntimeBindingWriter>,
    /// The daemon-wide bound on the shell-line bytes an ask's checks parse at once.
    pub shell_lines: Arc<ShellLineReadingBound>,
    /// Every provider's background work, which no agent's shell line may start.
    pub background_work: Arc<BackgroundWorkForms>,
    /// The program's one scheduler, whose wall-clock jobs fire at their instant across sleep.
    pub scheduler: Arc<sidekicks_std::scheduler::Scheduler>,
    /// Whether the daemon's program runs the hook mode a provider's hook command starts, so a
    /// driver composes and trusts a hook that runs this program only while it does.
    pub dispatches_hook_mode: bool,
    /// Reads where a command channel's party runs, for its admission under the provider's process.
    pub caller_processes: Arc<dyn CallerProcessReader>,
    /// Reads whether a running command waits for input.
    pub input_waits: Arc<dyn InputWaitReader>,
    /// The turn every call on the operating system's credential store takes, which a driver's
    /// calls on its provider's own keychain items take too.
    pub keychain_turn: KeychainTurn,
    /// The handles the daemon builds after the drivers, each registered by its start.
    pub ports: Arc<DriverPorts>,
}

/// What a provider's helper-mode account legs read, which the daemon program's helper modes build
/// with no daemon serving and no database pool: only what those legs read, never a driver's.
#[derive(Clone)]
pub struct HelperModeServices {
    /// The installation to use for each offline sign-out without a native command.
    pub account_distributions: HashMap<ProviderId, WslPlace>,
    /// The one thread the legs' short-lived provider processes are spawned from.
    pub spawner: Spawner,
    /// The daemon's data folder.
    pub data_folder: PathBuf,
    /// The folder each provider keeps its homes' scratch folders in, as
    /// [`DriverServices::provider_scratch_folder`].
    pub provider_scratch_folder: PathBuf,
    /// The person's home folder, below which a provider's command is searched for.
    pub home_folder: PathBuf,
    /// The search a provider's command falls back to once its environment's `PATH` holds none.
    pub command_search: Arc<ProviderCommandSearch>,
    /// The login shell's environment, every provider process's base.
    pub base_environment: sidekicks_platforms::LoginEnvironment,
    /// The names every provider sets on its processes, which no environment row may set.
    pub reserved_names: Arc<ReservedEnvironmentNames>,
}

/// Where and as whom one session's provider process runs, and the settings the daemon keeps for the
/// session, as the daemon resolves them at every spawn; a provider's own settings for the session
/// stay with its driver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSpawnContext {
    /// The attached project owning this checkout, absent for chats or detached mounts.
    pub project_id: Option<sidekicks_contracts::project::ProjectId>,
    /// The distribution's launch folders and environment when the session runs in WSL.
    pub guest: Option<Arc<crate::wsl::GuestHome>>,
    /// The session's working folder, its worktree, absolute.
    pub working_directory: PathBuf,
    /// The repository's git folder, the common one for a linked worktree; `None` outside one.
    pub git_common_folder: Option<PathBuf>,
    /// How this session's Git can register a hook for an identified agent command.
    pub git_hook: Option<sidekicks_workspace::git::process::attribution::AgentHook>,
    /// The machine's `Every project` environment rows.
    pub every_project_rows: Vec<EnvironmentRow>,
    /// The session's project's own environment rows, which win over an `Every project` row.
    pub project_rows: Vec<EnvironmentRow>,
    /// The folders of the account the process runs on.
    pub account_folders: ProviderAccountFolders,
    /// The session's own bound on the steps one turn may take; `None` where the person set none.
    pub step_bound: Option<SafeInt<1>>,
    /// The session's own advisor: `None` where it has none of its own, `Some(None)` where it is
    /// off.
    pub advisor_model: Option<Option<String>>,
    /// The session's Auto memory choice or the app default for this provider. With neither
    /// set, the provider's own settings decide.
    pub auto_memory: Option<bool>,
    /// The language selected for dictation and the provider's replies on this launch.
    pub dictation_language: Option<String>,
}

/// The folders of an account's home, which the app manages for every account, each absolute: the
/// configuration folder a session reads and the account's own credential store, kept apart from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderAccountFolders {
    /// The configuration folder.
    pub configuration_folder: PathBuf,
    /// The account's credential store.
    pub credential_store_folder: PathBuf,
    /// Directory identities recorded at creation, absent for an unverified path.
    pub identity: Option<crate::account::credential_home::CredentialHomeIdentity>,
}

/// Resolves where a session's provider process runs. The daemon registers it on
/// [`DriverPorts::spawn_contexts`].
pub trait SessionSpawnContextResolver: Send + Sync {
    /// The context `session_id` runs in on `provider_account_id`'s account. Fails when the
    /// session or its account's folders cannot be read.
    fn resolve_spawn_context(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<SessionSpawnContext, Box<dyn Error + Send + Sync>>>;

    /// An agent's spawn context in the workflow's own folder, also when the session has none.
    /// Fails if the session, project settings or account cannot be read.
    fn resolve_agent_spawn_context(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        working_folder: PathBuf,
        git_common_folder: Option<PathBuf>,
        workspace: Option<Arc<agent_run::AgentWorkspace>>,
    ) -> BoxFuture<'_, Result<SessionSpawnContext, Box<dyn Error + Send + Sync>>>;

    /// The folder `session_id`'s runs work in, absolute: its prepared root, else the folder its
    /// workspace was bound to, else its repository's checkout, so it answers before the session's
    /// first run prepares a root; `None` where the session names no folder yet. Fails when the
    /// session or its folders cannot be read.
    fn resolve_run_folder(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<Option<PathBuf>, Box<dyn Error + Send + Sync>>>;

    /// The base commit for a branch review in the run's admitted checkout. Fails if the
    /// session no longer owns that checkout or Git cannot resolve the base there.
    fn resolve_review_base(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> BoxFuture<'_, Result<GitObjectId, Box<dyn Error + Send + Sync>>>;
}

/// Reads the accounts a provider runs on: an account's folders before any session runs on it, its
/// credential generation, how it signs in and its sealed token. The daemon registers it on
/// [`DriverPorts::provider_accounts`].
pub trait ProviderAccountReader: Send + Sync {
    /// The folders of `provider_account_id`'s account, read with no session, before one exists.
    /// Fails as [`AccountFoldersError`] says.
    fn resolve_account_folders(
        &self,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<ProviderAccountFolders, AccountFoldersError>>;

    /// The account `provider_id`'s runs start on when no account is named: its current account,
    /// or why it has none. Fails when the accounts cannot be read.
    fn current_account(
        &self,
        provider_id: ProviderId,
    ) -> BoxFuture<'_, Result<CurrentProviderAccount, Box<dyn Error + Send + Sync>>>;

    /// The current credential generation of `provider_account_id`'s account, from the accounts
    /// store, which a reading of the account carries so one from before a sign-in again reads as
    /// stale. Fails with the boxed `ProviderAccountRegistryError::NotFound` when the account is not
    /// registered, and otherwise when it cannot be read.
    fn read_credential_generation(
        &self,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<CredentialGeneration, Box<dyn Error + Send + Sync>>>;

    /// How `provider_account_id`'s account signs in, as the provider last reported it; `None` where
    /// no reading was stored. A pasted token's account reads `OauthToken` and a pasted API key's
    /// `ApiKey`, and only those accounts have a credential sealed to read. Fails with the boxed
    /// `ProviderAccountRegistryError::NotFound` when the account is not registered, and otherwise
    /// when it cannot be read.
    fn read_observed_auth_mode(
        &self,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<Option<ProviderAuthMode>, Box<dyn Error + Send + Sync>>>;

    /// The token or API key sealed for `provider_account_id`'s account, which only the provider's
    /// own process is handed; `None` where the account signs in through its home instead. Fails
    /// when the keychain refuses the read.
    fn read_sealed_token(
        &self,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<Option<SecretString>, Box<dyn Error + Send + Sync>>>;
}

/// Why an account's folders could not be resolved: the account is not registered, its home is not
/// there to run in, or the accounts could not be read.
#[derive(Debug, thiserror::Error)]
pub enum AccountFoldersError {
    /// No account of that id is registered.
    #[error("the account is not registered")]
    NotFound,
    /// The account's credential home is missing or cannot be used.
    #[error("the account's credential home is unavailable")]
    CredentialHomeUnavailable,
    /// The accounts could not be read.
    #[error("the account's folders could not be read")]
    Read(#[source] Box<dyn Error + Send + Sync>),
}

/// The account a provider's runs start on when none is named, or that there is none, since a
/// provider with accounts always has one current.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CurrentProviderAccount {
    /// The provider's current account.
    Current(ProviderAccountId),
    /// No account of the provider is registered.
    NoneRegistered,
}

/// One registered provider: its descriptor, the function that builds its driver from the shared
/// services, storing its handles without I/O, the one that builds the account legs a helper mode
/// runs with no driver, and the one that ends its recorded services.
pub struct ProviderRegistration {
    /// Builds the provider's sandbox without opening a second account registry in the guest.
    pub guest_steps:
        fn(command_sandbox::GuestStepServices) -> Arc<dyn command_sandbox::StepCommands>,
    /// The provider's fixed facts.
    pub descriptor: &'static ProviderDescriptor,
    /// Builds the driver.
    pub build: fn(&DriverServices) -> Arc<dyn ProviderDriver>,
    /// Builds the account legs a helper mode runs, over a bundle with no pool; it does no I/O.
    pub helper_mode_account_legs: fn(&HelperModeServices) -> Arc<dyn HelperModeAccountLegs>,
    /// Applies provider rule file operations on the filesystem that owns them.
    pub rule_files: contract::rules::RuleFileHandler,
    /// Selects agent commands for providers that use private command files.
    pub agent_command: Option<crate::port::agent_hook::AgentCommandSelector>,
    /// The provider's recorded services, for a mode with no daemon running.
    pub recorded_services: Option<RecordedServices>,
}

/// Finds the descriptor of the provider whose id it is given, `None` for an id it does not hold:
/// what a reader of a provider's fixed facts that holds no registry is handed by its caller, built
/// over the table of providers its caller was given.
pub type ProviderDescriptorLookup =
    Arc<dyn Fn(&str) -> Option<&'static ProviderDescriptor> + Send + Sync>;

/// The bundle a helper mode builds, over the handles a driver's `services` hold, for code that
/// serves both; it clones handles and does no I/O.
pub fn helper_mode_services_over(services: &DriverServices) -> HelperModeServices {
    HelperModeServices {
        account_distributions: HashMap::new(),
        spawner: services.spawner.clone(),
        data_folder: services.data_folder.clone(),
        provider_scratch_folder: services.provider_scratch_folder.clone(),
        home_folder: services.home_folder.clone(),
        command_search: Arc::clone(&services.command_search),
        base_environment: services.base_environment.clone(),
        reserved_names: Arc::clone(&services.reserved_names),
    }
}

/// The descriptor among `providers` whose id is `provider_id`; `None` where none has it.
pub fn descriptor_in(
    providers: &[&'static ProviderDescriptor],
    provider_id: &str,
) -> Option<&'static ProviderDescriptor> {
    providers
        .iter()
        .copied()
        .find(|descriptor| descriptor.id == provider_id)
}

impl ProviderDescriptor {
    /// The provider's official notes for a particular build.
    pub fn release_notes_for(&self, version: &ProviderVersion) -> HttpsAddress<{ usize::MAX }> {
        HttpsAddress::new(&(self.release_notes_address)(version.as_str()))
            .expect("a driver's release notes are an https: address")
    }

    /// The notice posted when a session has resumed on the new build.
    pub fn update_notice(
        &self,
        session_id: SessionId,
        change: &ProviderBuildChange,
    ) -> SessionNotice {
        SessionNotice::ProviderUpdated {
            session_id,
            provider: self.provider_id(),
            from_version: change.from_version.clone(),
            to_version: change.to_version.clone(),
        }
    }

    /// Plan names for settings and account labels, in the order the provider declared them.
    pub fn plan_words(&self) -> Vec<ProviderPlanWord> {
        self.plan_words
            .iter()
            .map(|&(plan, word)| ProviderPlanWord {
                plan: FreeFormText::new(plan.to_owned()).expect("a declared plan id fits"),
                word: FreeFormText::new(word.to_owned()).expect("a declared plan name fits"),
            })
            .collect()
    }

    /// The word a person types to run the provider, its command's first name; the table's build
    /// check holds that every provider has one.
    pub fn command_word(&self) -> &'static str {
        self.first_command_name()
            .expect("the table's build check gives every provider a command name")
    }

    /// The first name the provider's command starts by, on macOS and Linux before Windows; `None`
    /// where it names none on either.
    pub const fn first_command_name(&self) -> Option<&'static str> {
        if let Some(ProviderCommandLookup {
            names: [first, ..], ..
        }) = &self.command.unix
        {
            return Some(*first);
        }
        if let Some(ProviderCommandLookup {
            names: [first, ..], ..
        }) = &self.command.windows
        {
            return Some(*first);
        }
        None
    }

    /// The variables a Terminal pane's shell is given while `Simplify for a screen reader` is on.
    pub fn screen_reader_environment_names(&self) -> &'static [&'static str] {
        self.screen_reader_environment_names
    }

    /// The variables a host app that runs the provider sets about its own session, which no
    /// process the daemon starts carries.
    pub fn host_session_environment_names(&self) -> &'static [&'static str] {
        self.host_session_environment_names
    }

    /// The transports and declaration members the provider takes for a tool server, which a
    /// submitted declaration is checked against, and whether its `local` scope is emulated.
    pub fn mcp_declaration(&self) -> ProviderMcpDeclaration {
        ProviderMcpDeclaration {
            transports: UniqueList::new(self.mcp_transports.to_vec())
                .expect("a descriptor lists at least one transport"),
            config_members: UniqueList::new(self.mcp_config_members.to_vec())
                .expect("a descriptor's members fit an unbounded list"),
            connector_group_name: self.mcp_connector_group_name.map(str::to_owned),
            connector_place_name: self.mcp_connector_place_name.map(str::to_owned),
            is_local_scope_emulated: self.is_mcp_local_scope_emulated,
        }
    }

    /// The provider's id as the wire carries it; the table's build check holds its pattern.
    pub fn provider_id(&self) -> ProviderId {
        ProviderId::new(self.id.to_owned()).expect("a table id matches the provider id pattern")
    }

    /// How the provider's command is found, installed and updated on a system that follows
    /// `rules`; `None` where the provider ships no build for that system.
    pub fn command_lookup(&self, rules: PathRules) -> Option<&ProviderCommandLookup> {
        match rules {
            PathRules::Posix => self.command.unix.as_ref(),
            PathRules::Windows => self.command.windows.as_ref(),
        }
    }

    /// The folder on the running system the provider reads its administrator-managed settings
    /// from, `None` where it names none there; the WSL server, a Linux build, answers Linux's.
    pub fn managed_settings_folder(&self) -> Option<PathBuf> {
        self.managed_settings_folders.native_path()
    }

    /// Names a level for display and identifies the provider's two speed shortcuts.
    pub fn output_speed_level(
        &self,
        id: ProviderToken,
        name: Option<ProviderToken>,
    ) -> ProviderOutputSpeedLevel {
        let kind = if id.as_str() == self.standard_output_speed {
            OutputSpeedKind::Standard
        } else if Some(id.as_str()) == self.fast_output_speed {
            OutputSpeedKind::Fast
        } else {
            OutputSpeedKind::Other
        };
        let name = name.unwrap_or_else(|| {
            let word = match kind {
                OutputSpeedKind::Standard => "Standard",
                OutputSpeedKind::Fast => "Fast",
                OutputSpeedKind::Other => return id.clone(),
            };
            ProviderToken::new(word.to_owned()).expect("a short speed label")
        });
        ProviderOutputSpeedLevel { id, name, kind }
    }

    /// The output-speed levels a capability report carries: the driver's fixed set where
    /// `output_speed` resolved on, else `None`, since an empty list would claim a settable axis
    /// with no values.
    pub fn static_output_speed_levels(&self, output_speed: bool) -> Option<Vec<ProviderToken>> {
        let levels = self.output_speed_levels.filter(|_| output_speed)?;
        Some(
            levels
                .iter()
                .map(|level| {
                    ProviderToken::new((*level).to_owned())
                        .expect("a driver's fixed output-speed level is a short, non-blank word")
                })
                .collect(),
        )
    }

    /// Every variable the app sets on the provider's processes or its Terminal pane's shells, which
    /// a person's own environment row may not name: the settings, launch, credential-home and
    /// screen-reader names. The withheld names are left out, since a person's command keeps them.
    pub fn app_set_environment_names(&self) -> impl Iterator<Item = &'static str> {
        self.settings_environment
            .iter()
            .map(|(name, _)| *name)
            .chain(self.launch_environment_names.iter().copied())
            .chain(self.credential_home_environment_names.iter().copied())
            .chain(self.screen_reader_environment_names.iter().copied())
            .chain(self.background_work.iter().map(|work| work.off_switch.0))
    }

    /// Every name the provider's command starts by, on any system.
    pub(crate) fn command_names(&self) -> impl Iterator<Item = &'static str> {
        [&self.command.unix, &self.command.windows]
            .into_iter()
            .flatten()
            .flat_map(|lookup| lookup.names.iter().copied())
    }
}

/// The current account of `provider_id`, read through `provider_accounts`. Refused
/// `provider.account.notRegistered` with no account of the provider registered; fails as no
/// reader is registered or the accounts cannot be read.
pub async fn read_current_account(
    provider_accounts: &PortRegistration<Arc<dyn ProviderAccountReader>>,
    provider_id: ProviderId,
) -> Result<ProviderAccountId, DriverError> {
    provider_accounts
        .require_port()
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .current_account(provider_id)
        .await
        .map_err(DriverError::Internal)?
        .into_required()
}

impl CurrentProviderAccount {
    /// The current account. Refuses `provider.account.notRegistered` with no account of the
    /// provider registered.
    pub fn into_required(self) -> Result<ProviderAccountId, DriverError> {
        match self {
            Self::Current(provider_account_id) => Ok(provider_account_id),
            Self::NoneRegistered => Err(DriverError::from(DomainError::new(
                "No account of the provider is registered",
                RefusalCode::ProviderAccountNotRegistered,
            ))),
        }
    }
}

impl From<AccountFoldersError> for DriverError {
    /// An account that is not registered refuses `provider.account.notFound`, a home that cannot
    /// be used `provider.account.credentialHome.unavailable`, and a failed read is the driver's
    /// own failure.
    fn from(error: AccountFoldersError) -> Self {
        match error {
            AccountFoldersError::NotFound => Self::from(DomainError::new(
                "The provider account is not registered",
                RefusalCode::ProviderAccountNotFound,
            )),
            AccountFoldersError::CredentialHomeUnavailable => Self::from(DomainError::new(
                "The provider account's credential home is unavailable",
                RefusalCode::ProviderAccountCredentialHomeUnavailable,
            )),
            AccountFoldersError::Read(cause) => Self::Internal(cause),
        }
    }
}

/// Whether two texts hold the same bytes, in a form a constant can call.
pub const fn is_same_text(left: &str, right: &str) -> bool {
    let (left, right) = (left.as_bytes(), right.as_bytes());
    if left.len() != right.len() {
        return false;
    }
    let mut i = 0;
    while i < left.len() {
        if left[i] != right[i] {
            return false;
        }
        i += 1;
    }
    true
}
