//! Claude Code's fixed facts: its command and how it is installed and updated, folders, sandbox,
//! environment, tool servers and the forms of work it is kept from starting outside a session.

use sidekicks_contracts::agent::provider_binding::AgentBindingSwitchBoundary;
use sidekicks_contracts::mcp::server::config::{McpDeclaredConfigMember, McpTransport};
use sidekicks_contracts::provider::settings::ProviderVersion;
use sidekicks_contracts::run::children::ChildStoppedState;
use sidekicks_contracts::voice::VoiceKind;
use sidekicks_platforms::{
    LinuxSystemFolder, MacosSystemFolder, PerSystem, SystemFolder, SystemFolders,
    WindowsSystemFolder,
};
use sidekicks_provider::driver::agent_tools::{
    AgentToolInstructions, AgentToolLoading, AgentToolLongCall, AgentToolWait,
};
use sidekicks_provider::driver::command_sandbox::CommandSandboxNeeds;
use sidekicks_provider::driver::install_table::{
    InstallFolder, InstallFolderBase, InstallKindUpdate, LatestVersionAddress, LatestVersionMarker,
    LatestVersionReadError, ProviderCommand, ProviderCommandLookup, ProviderInstallKind,
    ProviderUpdateCommand, read_homebrew_cask_version, read_marker_version,
};
use sidekicks_provider::driver::{
    BackgroundWork, ProviderDescriptor, ProviderMemoryEstimates, ProviderSwitchBoundaries,
};

use crate::account::credentials::{
    CONFIG_FOLDER_VARIABLE, OAUTH_TOKEN_VARIABLE, SECURE_STORAGE_FOLDER_VARIABLE,
};
use crate::command_shape::CLAUDE_SHELL_PREFIX_COMMAND;
use crate::mcp::server_name::CLAUDE_MCP_SERVER_NAMES;
use crate::release_notes::release_notes_address;
use crate::spawn::environment::{
    CLAUDE_OAUTH_TOKEN_DESCRIPTOR_VARIABLE, CLAUDE_RESUME_INTERRUPTED_TURN_KEY,
    CLAUDE_RESUME_MAX_AGE_KEY, CLAUDE_RESUME_PROMPT_KEY, CLAUDE_RESUME_SHOWS_CUT_OFF_CALLS_KEY,
};
use crate::tools::CLAUDE_BUILT_IN_TOOLS;
use crate::written_names::CLAUDE_WRITTEN_NAME_FORMS;

/// A host app's own id for the session it runs Claude Code in, which only that app sets; Claude
/// Code writes it into its registry entry, where other sessions send to it.
const CLAUDE_HOST_SESSION_ID_VARIABLE: &str = "CLAUDE_CODE_HOST_SESSION_ID";

/// The variable that sets Claude Code's effort level, which outranks every level a session sends.
pub(crate) const CLAUDE_EFFORT_LEVEL_VARIABLE: &str = "CLAUDE_CODE_EFFORT_LEVEL";

// Claude Code's release channel marker, whose answer is the release's version alone.
const CHANNEL_MARKER: LatestVersionMarker = LatestVersionMarker {
    address: LatestVersionAddress::PerChannel("https://downloads.claude.ai/claude-code-releases/"),
    read_version: read_claude_channel_version,
};

// `claude update`, which installs the newest release of the person's channel.
const CLAUDE_UPDATE: ProviderUpdateCommand = ProviderUpdateCommand::OwnCommand(&["update"]);

