//! Saves one project switch through an isolated Claude Code stand-in. When managed settings
//! forbid the stand-in, a guarded edit changes just that name. The config is the receipt
//! because a stand-in on a closed port refuses a connection even when the write succeeds.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::ProgramStart;
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::spawn_environment::SessionEnvironment;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::output_tail::NO_OUTPUT;

use super::refuse_switch;
use crate::mcp::config::ClaudePersonConfigFiles;
use crate::mcp::config::publication::{ConfigAccess, ProjectSwitches};
use crate::mcp::machine_probe::ClaudeMcpProbeHome;
use crate::session::errors::{ClaudeSessionError, ClaudeSessionUnavailableReason};
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::process::account::ClaudeProcessAccount;
use crate::session::process::{ClaudeCodeProcess, ClaudeProcessLaunch, ClaudeProcessLifetime};
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::ClaudeControlRequest;
use crate::spawn::arguments::{CLAUDE_MCP_CONFIG_FLAG, CLAUDE_NO_MCP_SERVERS, NO_SETTING_SOURCES};
use crate::spawn::environment::compose_claude_person_config_environment;
use crate::spawn::launch::ClaudeProcessLauncher;
use crate::spawn::launch::control_only::{CLAUDE_CONTROL_ONLY_ARGUMENTS, ClaudeShortProcess};
use crate::spawn::settings::{ClaudeConfigSwitchSettings, ClaudeLaunchSettings};

/// Parent for the empty credential store made separately for each switch.
pub(crate) const CONFIG_SWITCH_CREDENTIAL_STORE_FOLDER: &str = "claude-config-switch-store";

// The address the stand-in server is declared at: the discard port on the loopback, where nothing
// answers, so no connection the switch makes reaches anything.
const STAND_IN_SERVER_ADDRESS: &str = "http://127.0.0.1:9";

/// One switch of a server in the person's own config.
pub(crate) struct ClaudeConfigSwitch<'a> {
    /// The process home of a project in a distribution.
    pub(crate) guest: Option<Arc<GuestHome>>,
    /// The server, named as Claude Code names it.
    pub(crate) server_name: &'a str,
    /// Whether it is switched on.
    pub(crate) enabled: bool,
    /// The project's folder, which the process runs in.
    pub(crate) working_folder: &'a Path,
    /// The person's config file, which the switch is read back from.
    pub(crate) person_config: &'a Path,
    /// The original settings folder and resolved project key.
    pub(crate) switches: &'a ProjectSwitches,
}

