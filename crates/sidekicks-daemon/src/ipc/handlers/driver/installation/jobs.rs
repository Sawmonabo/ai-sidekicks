//! Installer scripts are the driver's own static text. Updates use argv, with a pinned release
//! passed as an environment value. An update's exit status does not tell us what will run.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::install::{
    ProviderInstallProgress as Install, ProviderInstallUpdateProgress as Update,
};
use sidekicks_contracts::provider::settings::ProviderVersion;
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_platforms::{PathRules, wsl};
use sidekicks_provider::driver::install_table::{ProviderCommandLookup, ProviderUpdateCommand};
use sidekicks_provider::installation::{
    CommandTarget, InstallOutcome, UpdateGuard, UpdateLaunch, UpdateReading, command_override,
    is_newer, run_installer,
};
use sidekicks_provider::wsl::{CommandCheck, GuestInstall};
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
        offered: Option<ProviderVersion>,
    },
    Automatic {
        current: Box<Installed>,
        latest: ProviderVersion,
    },
}

/// Attempt the same release once per selected installation and channel.
#[derive(PartialEq, Eq)]
pub(super) struct Attempt {
    command: CommandTarget,
    source: String,
    version: ProviderVersion,
}

impl Attempt {
    pub(super) fn new(current: &Installed, version: &ProviderVersion) -> Self {
        Self {
            command: current.build.target.clone(),
            source: current.marker_source.clone(),
            version: version.clone(),
        }
    }
}

/// Bind the result to the last verified command. Only a stopped guest can
/// keep an unconfirmed outcome without a fresh observation.
pub(super) struct UpdateTarget {
    /// Original target before dispatch and the rechecked target when settling.
    pub(super) command: Option<CommandTarget>,
    /// The original policy authorizing any copyable advice.
    pub(super) advice: Option<UpdateReading>,
    /// The last observed version and channel if a guest stops during settlement.
    pub(super) offline: Option<(Option<ProviderVersion>, String)>,
}