// How each kind of install updates on macOS and Linux. A Homebrew cask follows the channel its
// name says, and a system package the channel of its repository; a system package's upgrade needs
// an administrator, so it is shown and never run.
const CLAUDE_UNIX_KINDS: &[InstallKindUpdate] = &[
    updated_by_claude(ProviderInstallKind::Native),
    updated_by_claude(ProviderInstallKind::GlobalPackage),
    InstallKindUpdate {
        kind: ProviderInstallKind::HomebrewCask("claude-code"),
        command: ProviderUpdateCommand::Program(&["brew", "upgrade", "claude-code"]),
        marker: LatestVersionMarker {
            address: LatestVersionAddress::Fixed(
                "https://formulae.brew.sh/api/cask/claude-code.json",
            ),
            read_version: read_homebrew_cask_version,
        },
    },
    InstallKindUpdate {
        kind: ProviderInstallKind::HomebrewCask("claude-code@latest"),
        command: ProviderUpdateCommand::Program(&["brew", "upgrade", "claude-code@latest"]),
        marker: LatestVersionMarker {
            address: LatestVersionAddress::Fixed(
                "https://formulae.brew.sh/api/cask/claude-code@latest.json",
            ),
            read_version: read_homebrew_cask_version,
        },
    },
    InstallKindUpdate {
        kind: ProviderInstallKind::Dpkg,
        command: ProviderUpdateCommand::Shown("sudo apt update && sudo apt upgrade claude-code"),
        marker: CHANNEL_MARKER,
    },
    InstallKindUpdate {
        kind: ProviderInstallKind::Rpm,
        command: ProviderUpdateCommand::Shown("sudo dnf upgrade claude-code"),
        marker: CHANNEL_MARKER,
    },
    InstallKindUpdate {
        kind: ProviderInstallKind::Apk,
        command: ProviderUpdateCommand::Shown("apk update && apk upgrade claude-code"),
        marker: CHANNEL_MARKER,
    },
];

// How each kind of install updates on Windows.
const CLAUDE_WINDOWS_KINDS: &[InstallKindUpdate] = &[
    updated_by_claude(ProviderInstallKind::Native),
    updated_by_claude(ProviderInstallKind::GlobalPackage),
    InstallKindUpdate {
        kind: ProviderInstallKind::WinGet,
        command: ProviderUpdateCommand::Program(&["winget", "upgrade", "Anthropic.ClaudeCode"]),
        marker: CHANNEL_MARKER,
    },
];

