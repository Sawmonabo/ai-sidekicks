//! Installer scripts are the driver's own static text. Updates use argv, with a pinned release
//! passed as an environment value. An update's exit status does not tell us what will run.

use std::io;
use std::sync::Arc;

use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::install::{
    ProviderInstallProgress as Install, ProviderInstallUpdateProgress as Update,
};
use sidekicks_contracts::provider::settings::ProviderVersion;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::install_table::{ProviderCommandLookup, ProviderUpdateCommand};
use sidekicks_provider::installation::{CommandTarget, InstallOutcome, is_newer, run_installer};
use sidekicks_provider::spawn_environment::remove_environment_names;
use sidekicks_provider::wsl::GuestInstall;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::output_tail::NO_OUTPUT;
use tokio_util::sync::CancellationToken;

use super::check::Installed;
use super::refresh::MarkerReading;
use super::{Installations, Key};
use crate::daemon::login_shell_environment::refresh_provider_base_environment;

/// A scheduled check already has the build and release. A press must check the current channel.
pub(super) enum UpdateRequest {
    Manual {
        target: Option<CommandTarget>,
        version: Option<ProviderVersion>,
    },
    Automatic {
        current: Box<Installed>,
        latest: ProviderVersion,
    },
}

impl UpdateRequest {
    /// The command selected when the person pressed Update or the scheduler read the release.
    pub(super) fn target(&self) -> Option<CommandTarget> {
        match self {
            Self::Manual { target, .. } => target.clone(),
            Self::Automatic { current, .. } => Some(current.build.target.clone()),
        }
    }
}

struct Command {
    program: String,
    arguments: Vec<String>,
    shown: String,
    variables: Vec<(String, String)>,
}

