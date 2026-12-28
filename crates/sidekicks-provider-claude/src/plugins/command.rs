//! One-shot plugin commands run in a scratch folder with hooks disabled. Only the provider
//! reads and writes saved answers. Sensitive values never travel in arguments or error messages.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use sidekicks_contracts::plugin::{PluginOptionValues, PluginToken};
use sidekicks_platforms::PathRules;
use sidekicks_platforms::wsl::LaunchPolicy;
use sidekicks_provider::account::credential_home::is_managed_profile;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::account::resolver::credential_home_folders;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::plugin::{PluginTarget, plugin_failure, plugin_revision};
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::installation::UpdateSource;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_provider::wsl::{GuestHome, GuestTarget, account_guest};
use zeroize::Zeroizing;

use super::inventory::{self, FileReading, FileSelection};
use crate::account::credentials::SECURE_STORAGE_FOLDER_VARIABLE;
use crate::lifecycle::{ClaudeDriver, internal};
use crate::session::distribution::Request;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::process::ClaudeProcessOutput;
use crate::session::transport::control::ClaudePermissionMode;
use crate::spawn::environment::{
    ClaudeAccountFolders, ClaudeProcessHome, claude_profile_places, compose_claude_scratch_folder,
};
use crate::spawn::launch::control_only::ClaudeShortProcess;
use crate::spawn::launch::installed_build::{resolve_claude_build, resolve_guest_build};
use crate::spawn::one_shot_command::{
    ClaudeCommandInput, run_claude_one_shot, run_claude_one_shot_reply,
};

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