/// Claude Code's fixed facts. Its plan ids read as their own words, and it reads no tool-server
/// declaration member beyond the shared ones.
pub const DESCRIPTOR: ProviderDescriptor = ProviderDescriptor {
    id: "claude",
    name: "Claude Code",
    // Its own word for its settings files together, as its error report says it (`Invalid
    // settings`).
    settings_file_word: "settings",
    release_notes_address,
    plan_words: &[],
    built_in_tools: &CLAUDE_BUILT_IN_TOOLS,
    command: ProviderCommand {
        windows: Some(ProviderCommandLookup {
            names: &["claude"],
            install_folders: &[InstallFolder {
                base: InstallFolderBase::Home,
                components: &[".local", "bin"],
            }],
            installer: "irm https://claude.ai/install.ps1 | iex",
            non_interactive: &[],
            kinds: CLAUDE_WINDOWS_KINDS,
            unknown: updated_by_claude(ProviderInstallKind::Unknown),
        }),
        unix: Some(ProviderCommandLookup {
            names: &["claude"],
            install_folders: &[
                InstallFolder {
                    base: InstallFolderBase::Home,
                    components: &[".local", "bin"],
                },
                // Claude Code's own local install.
                InstallFolder {
                    base: InstallFolderBase::Home,
                    components: &[".claude", "local"],
                },
            ],
            installer: "curl -fsSL https://claude.ai/install.sh | bash",
            non_interactive: &[],
            kinds: CLAUDE_UNIX_KINDS,
            unknown: updated_by_claude(ProviderInstallKind::Unknown),
        }),
    },
    // Where `managed-settings.json`, `managed-settings.d/` and `managed-mcp.json` sit.
    managed_settings_folders: SystemFolders {
        macos: Some(SystemFolder {
            base: MacosSystemFolder::ApplicationSupport,
            components: &["ClaudeCode"],
        }),
        linux: Some(SystemFolder {
            base: LinuxSystemFolder::Etc,
            components: &["claude-code"],
        }),
        windows: Some(SystemFolder {
            base: WindowsSystemFolder::ProgramFiles,
            components: &["ClaudeCode"],
        }),
    },
    // Seatbelt on macOS and bubblewrap on Linux; on Windows it runs commands unsandboxed.
    command_sandbox: PerSystem {
        macos: true,
        linux: true,
        windows: false,
    },
    // On Linux its sandbox runs the system's bubblewrap and socat in a user namespace; macOS
    // ships Seatbelt.
    command_sandbox_needs: PerSystem {
        macos: CommandSandboxNeeds::NOTHING,
        linux: CommandSandboxNeeds {
            programs: &["bwrap", "socat"],
            user_namespace: true,
            service_readiness: false,
        },
        windows: CommandSandboxNeeds::NOTHING,
    },
    // Each conversation is a process of its own, measured at a peak of 182 MB.
    memory: ProviderMemoryEstimates {
        process_bytes: 182_000_000,
        conversation_bytes: None,
    },
    standard_output_speed: "off",
    // Its `stop_task` ends a child for good; it refuses every later message to that child.
    stop_all_row_word: ChildStoppedState::Stopped,
    // Its declared state has a third value, which the provider enters after a rate limit and no
    // request asks for.
    output_speed_levels: Some(&["off", "on"]),
    // Claude Code takes each in its running process between turns.
    switch_boundaries: ProviderSwitchBoundaries {
        model_id: AgentBindingSwitchBoundary::TurnBoundary,
        effort: AgentBindingSwitchBoundary::TurnBoundary,
        output_speed: AgentBindingSwitchBoundary::TurnBoundary,
        options: AgentBindingSwitchBoundary::TurnBoundary,
        larger_window: AgentBindingSwitchBoundary::TurnBoundary,
    },
    // Each goes in the `env` of the process's `--settings` document.
    settings_environment: &[
        // Its two update switches, so the build recorded at start is the one that runs.
        ("DISABLE_AUTOUPDATER", "1"),
        ("DISABLE_UPDATES", "1"),
        // A tool-server call, or a helper started in the foreground, still running after 120 s
        // moves to the background.
        ("CLAUDE_AUTO_BACKGROUND_TASKS", "1"),
        // Set, the variable decides the cross-session inbox, so a remote flag cannot close it.
        ("CLAUDE_CODE_HARBOR_KITE", "1"),
        // A waiting dialog arms no deadline.
        ("CLAUDE_CODE_USER_DIALOG_TIMEOUT_MS", "0"),
        // A background command's `timeout` is honored up to Claude Code's own cap.
        ("BASH_MAX_TIMEOUT_MS", "2147483647"),
        // The question tool's two switches: options carry markdown previews, and the tool also
        // asks text and number questions under a title; unset, a process asks neither.
        ("CLAUDE_CODE_QUESTION_PREVIEW_FORMAT", "markdown"),
        ("CLAUDE_CODE_QUESTION_EXTENDED", "1"),
        // Claude Code's own helper caps are lifted: the daemon applies the person's limit itself,
        // and nothing bounds how deep helpers nest.
        (
            "CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH",
            "9223372036854775807",
        ),
        (
            "CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS",
            "9223372036854775807",
        ),
    ],
    launch_environment_names: &[],
    // The account's configuration home, its credential store, and the scratch folder the daemon
    // keeps per account home, so a session's temporary files sit where its purge finds them.
    credential_home_environment_names: &[
        CONFIG_FOLDER_VARIABLE,
        SECURE_STORAGE_FOLDER_VARIABLE,
        "CLAUDE_CODE_TMPDIR",
    ],
    withheld_environment_names: &[
        // Forces the permission mode to `default`.
        "CLAUDE_CODE_SUBPROCESS_ENV_SCRUB",
        // Ends a process that holds a pending wake-up.
        "CLAUDE_CODE_EXIT_AFTER_STOP_DELAY",
        // Hands a flagged removal to the auto-mode classifier.
        "CLAUDE_CODE_DISABLE_DANGEROUS_RM_TIMEOUT",
        // Joins the per-session memories the daemon keeps apart.
        "CLAUDE_CODE_REMOTE_MEMORY_DIR",
        CLAUDE_EFFORT_LEVEL_VARIABLE,
        // Also withheld here, so an environment row that sets it reaches no Claude Code process.
        CLAUDE_HOST_SESSION_ID_VARIABLE,
        // A shell's own sign-in token, which would beat the account's.
        OAUTH_TOKEN_VARIABLE,
        // Names the pipe a pasted token is handed on, which only the daemon's start sets.
        CLAUDE_OAUTH_TOKEN_DESCRIPTOR_VARIABLE,
        // Continue an interrupted turn, which only a resume's own process does.
        CLAUDE_RESUME_INTERRUPTED_TURN_KEY,
        CLAUDE_RESUME_SHOWS_CUT_OFF_CALLS_KEY,
        CLAUDE_RESUME_PROMPT_KEY,
        CLAUDE_RESUME_MAX_AGE_KEY,
    ],
    host_session_environment_names: &[CLAUDE_HOST_SESSION_ID_VARIABLE],
    screen_reader_environment_names: &["CLAUDE_AX_SCREEN_READER"],
    voice_kinds: &[VoiceKind::Dictation],
    mcp_transports: &[McpTransport::Stdio, McpTransport::Http, McpTransport::Sse],
    // It reads a remote entry's `oauth.scopes`.
    mcp_config_members: &[McpDeclaredConfigMember::OauthScopes],
    mcp_server_names: CLAUDE_MCP_SERVER_NAMES,
    // It keeps a project's `local` servers in its own config.
    is_mcp_local_scope_emulated: false,
    // A session process loads the person's servers as Claude Code does, and its switch is Claude
    // Code's per-project one, so no set is composed for it.
    takes_session_tool_servers: false,
    skill_name_max_length: None,
    written_name_forms: &CLAUDE_WRITTEN_NAME_FORMS,
    permission_identifiers: &[
        "ExitPlanMode",
        "plan mode",
        "permission mode",
        "auto-accept",
    ],
    callback_tools_asked: true,
    // A tool whose listing carries this `_meta` key set to `true` is sent in full, never deferred
    // behind its tool search.
    agent_tool_loading: AgentToolLoading::MarkedOnListing {
        meta_key: "anthropic/alwaysLoad",
    },
    // It reads a tool server's `instructions` from the connection's `initialize` answer.
    agent_tool_instructions: AgentToolInstructions::OnConnection,
    // A held call costs it no model pass, so a wait holds the call open.
    agent_tool_wait: AgentToolWait::Held,
    // A tool-server call still running after 120 s moves to its own background task.
    agent_tool_long_call: AgentToolLongCall::ProviderBackgrounds,
    // Its own wake-up tool, so it is not offered the daemon's reminder tool.
    own_wake_up_tool: Some("ScheduleWakeup"),
    // Its sign-in takes the daemon's receiver's address when the authorization server accepts it.
    can_mcp_sign_in_return_to_daemon_receiver: true,
    background_work: Some(BackgroundWork {
        // Background sessions and their supervisor, a restart of them, and every form that serves
        // or runs a session from elsewhere: Remote Control, a self-hosted runner, the gateway.
        subcommands: &[
            "agents",
            "daemon",
            "respawn",
            "remote-control",
            "self-hosted-runner",
            "gateway",
        ],
        // A prompt sent to the background (`--exec` runs only beside `--bg`), to Remote Control,
        // to the cloud, or taken over from it.
        flags: &[
            "--bg",
            "--background",
            "--remote-control",
            "--rc",
            "--cloud",
            "--remote",
            "--teleport",
        ],
        refusal: "`claude agents`, `claude daemon`, `claude --bg` and every other `claude` form \
                  that starts or serves work outside this session are refused inside it: their \
                  work would run outside the session's agents, outside Stop and Interrupt, and \
                  off its receipt.",
        // Turns off `claude agents`, `--bg`, `/background` and the on-demand supervisor; no
        // setting turns them back on.
        off_switch: ("CLAUDE_CODE_DISABLE_AGENT_VIEW", "1"),
    }),
    // Large pastes, shell snapshots, feedback bundles and drafts, and `/insights` reports: Claude
    // Code's own age-swept folders that hold no session's files. `debug/` is not among them: it
    // holds one log per session, which `delete_claude_side_files` deletes with its session.
    account_home_diagnostic_folders: &[
        &["paste-cache"],
        &["shell-snapshots"],
        &["feedback-bundles"],
        &["feedback", "drafts"],
        &["usage-data"],
    ],
    // Transcripts with their subagents' and tools' files, the pre-edit snapshots a checkpoint
    // restores, task lists, uploads and dev mods, each kept per conversation.
    account_home_conversation_folders: &[
        &["projects"],
        &["file-history"],
        &["tasks"],
        &["uploads"],
        &["dev-mods"],
    ],
    // Each agent's user-scope memory, which every account's agents share with the daemon's own.
    account_home_memory_folder: Some(&["agent-memory"]),
    switching_home_folder: None,
    // The sign-in's own folder, which `CLAUDE_SECURESTORAGE_CONFIG_DIR` names.
    account_home_credential_store_folder: &["store"],
    shell_prefix_command: Some(CLAUDE_SHELL_PREFIX_COMMAND),
    terminal_resume_command: "claude --resume",
};