impl Command {
    fn new(program: String, args: &[&str], shown: String, lookup: &ProviderCommandLookup) -> Self {
        Self {
            program,
            arguments: args.iter().map(ToString::to_string).collect(),
            shown,
            variables: lookup
                .non_interactive
                .iter()
                .map(|&(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
        }
    }

    fn installer(key: &Key, lookup: &ProviderCommandLookup) -> Self {
        let rules = if key.1.is_some() {
            PathRules::Posix
        } else {
            PathRules::NATIVE
        };
        let (shell, args) = rules.installer_shell();
        let mut command = Self::new(shell.to_owned(), args, lookup.installer.to_owned(), lookup);
        command.arguments.push(lookup.installer.to_owned());
        command
    }
}

fn text<const MAX: usize>(detail: &str) -> FreeFormText<MAX> {
    let redacted = scrub_credentials(detail);
    FreeFormText::new(
        redacted
            .chars()
            .filter(|character| *character != '\0')
            .take(MAX)
            .collect(),
    )
    .unwrap_or_else(|_| FreeFormText::new(NO_OUTPUT.into()).expect("an empty output label fits"))
}

impl Installations {
    async fn run(
        &self,
        key: &Key,
        command: &Command,
        automatic: bool,
        stop: &CancellationToken,
    ) -> io::Result<InstallOutcome> {
        if let Some(Place::Wsl(place)) = &key.1 {
            return sidekicks_provider::wsl::run_installer(
                &self.spawner,
                place,
                GuestInstall {
                    provider: key.0.clone(),
                    program: command.program.clone(),
                    arguments: command.arguments.clone(),
                    environment: command.variables.clone(),
                },
                automatic,
                stop,
            )
            .await;
        }
        let descriptor = self
            .providers
            .descriptor(&key.0)
            .map_err(io::Error::other)?;
        let mut environment = self.environment(descriptor).await?;
        for (name, value) in &command.variables {
            remove_environment_names(&mut environment, &[name], PathRules::NATIVE);
            environment.push((name.clone(), value.clone()));
        }
        run_installer(
            &self.spawner,
            &command.program,
            &command.arguments,
            &environment,
            stop,
        )
        .await
    }

    /// Checks the result through the same lookup the next session will use.
    pub(super) async fn install(
        self: &Arc<Self>,
        key: &Key,
        lookup: &ProviderCommandLookup,
        stop: &CancellationToken,
    ) -> Install {
        let provider = key.0.clone();
        let command = Command::installer(key, lookup);
        let failed = |reason: &str| Install::Failed {
            provider: provider.clone(),
            reason: text(reason),
            command: text(&command.shown),
        };
        match self.run(key, &command, false, stop).await {
            Err(error) => return failed(&error.to_string()),
            Ok(outcome) if !outcome.success => return failed(&outcome.tail),
            Ok(_) => {}
        }
        if key.1.is_none()
            && let Err(error) = refresh_provider_base_environment(
                &self.spawner,
                &self.home,
                stop,
                &self.environment,
            )
            .await
        {
            return failed(&error.to_string());
        }
        match self.check(key, true).await {
            Ok(Some(_)) => Install::Installed { provider },
            Ok(None) => {
                failed("The installer finished, but no command was found where it installs.")
            }
            Err(error) => failed(&error.to_string()),
        }
    }

    /// Compares the versions on either side of the provider’s own update command.
    pub(super) async fn update(
        self: &Arc<Self>,
        key: &Key,
        lookup: &ProviderCommandLookup,
        request: UpdateRequest,
        expected: &mut Option<CommandTarget>,
    ) -> Update {
        let provider = key.0.clone();
        let fail =
            |version: Option<ProviderVersion>, reason: &str, command: &str| Update::NotUpdated {
                provider: provider.clone(),
                version,
                is_unconfirmed: None,
                command: text(command),
                reason: text(reason),
            };
        let automatic = matches!(request, UpdateRequest::Automatic { .. });
        let (current, mut latest) = match request {
            UpdateRequest::Automatic { current, latest } => (*current, Some(latest)),
            UpdateRequest::Manual {
                version: original, ..
            } => match self.check(key, false).await {
                Ok(Some(build)) => {
                    if expected
                        .as_ref()
                        .is_some_and(|target| *target != build.build.target)
                    {
                        return Update::Cleared { provider };
                    }
                    *expected = Some(build.build.target.clone());
                    (build, None)
                }
                Ok(None) => {
                    *expected = None;
                    return fail(
                        original,
                        "Could not verify the installed command.",
                        lookup.installer,
                    );
                }
                Err(error) => return fail(original, &error.to_string(), lookup.installer),
            },
        };
        let before = current.display_version.clone();
        let update = current.build.update.entry(lookup);
        if latest.is_none() && !matches!(update.command, ProviderUpdateCommand::Shown(_)) {
            match self.marker(key, &current).await {
                Ok(MarkerReading::Available(release) | MarkerReading::Uncompared(release)) => {
                    latest = Some(release);
                }
                Ok(MarkerReading::Replaced) => {
                    return fail(
                        before,
                        "The installed command changed during the update check. Check again.",
                        lookup.installer,
                    );
                }
                Ok(MarkerReading::Current(version)) => {
                    return Update::Current { provider, version };
                }
                Err(error)
                    if matches!(
                        update.command,
                        ProviderUpdateCommand::InstallerAtRelease { .. }
                    ) =>
                {
                    return fail(before, &error.to_string(), lookup.installer);
                }
                Err(error) => {
                    tracing::warn!(
                        error = &error as &dyn std::error::Error,
                        "no marker was available for the requested update"
                    );
                }
            }
        }
        let mut command = match update.command {
            ProviderUpdateCommand::Shown(command) => {
                return Update::NeedsAdministrator {
                    provider,
                    command: text(command),
                };
            }
            ProviderUpdateCommand::OwnCommand(arguments) => {
                let path = current
                    .build
                    .target
                    .resolved_path
                    .to_string_lossy()
                    .into_owned();
                let shown = format!("{} {}", lookup.names[0], arguments.join(" "));
                Command::new(path, arguments, shown, lookup)
            }
            ProviderUpdateCommand::Program(words) => {
                let (program, arguments) = words
                    .split_first()
                    .expect("a declared update names a program");
                Command::new((*program).to_owned(), arguments, words.join(" "), lookup)
            }
            ProviderUpdateCommand::InstallerAtRelease { release_variable } => {
                let release = latest.as_ref().expect("a pinned update requires a marker");
                let mut command = Command::installer(key, lookup);
                command
                    .variables
                    .push((release_variable.to_owned(), release.as_str().to_owned()));
                command
            }
        };
        if let Some(path) = current.build.search_path {
            command.variables.push(("PATH".to_owned(), path));
        }
        {
            // An override, PATH capture or a package replacement can win while the
            // marker is outstanding. Never hold the check lock across the updater.
            let _guard = self.check_lock(key).lock_owned().await;
            match self.confirm_update_target(key, expected.as_ref()).await {
                Ok(true) => {}
                Ok(false) => return Update::Cleared { provider },
                Err(error) => return fail(before, &error.to_string(), &command.shown),
            }
            if let Some(release) = latest {
                lock(&self.attempted).insert(key.clone(), release);
            }
        }
        let tail = match self.run(key, &command, automatic, &self.stop).await {
            Ok(outcome) => outcome.tail,
            Err(error) if automatic && error.kind() == io::ErrorKind::NotConnected => {
                lock(&self.attempted).remove(key);
                return fail(before, &error.to_string(), &command.shown);
            }
            Err(error) => error.to_string(),
        };
        let checked = if automatic {
            self.check_if_running(key).await
        } else {
            self.check(key, false).await
        };
        let unconfirmed = |version, explanation: &str| Update::NotUpdated {
            provider: provider.clone(),
            version,
            is_unconfirmed: Some(Default::default()),
            command: text(&command.shown),
            reason: text(&format!("{explanation}\n{tail}")),
        };
        match checked {
            Ok(Some(after)) => {
                if current.build.target.command_path != after.build.target.command_path {
                    return Update::Cleared { provider };
                }
                *expected = Some(after.build.target.clone());
                if let Some((from, to)) = current
                    .parsed_version
                    .as_ref()
                    .zip(after.parsed_version.as_ref())
                {
                    if matches!(is_newer(from, to), Ok(true)) {
                        return Update::Updated {
                            provider,
                            from_version: from.clone(),
                            to_version: to.clone(),
                        };
                    }
                    return fail(after.display_version, &tail, &command.shown);
                }
                unconfirmed(
                    after.display_version,
                    "The command did not report comparable versions.",
                )
            }
            Ok(None) => {
                *expected = None;
                unconfirmed(before, "The installed command could not be checked again.")
            }
            Err(error) => unconfirmed(before, &error.to_string()),
        }
    }
}
