//! Only Claude Code writes its plugin settings. Each place reports its own command's result.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::declaration::{
    ProviderActionPlace, ProviderActionProgress, ProviderDeclarationId, ProviderDeclarationText,
};
use sidekicks_contracts::provider::settings::ProviderPlaceReading;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::{LeftoverSweep, PathRules, replace_file_atomically, wsl};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::settings::ProviderAction;
use sidekicks_provider::driver::plugin::plugin_failure;
use sidekicks_provider::installation::same_place;
use sidekicks_provider::service_log::provider_home_key;
use sidekicks_provider::wsl::{GuestTarget, prepare_home};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::DESCRIPTOR;
use crate::lifecycle::{ClaudeDriver, internal};
use crate::plugins::command::Commands;
use crate::plugins::inventory::{Entry, Marketplace};
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::settings_rows::{printed_text, row_id_of};

const MARKETPLACE: &str = "ai-sidekicks";
const PLUGIN: &str = "sidekicks";

/// The jobs and confirmed settings of the terminal installations, never the app's accounts.
#[derive(Default)]
pub(crate) struct TerminalPlugin {
    places: Arc<Mutex<HashMap<Option<Place>, Status>>>,
    tasks: TaskTracker,
    shutdown: CancellationToken,
}

#[derive(Default)]
struct Status {
    installed: bool,
    running: Option<(bool, CancellationToken)>,
    failure: Option<(bool, ProviderDeclarationText)>,
    revision: u64,
}

impl TerminalPlugin {
    /// Lists only places still on the machine, in the order of the provider's command rows.
    pub(crate) fn places(&self, readings: &[ProviderPlaceReading]) -> Vec<ProviderActionPlace> {
        let mut places = lock(&self.places);
        places.retain(|key, status| {
            status.running.is_some()
                || readings
                    .iter()
                    .any(|reading| same_place(reading.place.as_ref(), key.as_ref()))
        });
        readings
            .iter()
            .map(|reading| {
                let key = reading
                    .place
                    .clone()
                    .filter(|place| matches!(place, Place::Wsl(_)));
                let status = places.entry(key).or_default();
                let progress = if let Some((enabled, stop)) = &status.running {
                    ProviderActionProgress::Running {
                        is_doing: *enabled,
                        can_stop: !stop.is_cancelled(),
                    }
                } else if let Some((enabled, reason)) = &status.failure {
                    ProviderActionProgress::Failed {
                        is_doing: *enabled,
                        reason: reason.clone(),
                    }
                } else {
                    ProviderActionProgress::Settled {}
                };
                ProviderActionPlace {
                    place: reading.place.clone(),
                    is_done: status.installed,
                    progress,
                }
            })
            .collect()
    }

    /// Refreshes a checked place only if no switch was pressed during the read.
    pub(crate) async fn refresh(
        &self,
        sources: &ClaudeSpawnSources,
        place: Option<Place>,
        command: Option<String>,
    ) -> Result<(), DriverError> {
        // An untouched installation has never published the bridge. Checking the provider
        // alone should not launch plugin commands for every distribution.
        if !tokio::fs::try_exists(marketplace_root(sources))
            .await
            .map_err(internal)?
        {
            return Ok(());
        }
        let revision = {
            let mut places = lock(&self.places);
            let status = places.entry(place.clone()).or_default();
            if status.running.is_some() {
                return Ok(());
            }
            status.revision
        };
        let refresh = async {
            let target = Target::resolve(
                sources,
                place.as_ref(),
                command,
                wsl::LaunchPolicy::RunningOnly,
            )
            .await?;
            let installed = target.read().await?.enabled == Some(true);
            if installed {
                target.publish().await?;
            }
            Ok::<_, DriverError>(installed)
        };
        let installed = tokio::time::timeout(std::time::Duration::from_secs(10), refresh)
            .await
            .map_err(|_elapsed| {
                plugin_failure("Claude Code didn't return the plugin list in time.")
            })??;
        if let Some(status) = lock(&self.places).get_mut(&place)
            && revision == status.revision
        {
            status.installed = installed;
            if status
                .failure
                .as_ref()
                .is_some_and(|(enabled, _)| *enabled == installed)
            {
                status.failure = None;
            }
        }
        Ok(())
    }