impl UpdateRequest {
    /// The command selected when the person pressed Update or the scheduler read the release.
    pub(super) fn target(&self) -> UpdateTarget {
        let command = match self {
            Self::Manual { target, .. } => target.clone(),
            Self::Automatic { current, .. } => Some(current.build.target.clone()),
        };
        UpdateTarget {
            command,
            advice: None,
            offline: None,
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
        guard: Option<UpdateGuard>,
        permit: impl FnOnce() -> bool + Send + 'static,
        stop: &CancellationToken,
    ) -> io::Result<InstallOutcome> {
        if let Some(Place::Wsl(place)) = &key.1 {
            return sidekicks_provider::wsl::run_installer(
                &self.spawner,
                place,
                GuestInstall {
                    provider: key.0.clone(),
                    update: guard.map(Box::new),
                    program: command.program.clone(),
                    arguments: command.arguments.clone(),
                    environment: command.variables.clone(),
                },
                permit,
                stop,
            )
            .await;
        }
        let descriptor = self
            .providers
            .descriptor(&key.0)
            .map_err(io::Error::other)?;
        let environment = self.environment(descriptor).await?;
        run_installer(
            &self.spawner,
            &command.program,
            &command.arguments,
            &environment,
            &command.variables,
            guard.map(|guard| UpdateLaunch {
                descriptor,
                home: &self.home,
                data: &self.data,
                guard,
                grant: None,
                permit: Box::new(permit),
            }),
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
        match self.run(key, &command, None, || true, stop).await {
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
        expected: &mut UpdateTarget,
    ) -> Update {
        let provider = key.0.clone();
        let fail = |version: Option<ProviderVersion>, reason: &str, command: Option<&str>| {
            Update::NotUpdated {
                provider: provider.clone(),
                version,
                is_unconfirmed: None,
                command: command.map(text),
                reason: text(reason),
            }
        };
        let automatic = matches!(request, UpdateRequest::Automatic { .. });
        let login = self.environment.subscribe();
        let settings = match self.settings.watch().await {
            Ok(settings) => settings,
            Err(error) => return fail(None, &error.to_string(), None),
        };
        let selected = command_override(
            &settings.borrow().provider_command_paths,
            &provider,
            key.1.as_ref(),
        )
        .cloned();
        let check = if automatic {
            CommandCheck::RunningServer
        } else {
            CommandCheck::RunningDistribution
        };
        let disconnected =
            || matches!(&key.1, Some(Place::Wsl(place)) if !wsl::is_live(&self.spawner, place));
        let current = match self.check_if_running(key, check).await {
            Ok(Some(now))
                if expected
                    .command
                    .as_ref()
                    .is_none_or(|target| *target == now.build.target) =>
            {
                now
            }
            Ok(Some(_)) => return Update::Cleared { provider },
            Ok(None) if disconnected() => {
                return Update::Cleared { provider };
            }
            failed => {
                expected.command = None;
                let version = match request {
                    UpdateRequest::Automatic { current, .. } => current.display_version,
                    UpdateRequest::Manual { version, .. } => version,
                };
                return match failed {
                    Err(error) => fail(version, &error.to_string(), None),
                    _ => fail(version, "Could not verify the installed command.", None),
                };
            }
        };
        expected.command = Some(current.build.target.clone());
        // A channel, route or version may have changed during the marker request.
        let (mut latest, offered) = match request {
            UpdateRequest::Automatic {
                current: original,
                latest,
            } => {
                if original.parsed_version != current.parsed_version
                    || original.build.update != current.build.update
                {
                    return Update::Cleared { provider };
                }
                (Some(latest), None)
            }
            UpdateRequest::Manual {
                version, offered, ..
            } => {
                if offered.is_some() && version != current.display_version {
                    return Update::Cleared { provider };
                }
                (None, offered)
            }
        };
        let before = current.display_version.clone();
        if !current.build.update.manual {
            return fail(
                before,
                "Check the provider’s update settings and selected command, then try again.",
                None,
            );
        }
        let update = current.build.update.entry(lookup);
        if matches!(
            update.command,
            ProviderUpdateCommand::Shown(_) | ProviderUpdateCommand::Program(_)
        ) {
            expected.advice = Some(current.build.update.clone());
        }
        if latest.is_none()
            && (offered.is_some() || !matches!(update.command, ProviderUpdateCommand::Shown(_)))
        {
            match self.marker(key, &current).await {
                Ok(
                    MarkerReading::Available {
                        version: release, ..
                    }
                    | MarkerReading::Uncompared(release),
                ) => {
                    if offered
                        .as_ref()
                        .is_some_and(|expected| expected != &release)
                    {
                        return Update::Cleared { provider };
                    }
                    latest = Some(release);
                }
                Ok(MarkerReading::Replaced) => {
                    return fail(
                        before,
                        "The installed command changed during the update check. Check again.",
                        None,
                    );
                }
                Ok(MarkerReading::Current(version)) => {
                    return Update::Current { provider, version };
                }
                Err(error)
                    if offered.is_some()
                        || matches!(
                            update.command,
                            ProviderUpdateCommand::InstallerAtRelease { .. }
                        ) =>
                {
                    return fail(before, &error.to_string(), None);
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
        let attempt = latest
            .as_ref()
            .map(|version| Attempt::new(&current, version));
        let original = current.build.target.command_path.clone();
        let guard = {
            // An override, PATH capture or a package replacement can win while the
            // marker is outstanding. Never hold the check lock across the updater.
            let _guard = self.check_lock(key).lock_owned().await;
            match self.confirm_update_target(key, expected).await {
                Ok(true) => {}
                Ok(false) => return Update::Cleared { provider },
                Err(error) => return fail(before, &error.to_string(), None),
            }
            if automatic {
                if current.parsed_version.is_none() {
                    return Update::Cleared { provider };
                }
                let enabled = match self.settings.read_without_repair().await {
                    Ok(settings) => settings.provider_updates_automatic,
                    Err(error) => return fail(before, &error.to_string(), None),
                };
                let Some(variables) = current.build.update.automatic_environment(lookup, enabled)
                else {
                    return Update::Cleared { provider };
                };
                command.variables.extend_from_slice(variables);
            }
            current
                .build
                .into_update(current.parsed_version.clone(), automatic)
        };
        let place = key.clone();
        // A grant may have reached a guest even when its reply never arrives.
        // Only an explicit withdrawal proves this release is still untried.
        let granted = Arc::new(AtomicBool::new(false));
        let sent = Arc::clone(&granted);
        let permit = move || {
            let now = settings.borrow();
            let allowed = (!automatic || now.provider_updates_automatic)
                && (place.1.is_some() || !login.has_changed().unwrap_or(true))
                && command_override(&now.provider_command_paths, &place.0, place.1.as_ref())
                    == selected.as_ref();
            sent.store(allowed, Ordering::Release);
            allowed
        };
        let result = self
            .run(key, &command, Some(guard), permit, &self.stop)
            .await;
        let granted = granted.load(Ordering::Acquire);
        if result.as_ref().is_err_and(|error| {
            UpdateGuard::was_withdrawn(error)
                || (!granted && error.kind() == io::ErrorKind::Interrupted)
        }) {
            return Update::Cleared { provider };
        }
        if granted && let Some(attempt) = attempt {
            lock(&self.attempted).insert(key.clone(), attempt);
        }
        let tail = match result {
            Ok(outcome) => outcome.tail,
            Err(error) => error.to_string(),
        };
        let checked = self
            .check_if_running(key, CommandCheck::RunningServer)
            .await;
        expected.offline = Some((current.parsed_version.clone(), current.marker_source));
        let unconfirmed = |version, explanation: &str| Update::NotUpdated {
            provider: provider.clone(),
            version,
            is_unconfirmed: Some(True::default()),
            command: None,
            reason: text(&format!("{explanation}\n{tail}")),
        };
        match checked {
            Ok(Some(after)) => {
                if original != after.build.target.command_path {
                    return Update::Cleared { provider };
                }
                let advice = (expected.command.as_ref() == Some(&after.build.target)
                    && expected.advice.as_ref() == Some(&after.build.update)
                    && after.build.update.manual)
                    .then_some(command.shown.as_str());
                expected.command = Some(after.build.target);
                expected.offline = Some((after.parsed_version.clone(), after.marker_source));
                if let Some((from, to)) = current
                    .parsed_version
                    .as_ref()
                    .zip(after.parsed_version.as_ref())
                {
                    if from != to && latest.as_ref().is_some_and(|intended| intended != to) {
                        return unconfirmed(
                            after.display_version,
                            "The installed version differs from the requested release.",
                        );
                    }
                    if matches!(is_newer(from, to), Ok(true)) {
                        return Update::Updated {
                            provider,
                            from_version: from.clone(),
                            to_version: to.clone(),
                        };
                    }
                    return fail(after.display_version, &tail, advice);
                }
                unconfirmed(
                    after.display_version,
                    "The command did not report comparable versions.",
                )
            }
            Ok(None) => {
                if !disconnected() {
                    expected.command = None;
                }
                unconfirmed(before, "The installed command could not be checked again.")
            }
            Err(error) => unconfirmed(before, &error.to_string()),
        }
    }
}