/// Changes one project switch through Claude Code or a locked edit under a managed file.
/// The read-back must show the requested setting before the change succeeds.
pub(crate) async fn write_claude_config_switch(
    sources: &ClaudeSpawnSources,
    launcher: &ClaudeProcessLauncher,
    switch: ClaudeConfigSwitch<'_>,
) -> Result<(), DriverError> {
    let guest = switch.guest.as_deref();
    let store = ReadFolder::create(
        &sources.data_folder,
        guest.map(|home| (home, &sources.spawner)),
        &[CONFIG_SWITCH_CREDENTIAL_STORE_FOLDER],
    )
    .await?;
    let environment = match &switch.guest {
        Some(guest) => compose_claude_person_config_environment(
            SessionEnvironment {
                base: &guest.environment,
                every_project_rows: &[],
                project_rows: &[],
                reserved_names: &sources.reserved_names,
                rules: sidekicks_platforms::PathRules::Posix,
            },
            store.path(),
        )
        .map_err(|error| DriverError::Internal(Box::new(error)))?,
        None => sources.person_config_environment(store.path())?,
    };
    let executable = launcher
        .resolve_session_build(
            &sources.command_search,
            &sources.home_folder,
            switch.guest.as_ref(),
            environment,
        )
        .await?;
    let person =
        ClaudePersonConfigFiles::for_process(sources, guest, Some(&executable.environment))
            .await
            .map_err(crate::lifecycle::internal)?;
    if person.person_config.as_os_str() != switch.person_config.as_os_str() {
        return Err(refuse_switch(None, None));
    }
    let access = ConfigAccess {
        sources,
        guest,
        person: &person,
    };
    let managed = launcher.has_managed_mcp_file(&executable).await?;
    let checked = access
        .switches(
            switch.working_folder,
            Some(switch.switches),
            managed.then_some((switch.server_name, switch.enabled)),
        )
        .await
        .map_err(crate::lifecycle::internal)?;
    let (exit_words, failure, switched_off) = if managed {
        (None, None, checked.disabled)
    } else {
        let token = ClaudeMcpProbeHome::Personal(store.selection())
            .checked_token(&executable.environment, guest)
            .await
            .map_err(crate::lifecycle::internal)?;
        let mut launch = compose_config_switch_launch(
            executable.guest.clone(),
            executable.start.clone(),
            executable.environment.clone(),
            sidekicks_platforms::wsl::process_path(switch.working_folder).into(),
            switch.server_name,
        );
        launch.token = Some(token);
        let short = ClaudeShortProcess::launch(launcher, launch)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        let answer = match short.initialize().await {
            Ok(_reply) => short
                .process
                .send_control_request(ClaudeControlRequest::McpToggle {
                    server_name: switch.server_name.to_owned(),
                    enabled: switch.enabled,
                })
                .await
                .map(drop),
            Err(error) => Err(error),
        };
        let exit_words = match &answer {
            Err(ClaudeSessionError::Unavailable {
                reason: ClaudeSessionUnavailableReason::ProcessExited,
                ..
            }) => read_exit_words(&short.process).await,
            _ => None,
        };
        short.close().await;
        store.verify().await?;
        let current =
            ClaudePersonConfigFiles::for_process(sources, guest, Some(&executable.environment))
                .await
                .map_err(crate::lifecycle::internal)?;
        let read = ConfigAccess {
            sources,
            guest,
            person: &current,
        }
        .switches(switch.working_folder, Some(switch.switches), None)
        .await
        .map_err(crate::lifecycle::internal)?;
        (exit_words, answer.err(), read.disabled)
    };
    store.remove().await;
    let is_off = switched_off.iter().any(|name| name == switch.server_name);
    if is_off != switch.enabled {
        return Ok(());
    }
    Err(refuse_switch(exit_words.as_deref(), failure))
}

// The error output of `process`, which exited before it answered: Claude Code's own words on why
// it could not run, `None` where it wrote none.
async fn read_exit_words(process: &ClaudeCodeProcess) -> Option<String> {
    let output_tail = match process.exited().await.ok()? {
        ProcessExit::Code(exit) => exit.output_tail,
        ProcessExit::Signal(exit) => exit.output_tail,
        ProcessExit::Silent(_) => return None,
    };
    let words = output_tail.as_str();
    (words != NO_OUTPUT).then(|| words.to_owned())
}