    /// Drops every pending command before the provider's services are released.
    pub(crate) async fn shutdown(&self) {
        self.shutdown.cancel();
        self.tasks.close();
        self.tasks.wait().await;
    }
}

impl ProviderAction for ClaudeDriver {
    fn row_id(&self) -> ProviderDeclarationId {
        row_id_of("terminalPlugin")
    }

    fn update(
        &self,
        place: Option<Place>,
        enabled: Option<bool>,
        changes: watch::Sender<()>,
    ) -> Result<(), DriverError> {
        let plugin = &self.terminal_plugin;
        let stop = CancellationToken::new();
        let places = Arc::clone(&plugin.places);
        let enabled = {
            let mut places = lock(&places);
            let status = places.entry(place.clone()).or_default();
            let Some(enabled) = enabled else {
                let (_, running) = status.running.as_ref().ok_or_else(|| {
                    DomainError::new(
                        "The plugin command has finished.",
                        RefusalCode::ProviderRowNotRunning,
                    )
                })?;
                running.cancel();
                changes.send_replace(());
                return Ok(());
            };
            if status.running.is_some() {
                return Ok(());
            }
            status.revision += 1;
            status.failure = None;
            status.running = Some((enabled, stop.clone()));
            enabled
        };
        changes.send_replace(());
        let sources = Arc::clone(&self.sources);
        let accounts = Arc::clone(&self.account_legs);
        let shutdown = plugin.shutdown.clone();
        plugin.tasks.spawn(async move {
            let prepare = async {
                let command = sources
                    .command_search
                    .override_for(&DESCRIPTOR.provider_id(), place.as_ref())
                    .await?;
                let target = Target::resolve(
                    &sources,
                    place.as_ref(),
                    command,
                    wsl::LaunchPolicy::AllowBoot,
                )
                .await?;
                let hold = if place.is_none() {
                    Some(accounts.own_setup.hold_changes().await)
                } else {
                    None
                };
                let before = target.read().await?;
                Ok::<_, DriverError>((target, hold, before))
            };
            let apply = async {
                let (target, _hold, before) = tokio::select! {
                    biased;
                    () = stop.cancelled() => return Ok(None),
                    result = prepare => result?,
                };
                target.apply(before, enabled, &stop).await.map(Some)
            };
            let result = tokio::select! {
                biased;
                () = shutdown.cancelled() => return,
                result = apply => result,
            };
            let mut places = lock(&places);
            let status = places.entry(place).or_default();
            status.running = None;
            match result {
                Ok(Some(installed)) => status.installed = installed,
                Err(error) => status.failure = Some((enabled, reason(&error))),
                Ok(None) => {}
            }
            changes.send_replace(());
        });
        Ok(())
    }
}

fn reason(error: &DriverError) -> ProviderDeclarationText {
    if let DriverError::Refused(refusal) = error
        && let Some(reason) = refusal
            .detail
            .as_ref()
            .and_then(|detail| detail.get("providerFailureDetail"))
            .and_then(serde_json::Value::as_str)
            .and_then(printed_text)
    {
        return reason;
    }
    printed_text("Claude Code couldn't complete the plugin command.").expect("short text")
}

struct Target<'a> {
    commands: Commands<'a>,
    folder: PathBuf,
    command_path: PathBuf,
    guest_terminal: Option<GuestTerminal>,
    receipt: PathBuf,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct GuestTerminal {
    run_folder: String,
    program: String,
}

// The pre-install state is sufficient to undo just our change. A disabled plugin or an
// existing marketplace belongs to the person and is never removed.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Reading {
    marketplace: bool,
    enabled: Option<bool>,
    #[serde(skip)]
    shared: bool,
}

fn marketplace_root(sources: &ClaudeSpawnSources) -> PathBuf {
    sources.data_folder.join("terminal-plugins").join("claude")
}

