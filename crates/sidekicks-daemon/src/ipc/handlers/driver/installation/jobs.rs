//! Installer scripts are the driver's own static text. Updates use argv, with a pinned release
//! passed as an environment value. An update's exit status does not tell us what will run.

use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::install::{
    ProviderInstallProgress as Install, ProviderInstallUpdateProgress as Update,
};
use sidekicks_contracts::provider::settings::ProviderVersion;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::install_table::{ProviderCommandLookup, ProviderUpdateCommand};
use sidekicks_provider::installation::{InstallOutcome, run_installer};
use sidekicks_provider::spawn_environment::remove_environment_names;
use std::io;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use super::{Installations, Key};
use crate::daemon::login_shell_environment::refresh_provider_base_environment;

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
    .unwrap_or_else(|_| {
        FreeFormText::new("(no output)".into()).expect("an empty output label fits")
    })
}

impl Installations {
    async fn run(
        &self,
        key: &Key,
        command: &Command,
        stop: &CancellationToken,
    ) -> io::Result<InstallOutcome> {
        if let Some(Place::Wsl(place)) = &key.1 {
            return sidekicks_provider::wsl::run_installer(
                &self.spawner,
                place,
                &key.0,
                &command.program,
                &command.arguments,
                &command.variables,
                stop,
            )
            .await;
        }
        let descriptor = self
            .providers
            .descriptor(&key.0)
            .map_err(io::Error::other)?;
        let mut environment = self.environment(descriptor);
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
        match self.run(key, &command, stop).await {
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
        original: ProviderVersion,
    ) -> Update {
        let provider = key.0.clone();
        let fail = |reason: &str, command: &str| Update::NotUpdated {
            provider: provider.clone(),
            version: original.clone(),
            command: text(command),
            reason: text(reason),
        };
        let current = match self.check(key, false).await {
            Ok(Some(build)) => build,
            Ok(None) => return fail("The command is gone.", lookup.installer),
            Err(error) => return fail(&error.to_string(), lookup.installer),
        };
        let update = current.build.update.entry(lookup);
        let mut latest = current.latest.clone();
        if latest.is_none() && !matches!(update.command, ProviderUpdateCommand::Shown(_)) {
            match self.marker(key, &current).await {
                Ok(Some(available)) => latest = Some(available),
                Ok(None) => {
                    return Update::Current {
                        provider,
                        version: current.version,
                    };
                }
                Err(error)
                    if matches!(
                        update.command,
                        ProviderUpdateCommand::InstallerAtRelease { .. }
                    ) =>
                {
                    return fail(&error.to_string(), lookup.installer);
                }
                Err(error) => {
                    tracing::warn!(
                        error = &error as &dyn std::error::Error,
                        "no marker was available for the requested update"
                    );
                }
            }
        }
        let command = match update.command {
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
                let Some(release) = &latest else {
                    return fail("Could not read the latest release.", lookup.installer);
                };
                let mut command = Command::installer(key, lookup);
                command
                    .variables
                    .push((release_variable.to_owned(), release.as_str().to_owned()));
                command
            }
        };
        if let Some(release) = &latest {
            sidekicks_std::mutex_lock::lock(&self.attempted).insert(key.clone(), release.clone());
        }
        let tail = match self.run(key, &command, &self.stop).await {
            Ok(outcome) => outcome.tail,
            Err(error) => error.to_string(),
        };
        let before = current.version;
        match self.check(key, false).await {
            Ok(Some(after)) if before != after.version => Update::Updated {
                provider,
                from_version: before,
                to_version: after.version,
            },
            Ok(Some(after)) if latest.as_ref() == Some(&after.version) => Update::Current {
                provider,
                version: after.version,
            },
            Ok(Some(after)) => Update::NotUpdated {
                provider,
                version: after.version,
                reason: text(&tail),
                command: text(&command.shown),
            },
            Ok(None) => fail("The command is gone.", &command.shown),
            Err(error) => fail(&error.to_string(), &command.shown),
        }
    }
}
