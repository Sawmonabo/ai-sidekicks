//! One-shot plugin commands run in a scratch folder with hooks disabled. Only the provider
//! reads and writes saved answers. Sensitive values never travel in arguments or error messages.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use sidekicks_contracts::plugin::{PluginOptionValues, PluginToken};
use sidekicks_platforms::PathRules;
use sidekicks_provider::account::credential_home::is_managed_profile;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::account::resolver::credential_home_folders;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::plugin::plugin_failure;
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::spawn_environment::SessionEnvironment;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_provider::wsl::GuestHome;
use zeroize::Zeroizing;

use crate::lifecycle::{ClaudeDriver, internal};
use crate::session::distribution::Request;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::spawn::environment::{
    ClaudeAccountFolders, ClaudeProcessEnvironmentRequest, ClaudeProcessHome,
    claude_configured_places, compose_claude_process_environment, compose_claude_scratch_folder,
};
use crate::spawn::launch::control_only::ClaudeShortProcess;
use crate::spawn::launch::installed_build::resolve_claude_build;
use crate::spawn::one_shot_command::{
    ClaudeCommandInput, compose_claude_subcommand_arguments, run_claude_one_shot,
    run_claude_one_shot_reply,
};
use crate::spawn::settings::ClaudeSpawnSettings;

const REPLY_LIMIT: usize = 8 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(135);

/// A provider build resolved once for a group of commands on the same config folder.
pub(crate) struct Commands<'sources> {
    sources: &'sources ClaudeSpawnSources,
    executable: ResolvedProviderExecutable,
    scratch: PathBuf,
    /// The same login snapshot both the command and the install receipt use.
    pub(crate) folder: PathBuf,
    is_account: bool,
}

#[derive(Deserialize)]
struct PluginReply {
    outcome: String,
    message: String,
    marketplace: Option<String>,
}

/// A provider name in a positional argument must never be interpreted as an option.
pub(super) fn argument(id: &PluginToken) -> Result<&str, DriverError> {
    if id.as_str().starts_with('-') {
        return Err(plugin_failure(
            "The plugin name starts with a command option.",
        ));
    }
    Ok(id.as_str())
}

/// The terminal user's plugin folder in Linux spelling, independent of any account.
pub(crate) fn guest_plugin_folder(guest: &GuestHome) -> PathBuf {
    claude_configured_places(&guest.environment, PathRules::Posix).map_or_else(
        || {
            PathRules::Posix
                .join(&guest.user_home.to_string_lossy(), ".claude")
                .into()
        },
        |places| places.config_folder,
    )
}

impl<'sources> Commands<'sources> {
    /// Uses the selected distribution's login and executable even for unauthenticated reads.
    pub(crate) async fn in_distribution(
        sources: &'sources ClaudeSpawnSources,
        guest: Arc<GuestHome>,
    ) -> Result<Self, DriverError> {
        let folder = guest_plugin_folder(&guest);
        if guest
            .is_managed_profile(&sources.spawner, &folder)
            .await
            .map_err(internal)?
        {
            return Err(plugin_failure(
                "CLAUDE_CONFIG_DIR points to an app account.",
            ));
        }
        let scratch = Request::PluginScratch {
            config: folder.clone(),
            root: guest.scratch.clone(),
        }
        .send(&sources.spawner, &guest)
        .await?;
        let environment = compose_claude_process_environment(
            ClaudeProcessEnvironmentRequest {
                session: SessionEnvironment {
                    base: &guest.environment,
                    every_project_rows: &[],
                    project_rows: &[],
                    reserved_names: &sources.reserved_names,
                    rules: PathRules::Posix,
                },
                deny_env_vars: &[],
                home: ClaudeProcessHome::Plugins { folder: &folder },
                provider_scratch_folder: &guest.scratch,
            },
            &[],
        )
        .map_err(internal)?;
        let executable = guest
            .resolve_build(
                &sources.spawner,
                &crate::DESCRIPTOR,
                &environment,
                compose_claude_subcommand_arguments(&ClaudeSpawnSettings::export_off(), &[]),
            )
            .await?;
        Ok(Self {
            sources,
            executable,
            scratch,
            folder: guest.host_path(&folder),
            is_account: false,
        })
    }

    /// Resolves the configured build on the terminal folder or the selected account.
    pub(crate) async fn new(
        sources: &'sources ClaudeSpawnSources,
        account: Option<&RegisteredAccount>,
    ) -> Result<Self, DriverError> {
        let folder = account.map_or_else(
            || sources.plugin_folder(),
            |account| account.credential_home.path().to_path_buf(),
        );
        let folders;
        let home = if let Some(account) = account {
            folders = ClaudeAccountFolders::from(&credential_home_folders(
                Some(&crate::DESCRIPTOR),
                &account.credential_home,
            ));
            ClaudeProcessHome::Account { folders: &folders }
        } else {
            if is_managed_profile(&sources.data_folder, &folder)
                .await
                .map_err(internal)?
            {
                return Err(plugin_failure(
                    "CLAUDE_CONFIG_DIR points to an app account.",
                ));
            }
            ClaudeProcessHome::Plugins { folder: &folder }
        };
        let environment = sources.process_environment(home, &[], &[])?;
        let executable =
            resolve_claude_build(&sources.command_search, &sources.home_folder, environment)
                .await?;
        let scratch = compose_claude_scratch_folder(&sources.provider_scratch_folder, &folder);
        tokio::fs::create_dir_all(&scratch)
            .await
            .map_err(internal)?;
        Ok(Self {
            sources,
            executable,
            scratch,
            folder,
            is_account: account.is_some(),
        })
    }