impl<'a> Target<'a> {
    async fn resolve(
        sources: &'a ClaudeSpawnSources,
        place: Option<&Place>,
        command: Option<String>,
        policy: wsl::LaunchPolicy,
    ) -> Result<Self, DriverError> {
        let mut folder = marketplace_root(sources);
        let mut guest_terminal = None;
        let (commands, command_path) = if let Some(Place::Wsl(place)) = place {
            let target = match policy {
                wsl::LaunchPolicy::RunningOnly => GuestTarget::Running(place),
                wsl::LaunchPolicy::AllowBoot => GuestTarget::Current(place),
            };
            let mut guest = prepare_home(&sources.spawner, target, &DESCRIPTOR, None)
                .await
                .map_err(internal)?;
            guest.command = command;
            if let Some(run_folder) = wsl::guest_run_folder(&guest.data) {
                // A standalone Linux CLI may already own the command on the login PATH.
                let program = guest.daemon_program.with_file_name("sidekicks");
                guest_terminal = Some(GuestTerminal {
                    run_folder,
                    program: PathRules::NATIVE.posix_form(&program),
                });
                folder = folder
                    .join("distributions")
                    .join(provider_home_key(&guest.host_path(&guest.data)));
            }
            let path = guest
                .mounted_path(&sources.data_folder, &folder)
                .map_err(internal)?;
            (
                Commands::in_distribution(sources, Arc::new(guest)).await?,
                path,
            )
        } else {
            (Commands::terminal(sources, policy).await?, folder.clone())
        };
        let receipt = sources
            .data_folder
            .join("terminal-plugins")
            .join("receipts")
            .join(provider_home_key(&commands.folder));
        Ok(Self {
            commands,
            folder,
            command_path,
            guest_terminal,
            receipt,
        })
    }

    async fn publish(&self) -> Result<(), DriverError> {
        let folder = self.folder.clone();
        let guest_terminal = self.guest_terminal.clone();
        tokio::task::spawn_blocking(move || publish(&folder, guest_terminal.as_ref()))
            .await
            .map_err(internal)?
    }

    async fn read(&self) -> Result<Reading, DriverError> {
        let markets: Vec<Marketplace> = self
            .commands
            .read(&["plugin", "marketplace", "list", "--json"])
            .await?;
        let marketplace = markets.iter().find(|market| market.name == MARKETPLACE);
        if let Some(market) = marketplace
            && (market.source != "directory" || market.path.as_ref() != Some(&self.command_path))
        {
            return Err(plugin_failure(
                "A marketplace named ai-sidekicks uses another folder.",
            ));
        }
        let plugins: Vec<Entry> = self.commands.read(&["plugin", "list", "--json"]).await?;
        let id = format!("{PLUGIN}@{MARKETPLACE}");
        let plugin = plugins
            .iter()
            .find(|entry| entry.id == id && entry.scope.as_deref() == Some("user"));
        if marketplace.is_none() && plugin.is_some() {
            return Err(plugin_failure(
                "Claude Code couldn't find the plugin's marketplace.",
            ));
        }
        Ok(Reading {
            marketplace: marketplace.is_some(),
            enabled: plugin.map(|entry| entry.enabled),
            shared: plugins.iter().any(|entry| {
                entry
                    .id
                    .rsplit_once('@')
                    .is_some_and(|(_, market)| market == MARKETPLACE)
                    && (entry.id != id || entry.scope.as_deref() != Some("user"))
            }),
        })
    }