// The short process of one switch of `server_name`, started from `start` in `environment`, the
// person's own config environment, in `working_folder`: no setting source of the person's read,
// a settings document of every hook off and the cleanup period alone, only the stand-in of the
// server loaded, signed in nowhere.
fn compose_config_switch_launch(
    guest: Option<Arc<GuestHome>>,
    start: ProgramStart,
    environment: Vec<(String, String)>,
    working_folder: PathBuf,
    server_name: &str,
) -> ClaudeProcessLaunch {
    let stand_in = json!({
        "mcpServers": { server_name: { "type": "http", "url": STAND_IN_SERVER_ADDRESS } }
    });
    let mut arguments: Vec<String> = CLAUDE_CONTROL_ONLY_ARGUMENTS.map(str::to_owned).to_vec();
    arguments.extend(NO_SETTING_SOURCES.map(str::to_owned));
    arguments.extend([
        CLAUDE_NO_MCP_SERVERS.to_owned(),
        CLAUDE_MCP_CONFIG_FLAG.to_owned(),
        stand_in.to_string(),
    ]);
    ClaudeProcessLaunch {
        lifetime: ClaudeProcessLifetime::Short,
        guest,
        start,
        arguments,
        settings: ClaudeLaunchSettings::ConfigSwitch(ClaudeConfigSwitchSettings::new()),
        project_tool_servers: None,
        environment,
        working_folder,
        provider_session_id: mint_uuid_v7().to_string(),
        account: ClaudeProcessAccount::new(None),
        token: None,
        telemetry_target: None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use serde_json::json;
    use sidekicks_platforms::{PathRules, ProgramStart};
    use sidekicks_provider::spawn_environment::{ReservedEnvironmentNames, SessionEnvironment};

    use super::compose_config_switch_launch;
    use crate::spawn::environment::compose_claude_person_config_environment;
    use crate::spawn::settings::{CLAUDE_CLEANUP_PERIOD_DAYS, ClaudeLaunchSettings};

    #[test]
    fn the_config_switch_runs_none_of_the_persons_own_and_signs_in_nowhere() {
        let base: Vec<(String, String)> = [
            ("HOME", "/home/person"),
            ("PATH", "/usr/bin"),
            ("ANTHROPIC_API_KEY", "sk-person"),
            ("ANTHROPIC_AUTH_TOKEN", "person-token"),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .to_vec();
        let reserved_names = ReservedEnvironmentNames::of_providers(&[]);
        let environment = compose_claude_person_config_environment(
            SessionEnvironment {
                base: &base,
                every_project_rows: &[],
                project_rows: &[],
                reserved_names: &reserved_names,
                rules: PathRules::Posix,
            },
            Path::new("/data/claude-config-switch-store"),
        )
        .expect("an absolute credential store composes");
        let launch = compose_config_switch_launch(
            None,
            ProgramStart {
                program: PathBuf::from("/usr/bin/claude"),
                leading_arguments: Vec::new(),
            },
            environment,
            PathBuf::from("/work/project"),
            "claude.ai Claude Docs",
        );
        let value = |name: &str| {
            launch
                .environment
                .iter()
                .find(|(variable, _value)| variable == name)
                .map(|(_variable, value)| value.as_str())
        };
        let flag = |name: &str| {
            launch
                .arguments
                .iter()
                .position(|argument| argument == name)
                .map(|at| launch.arguments[at + 1].as_str())
        };
        // Deleting a guard lets one of the person's hooks, plugins, servers, key helper or status
        // line run, signs the process in, or points it at another config than the person's.
        // The process runs on the person's own config folder as their terminal does: a
        // `CLAUDE_CONFIG_DIR` in the daemon's own environment passes through, and the read-back
        // resolves on the same base.
        assert_eq!(value("HOME"), Some("/home/person"));
        assert_eq!(
            value("CLAUDE_SECURESTORAGE_CONFIG_DIR"),
            Some("/data/claude-config-switch-store")
        );
        assert_eq!(value("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"), Some("1"));
        assert_eq!(value("ANTHROPIC_API_KEY"), None);
        assert_eq!(value("ANTHROPIC_AUTH_TOKEN"), None);
        assert_eq!(value("OTEL_EXPORTER_OTLP_ENDPOINT"), None);
        assert_eq!(flag("--setting-sources"), Some(""));
        assert!(launch.arguments.contains(&"--strict-mcp-config".to_owned()));
        assert!(
            launch
                .arguments
                .contains(&"--no-session-persistence".to_owned())
        );
        assert_eq!(
            flag("--mcp-config"),
            Some(concat!(
                r#"{"mcpServers":{"claude.ai Claude Docs":"#,
                r#"{"type":"http","url":"http://127.0.0.1:9"}}}"#
            ))
        );
        let ClaudeLaunchSettings::ConfigSwitch(settings) = &launch.settings else {
            panic!(
                "the switch starts with its own document: {:?}",
                launch.settings
            );
        };
        assert_eq!(
            serde_json::to_value(settings).expect("the document serializes"),
            json!({"cleanupPeriodDays": CLAUDE_CLEANUP_PERIOD_DAYS, "disableAllHooks": true})
        );
        assert!(launch.project_tool_servers.is_none());
        assert!(launch.account.read().is_none() && launch.token.is_none());
    }
}