    /// Starts the provider's synchronous plugin install without a turn, hooks, or tool servers.
    pub(super) async fn warm(
        &self,
        driver: &ClaudeDriver,
        account: &RegisteredAccount,
    ) -> Result<(), DriverError> {
        use crate::spawn::launch::control_only::CLAUDE_CONTROL_ONLY_ARGUMENTS;
        let arguments = CLAUDE_CONTROL_ONLY_ARGUMENTS
            .into_iter()
            .chain(["--strict-mcp-config", "--permission-mode", "dontAsk"])
            .map(str::to_owned)
            .collect();
        let process = ClaudeShortProcess::start(
            &driver.launcher,
            &self.executable,
            arguments,
            self.scratch.clone(),
            Some(account.account_id.clone()),
            None,
            None,
        )
        .await
        .map_err(internal)?;
        let reply = process.initialize().await;
        process.close().await;
        reply.map(|_| ()).map_err(internal)
    }

    // Plugin actions can start several processes. Refresh before each, without registering a
    // second account watch or taking the managed-copy lock for terminal plugin changes.
    async fn account_home(&self) -> Result<Option<&Path>, DriverError> {
        if !self.is_account {
            return Ok(None);
        }
        self.sources
            .own_setup
            .hand_over_for(&self.folder, None)
            .await
            .map_err(internal)?;
        Ok(Some(&self.folder))
    }

    async fn run(
        &self,
        arguments: &[&str],
        mutation: bool,
    ) -> Result<Zeroizing<Vec<u8>>, DriverError> {
        let (exit, output) = tokio::time::timeout(
            TIMEOUT,
            run_claude_one_shot_reply(
                &self.sources.spawner,
                &self.executable,
                arguments,
                self.account_home().await?,
                &self.scratch,
                REPLY_LIMIT,
            ),
        )
        .await
        .map_err(|_elapsed| {
            plugin_failure("Claude Code didn't finish the plugin command in time.")
        })?
        .map_err(internal)?;
        let output = Zeroizing::new(
            output.ok_or_else(|| plugin_failure("Claude Code's plugin reply was too large."))?,
        );
        if !exit.is_success() && (!mutation || output.is_empty()) {
            return Err(plugin_failure(
                exit.error_output
                    .as_deref()
                    .unwrap_or("Claude Code couldn't read the plugin."),
            ));
        }
        Ok(output)
    }

    /// Decodes only the requested fields, leaving stored option inputs and server data unread.
    pub(crate) async fn read<T: DeserializeOwned>(
        &self,
        arguments: &[&str],
    ) -> Result<T, DriverError> {
        let bytes = self.run(arguments, false).await?;
        serde_json::from_str(&decode_inbound_json(&bytes))
            .map_err(|_invalid| plugin_failure("Claude Code returned an unreadable plugin list."))
    }

    /// A marketplace may print an install command ahead of the last line. Never execute it.
    pub(crate) async fn change(&self, arguments: &[&str]) -> Result<Option<String>, DriverError> {
        let bytes = self.run(arguments, true).await?;
        let reply = decode_inbound_json(&bytes);
        let Some(last) = reply.lines().next_back() else {
            if arguments.contains(&"anthropic-plugin-directory") {
                return Ok(Some("anthropic-plugin-directory".to_owned()));
            }
            return Err(plugin_failure(
                "Claude Code didn't return the plugin result.",
            ));
        };
        let result: PluginReply = serde_json::from_str(last).map_err(|_invalid| {
            plugin_failure("Claude Code returned an unreadable plugin result.")
        })?;
        if result.outcome != "ok" {
            return Err(plugin_failure(&result.message));
        }
        Ok(result.marketplace)
    }

    /// Writes only changed answers and discards both outputs, including any echo of a value.
    pub(super) async fn configure(
        &self,
        id: &PluginToken,
        values: &PluginOptionValues,
    ) -> Result<(), DriverError> {
        let values = Zeroizing::new(serde_json::to_vec(&values).map_err(internal)?);
        let exit = tokio::time::timeout(
            TIMEOUT,
            run_claude_one_shot(
                &self.sources.spawner,
                &self.executable,
                &["plugin", "configure", argument(id)?, "--values-stdin"],
                self.account_home().await?,
                &self.scratch,
                None,
                ClaudeCommandInput::Secrets(&values),
            ),
        )
        .await
        .map_err(|_elapsed| {
            plugin_failure("Claude Code didn't finish saving the options in time.")
        })?
        .map_err(internal)?;
        if !exit.is_success() {
            return Err(plugin_failure(
                "Claude Code couldn't save the plugin options.",
            ));
        }
        Ok(())
    }
}