// An install of `kind` that `claude update` keeps on the newest release of the person's channel.
const fn updated_by_claude(kind: ProviderInstallKind) -> InstallKindUpdate {
    InstallKindUpdate {
        kind,
        command: CLAUDE_UPDATE,
        marker: CHANNEL_MARKER,
    }
}

// The channel marker's answer, the version's text with any line end, as that version.
fn read_claude_channel_version(body: &[u8]) -> Result<ProviderVersion, LatestVersionReadError> {
    let text = std::str::from_utf8(body).map_err(LatestVersionReadError::NotText)?;
    read_marker_version(text.trim())
}

/// Claude Code's descriptor for its own id, `None` for any other: the lookup the driver's tests
/// hand an account registry, so a home they mint is furnished as Claude Code's.
#[cfg(test)]
pub(crate) fn find_claude_descriptor(provider_id: &str) -> Option<&'static ProviderDescriptor> {
    (provider_id == DESCRIPTOR.id).then_some(&DESCRIPTOR)
}

#[cfg(test)]
mod tests {
    use sidekicks_policy::shell_commands::ShellLineReader;
    use sidekicks_provider::background_work::{BackgroundWorkForms, refuse_background_work};
    use sidekicks_provider::driver::agent_tools::{AgentToolInstructions, AgentToolLoading};