/// Account settings must follow even if no plugin command is needed. Only resolve
/// a provider build when an install, update, removal or option edit is outstanding.
pub(super) struct AccountCopy {
    pub(super) folder: PathBuf,
    guest: Option<Arc<GuestHome>>,
    environment: Vec<(String, String)>,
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
    claude_profile_places(&guest.environment, PathRules::Posix, &guest.user_home).config_folder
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
        let environment = sources
            .read_environment(Some(&guest), ClaudeProcessHome::Plugins { folder: &folder })?;
        let executable = resolve_guest_build(&sources.spawner, &guest, &environment).await?;
        Ok(Self {
            sources,
            executable,
            scratch,
            folder: guest.host_path(&folder),
            is_account: false,
        })
    }

    /// Bind a personal command to the resolved login, build and plugin settings.
    pub(super) async fn target(&self) -> Result<PluginTarget, DriverError> {
        let guest = self.executable.guest.as_deref();
        let terminal = plugin_revision((
            &self.folder,
            guest.map(|home| (&home.place, &home.user_home, &home.data)),
            &self.executable.resolved_executable_path,
            super::accounts::revision(self.sources, guest, Some(&self.folder)).await?,
        ))?;
        Ok(PluginTarget {
            terminal,
            account: None,
        })
    }

    /// Inspect only the files on the same disk as the command that listed them.
    pub(super) async fn read_files(
        &self,
        entries: Vec<FileSelection>,
    ) -> Result<Vec<FileReading>, DriverError> {
        if let Some(guest) = self.executable.guest.as_deref() {
            return Request::PluginFiles {
                config: guest_plugin_folder(guest),
                entries,
            }
            .send(&self.sources.spawner, guest)
            .await;
        }
        inventory::read_local(self.folder.clone(), entries).await
    }

    /// A browser command must stay on the installation selected for this read.
    pub(super) async fn browser(
        sources: &'sources ClaudeSpawnSources,
        guest: Option<&Arc<GuestHome>>,
    ) -> Result<Self, DriverError> {
        match guest {
            Some(guest) => Self::in_distribution(sources, Arc::clone(guest)).await,
            None => Self::terminal(sources, LaunchPolicy::RunningOnly).await,
        }
    }

    /// Refresh the same managed copy a session uses. A distribution follows its own
    /// terminal and only updates accounts already registered there.
    pub(super) async fn prepare_account(
        driver: &'sources ClaudeDriver,
        account: &RegisteredAccount,
        selected: Option<&GuestHome>,
    ) -> Result<Option<AccountCopy>, DriverError> {
        let sources = &driver.sources;
        if !tokio::fs::try_exists(account.credential_home.path())
            .await
            .map_err(internal)?
        {
            return Ok(None);
        }
        if let Some(selected) = selected {
            if !account.distribution_homes.contains(&selected.place) {
                return Ok(None);
            }
            let guest = account_guest(
                &sources.spawner,
                &sources.command_search,
                &crate::DESCRIPTOR,
                GuestTarget::Selected(selected),
                Some((
                    &account.account_id,
                    &sources.ports.provider_account_registry,
                )),
            )
            .await?;
            if !guest.shares_storage(selected)
                || guest_plugin_folder(&guest) != guest_plugin_folder(selected)
            {
                return Err(plugin_failure(
                    "The Claude Code folder changed. Refresh the catalog.",
                ));
            }
            let owner = guest
                .account
                .as_ref()
                .ok_or_else(|| plugin_failure("The Claude Code account is unavailable."))?;
            let folder = guest.host_path(&owner.local);
            let environment = sources
                .account_read_environment(&account.account_id, Some(&guest))
                .await?;
            crate::spawn::own_setup::distribution::hand_over(
                &sources.spawner,
                &guest,
                &environment,
                Some(account.account_id.clone()),
            )
            .await?
            .ok_or_else(|| plugin_failure("Claude Code couldn't refresh this account."))?;
            return Ok(Some(AccountCopy {
                folder,
                guest: Some(guest),
                environment,
            }));
        }
        sources
            .own_setup
            .hand_over(account)
            .await
            .map_err(internal)?;
        let folder = account.credential_home.path().to_path_buf();
        let folders = ClaudeAccountFolders::from(&credential_home_folders(
            Some(&crate::DESCRIPTOR),
            &account.credential_home,
        ));
        let home = ClaudeProcessHome::Account { folders: &folders };
        let environment = sources.process_environment(home, &[], &[])?;
        Ok(Some(AccountCopy {
            folder,
            guest: None,
            environment,
        }))
    }

    pub(super) async fn account(
        driver: &'sources ClaudeDriver,
        copy: AccountCopy,
    ) -> Result<Self, DriverError> {
        let sources = &driver.sources;
        let AccountCopy {
            folder,
            guest,
            environment,
        } = copy;
        let Some(guest) = guest else {
            return Self::native(sources, folder, environment, true).await;
        };
        let scratch = driver.launcher.control_folder_for(Some(&guest)).await?;
        let executable = resolve_guest_build(&sources.spawner, &guest, &environment).await?;
        Ok(Self {
            sources,
            executable,
            scratch,
            folder,
            is_account: true,
        })
    }

    /// Bind the terminal command to its actual personal profile. A refresh must
    /// never reach a distribution through a Windows folder or store alias.
    pub(crate) async fn terminal(
        sources: &'sources ClaudeSpawnSources,
        policy: LaunchPolicy,
    ) -> Result<Self, DriverError> {
        let folder = sources.plugin_folder();
        let home = ClaudeProcessHome::Plugins { folder: &folder };
        let environment = sources.process_environment(home, &[], &[])?;
        let data = &sources.data_folder;
        let managed = match policy {
            LaunchPolicy::AllowBoot => is_managed_profile(data, &folder).await,
            LaunchPolicy::RunningOnly => {
                if let Some(store) = PathRules::NATIVE
                    .environment_value(&environment, SECURE_STORAGE_FOLDER_VARIABLE)
                    .map(Path::new)
                    && store != folder.as_path()
                    && UpdateSource::is_managed_native_profile(data, store)
                        .await
                        .map_err(internal)?
                {
                    return Err(plugin_failure(
                        "Claude Code's credential store points to an app account.",
                    ));
                }
                UpdateSource::is_managed_native_profile(data, &folder).await
            }
        };
        if managed.map_err(internal)? {
            return Err(plugin_failure(
                "CLAUDE_CONFIG_DIR points to an app account.",
            ));
        }
        Self::native(sources, folder, environment, false).await
    }

    async fn native(
        sources: &'sources ClaudeSpawnSources,
        folder: PathBuf,
        environment: Vec<(String, String)>,
        is_account: bool,
    ) -> Result<Self, DriverError> {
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
            is_account,
        })
    }

    /// Starts the provider's synchronous plugin install without a turn, personal hooks or tools.
    pub(super) async fn warm(
        &self,
        driver: &ClaudeDriver,
        account: &RegisteredAccount,
    ) -> Result<(), DriverError> {
        let launch = ClaudeShortProcess::compose_launch(
            &self.executable,
            driver
                .launcher
                .compose_isolated_read_arguments(&self.executable, None)
                .await?,
            self.scratch.clone(),
            Some(account.account_id.clone()),
            None,
            None,
            ClaudePermissionMode::DontAsk,
        );
        let process = ClaudeShortProcess::open(
            &driver.launcher,
            launch,
            ClaudeProcessOutput::ControlReplies,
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
        if self.executable.guest.is_some() {
            // The one-shot guest launch refreshes its own managed copy before each command.
            return Ok(Some(&self.folder));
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
                ClaudeCommandInput::KeepErrors,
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