    async fn apply(
        &self,
        before: Reading,
        enabled: bool,
        stop: &CancellationToken,
    ) -> Result<bool, DriverError> {
        if enabled {
            self.publish().await?;
        }
        if enabled == (before.enabled == Some(true)) {
            return Ok(enabled);
        }
        let wanted = if enabled {
            let receipt = self.receipt.clone();
            tokio::task::spawn_blocking(move || {
                write_asset(&receipt, &serde_json::to_vec(&before).map_err(internal)?)
            })
            .await
            .map_err(internal)??;
            Reading {
                marketplace: true,
                enabled: Some(true),
                shared: before.shared,
            }
        } else {
            let bytes = tokio::fs::read(&self.receipt).await.map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    plugin_failure(
                        "This plugin was installed outside Sidekicks. Remove it in Claude Code.",
                    )
                } else {
                    internal(error)
                }
            })?;
            serde_json::from_slice(&bytes).map_err(internal)?
        };
        let result = tokio::select! {
            biased;
            () = stop.cancelled() => None,
            result = self.change(before, wanted) => Some(result),
        };
        let committed = matches!(result, Some(Ok(())));
        if !committed && let Err(rollback) = self.restore(before).await {
            let Some(Err(command)) = result else {
                return Err(rollback);
            };
            return Err(plugin_failure(&format!(
                "{} Couldn't restore the previous settings. {}",
                reason(&command).as_str(),
                reason(&rollback).as_str(),
            )));
        }
        if enabled != committed {
            tokio::fs::remove_file(&self.receipt)
                .await
                .map_err(internal)?;
        }
        if let Some(result) = result {
            result?;
        }
        Ok(if committed { enabled } else { !enabled })
    }

    // A command can have changed settings before its pipe closed. Read back before
    // compensating so stopping the first command cannot remove a pre-existing entry.
    async fn restore(&self, before: Reading) -> Result<(), DriverError> {
        let now = self.read().await?;
        if now != before {
            self.change(now, before).await?;
        }
        Ok(())
    }

    async fn change(&self, before: Reading, mut wanted: Reading) -> Result<(), DriverError> {
        // Another installation may have started using the marketplace since we added it.
        wanted.shared = before.shared;
        wanted.marketplace |= before.shared;
        if !before.marketplace && wanted.marketplace {
            self.commands
                .change(&[
                    "plugin",
                    "marketplace",
                    "add",
                    &self.command_path.to_string_lossy(),
                    "--scope",
                    "user",
                    "--json",
                ])
                .await?;
        }
        if before.enabled != wanted.enabled {
            let id = format!("{PLUGIN}@{MARKETPLACE}");
            let action = match (before.enabled, wanted.enabled) {
                (_, None) => "uninstall",
                (None, Some(_)) => "install",
                (_, Some(true)) => "enable",
                (_, Some(false)) => "disable",
            };
            self.commands
                .change(&["plugin", action, &id, "--scope", "user", "--json"])
                .await?;
        }
        if before.marketplace && !wanted.marketplace {
            // Without the scope Claude Code removes the marketplace from every settings file.
            self.commands
                .change(&[
                    "plugin",
                    "marketplace",
                    "remove",
                    MARKETPLACE,
                    "--scope",
                    "user",
                    "--json",
                ])
                .await?;
        }
        if self.read().await? != wanted {
            return Err(plugin_failure(
                "Claude Code didn't confirm the plugin change.",
            ));
        }
        Ok(())
    }
}

fn write_asset(path: &Path, body: &[u8]) -> Result<(), DriverError> {
    match std::fs::read(path) {
        Ok(previous) if previous == body => return Ok(()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(internal(error)),
    }
    std::fs::create_dir_all(path.parent().expect("an asset has a parent")).map_err(internal)?;
    replace_file_atomically(path, body, 0o600, LeftoverSweep::Unswept).map_err(internal)
}

// The provider reads a local marketplace in place. Publish the entry last and keep its path
// stable across daemon versions, including when the CLI runs before the first desktop launch.
fn publish(folder: &Path, guest_terminal: Option<&GuestTerminal>) -> Result<(), DriverError> {
    let root = folder.join(PLUGIN);
    let mut registration = include_str!("../terminal/register.tsx").to_owned();
    if let Some(guest) = guest_terminal {
        registration.push_str("\nObject.assign(terminal, ");
        registration.push_str(&serde_json::to_string(guest).map_err(internal)?);
        registration.push_str(");\n");
    }
    write_asset(&root.join("hooks/register.tsx"), registration.as_bytes())?;
    write_asset(
        &root.join("hooks/hooks.json"),
        br#"{"modules":["./register.tsx"]}"#,
    )?;
    let plugin = json!({
        "name": PLUGIN, "version": env!("CARGO_PKG_VERSION"),
        "description": "See Sidekicks sessions from terminal Claude Code.",
    });
    write_asset(
        &root.join(".claude-plugin/plugin.json"),
        plugin.to_string().as_bytes(),
    )?;
    let marketplace = json!({
        "name": MARKETPLACE, "owner": {"name": "AI Sidekicks"},
        "plugins": [{"name": PLUGIN, "source": format!("./{PLUGIN}")}],
    });
    write_asset(
        &folder.join(".claude-plugin/marketplace.json"),
        marketplace.to_string().as_bytes(),
    )
}