    use super::{DESCRIPTOR, read_claude_channel_version};

    // The channel marker's answer reads as its version, with or without a line end after it.
    // Killed by a read that keeps the line end.
    #[test]
    fn channel_marker_answer_reads_as_its_version() {
        for body in [&b"2.1.316"[..], &b"2.1.316\n"[..]] {
            let version = read_claude_channel_version(body).expect("the marker's answer reads");
            assert_eq!(version.as_str(), "2.1.316");
        }
    }

    // Claude Code's own background-work forms, by a subcommand, by a flag and by a line a shell
    // string hands on, are refused in its own words. Killed by `daemon`, `agents` or `--bg`
    // dropped from its forms.
    #[test]
    fn claude_codes_background_work_is_refused_in_its_own_words() {
        let forms = BackgroundWorkForms::of_providers(&[&DESCRIPTOR]);
        let refusal = DESCRIPTOR
            .background_work
            .as_ref()
            .map(|work| work.refusal)
            .expect("Claude Code declares background work");
        let mut reader = ShellLineReader::new(4096);
        for line in [
            "claude daemon",
            "claude agents",
            "claude --bg x",
            "sh -c 'claude --bg x'",
        ] {
            let reading = reader.read(line);
            assert_eq!(
                refuse_background_work(&forms, &mut reader, &reading),
                Some(refusal),
                "{line}"
            );
        }
    }

    // Claude Code loads a tool up front by the `_meta` mark the daemon's tool server sets on its
    // listing, takes the tools' shared rules on connection, and keeps a wake-up tool of its own, so
    // the server's listing leaves out its reminder tool.
    #[test]
    fn claude_code_loads_the_agent_tools_by_their_mark_and_takes_their_rules_on_connection() {
        assert_eq!(
            DESCRIPTOR.agent_tool_loading,
            AgentToolLoading::MarkedOnListing {
                meta_key: "anthropic/alwaysLoad",
            }
        );
        assert_eq!(
            DESCRIPTOR.agent_tool_instructions,
            AgentToolInstructions::OnConnection
        );
        assert!(DESCRIPTOR.own_wake_up_tool.is_some());
    }
}
