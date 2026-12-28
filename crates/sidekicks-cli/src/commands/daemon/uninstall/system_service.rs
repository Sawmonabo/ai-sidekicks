//! `sidekicks daemon uninstall` for this account's system service, which keeps the background
//! service running while the person is logged out. Where sign-ins and secrets are in its files, the
//! command first checks that the login keychain takes a value now, and changes nothing when it does
//! not. It then removes the service behind one administrator password, or directly under `sudo`,
//! moves the secrets back into the login keychain in the person's login session, and puts the login
//! agent back. A move back that fails after the removal leaves the agent out, so the next uninstall
//! finds the record still naming the files and finishes the job.
//!
//! Under `sudo` no secrets move, since root cannot reach the login keychain: with items in the
//! files it refuses. Otherwise it restores the account's login agent under the same
//! registration hold, without connecting to the service as root.

use std::ffi::OsString;
use std::fmt;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use anyhow::Context as _;
use sidekicks_client::daemon_connection::HANDSHAKE_DEADLINE;
use sidekicks_client::daemon_ending::DaemonEndingVerb;
use sidekicks_client::error::ClientError;
use sidekicks_contracts::daemon::data::DaemonDataStoreUnavailableDetails;
use sidekicks_contracts::daemon::mode_outcome::{SecretsMoveRefusalDetails, SecretsMoveRollback};
use sidekicks_contracts::daemon::secrets_place::{
    PlaceRecord, SECRETS_KEYCHAIN_CHECK_MODE, SecretsMoveDestination,
};
use sidekicks_contracts::keychain::KeychainRefusalCause;
use sidekicks_platforms::{
    CtrlCListener, LoginAgentSelection, ServiceInstall, ServiceOwner, ServiceRegistration,
    ServiceRegistrationError, Spawner,
};
use tokio::runtime::Handle;

use crate::command_context::CommandContext;
use crate::commands::daemon::ending::{end_running_daemon, flush_running_daemon};
use crate::commands::daemon::install::system_service::{
    LoggedOutServiceRegistration, kickstart_selected, secrets_move_arguments, write_line,
};
use crate::commands::daemon::install::wait_for_installed_daemon;
use crate::commands::daemon::registration::{
    RootStepFailure, read_home_refusal, read_root_step_failure, recheck_agent,
    registration_failure, run_as_account, verify_agent,
};
use crate::commands::daemon::secrets_place::read_secrets_place;
use crate::commands::data::offline_mode::{run_offline_mode, store_details};
use crate::connected_command::run_listening_for_ctrl_c;
use crate::exit_codes::{CommandFailure, ExitCode};

/// The line for the system service removed and the login agent's service running.
const REMOVED_RUNNING_LINE: &str = "The background service no longer runs while you are logged \
                                    out. It starts at login and is running now.\n";

/// The line for the system service removed and the login agent left to start at the next login.
const REMOVED_AT_NEXT_LOGIN_LINE: &str = "The background service no longer runs while you are \
                                          logged out. It starts at your next login at this Mac.\n";

/// Why the system service was not removed, each with the line the person is told.
#[derive(Debug)]
pub(crate) enum SystemServiceKeptCause {
    /// The person canceled the administrator password prompt, which comes before any change.
    PasswordNotGiven,
    /// macOS did not remove it, with its own message; the service may already be stopped, since
    /// it is unloaded before its list is deleted.
    NotRemoved {
        /// macOS's message, or what could not be started.
        message: String,
    },
}

/// The steps the system service's uninstall takes beside the install's, behind one trait so a
/// test can answer for the service manager and the daemon's program.
pub(crate) trait LoggedOutServiceUninstall: LoggedOutServiceRegistration {
    /// Wait for the account's own service without starting anything. Fail on timeout or refusal.
    fn wait_for_agent(&self, stderr: &mut impl Write) -> anyhow::Result<()>;

    /// Whether this account is logged in at the Mac's screen; fails when it cannot be read.
    fn has_screen_session(&self) -> Result<bool, ServiceRegistrationError>;

    /// Removes the system service, its root step started on `spawner`'s thread; fails with the
    /// step's cause.
    async fn uninstall_system_service(
        &self,
        spawner: &Spawner,
    ) -> Result<(), ServiceRegistrationError>;

    /// Runs the daemon's program `program` in the mode `arguments` name. Fails with the mode's
    /// refusal as a `ClientError::Remote`, and as the program's run fails.
    async fn run_daemon_mode(&self, program: &Path, arguments: Vec<OsString>)
    -> anyhow::Result<()>;

    /// Asks the running background service to write everything it holds before the service
    /// manager ends it. Fails with `ClientError::Canceled` after a Ctrl-C on `ctrl_c`, and as the
    /// connect fails.
    async fn flush_running_service(&self, ctrl_c: &mut CtrlCListener) -> anyhow::Result<()>;

    /// Stops the running background service, which holds the data folder, so the move back can
    /// take it; a service not running is already stopped. Fails with `ClientError::Canceled` after
    /// a Ctrl-C on `ctrl_c`, and as the stop fails.
    async fn end_running_service(&self, ctrl_c: &mut CtrlCListener) -> anyhow::Result<()>;
}

/// Removes this account's system service through `registration`, the login agent's `owner` read
/// first, the daemon's program `program` running the secrets' modes, and answers 0 with the
/// outcome's line on stdout. Fails with [`CommandFailure::SystemServiceNeedsRoot`] with neither
/// root's rights nor a session at the screen; with [`CommandFailure::SecretsKeychainLocked`] when
/// items are in the files and the run has root's rights, the login keychain refuses the check, or
/// it refuses the move back after the removal; with [`CommandFailure::SystemServiceKept`] when the
/// prompt is canceled or macOS does not remove it; `ClientError::Canceled` after a Ctrl-C while a
/// login agent's service stops for the move; and as a read, the removal, that stop, the agent's
/// install or start, or the wait for its service fails.
pub(crate) fn uninstall_logged_out_service<Output: Write, ErrorOutput: Write>(
    registration: &impl LoggedOutServiceUninstall,
    owner: ServiceOwner,
    selected: Option<LoginAgentSelection>,
    program: &Path,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    let runs_as_root = registration.runs_as_root();
    if !runs_as_root {
        let has_screen_session = registration.has_screen_session().map_err(|failure| {
            registration_failure(failure, "could not read whether anyone is at the screen")
        })?;
        if !has_screen_session {
            return Err(CommandFailure::SystemServiceNeedsRoot.into());
        }
    }
    let has_secrets_in_files = are_secrets_in_files(registration)?;
    if has_secrets_in_files && runs_as_root {
        return Err(CommandFailure::SecretsKeychainLocked(None).into());
    }
    verify_agent(selected.as_ref())?;
    let selected = selected.map(Arc::new);
    // A Ctrl-C reaches the modes and the prompt, which share the terminal, and the command still
    // reads how each ended; only the service's flush and stop watch the listener.
    run_listening_for_ctrl_c(async |ctrl_c| {
        if has_secrets_in_files {
            check_keychain(registration, program).await?;
            recheck_agent(selected.clone()).await?;
        }
        // The removal's own stop drains the service, which writes too; under root's rights, which
        // the service refuses, that drain alone writes what it holds.
        if !runs_as_root {
            registration.flush_running_service(ctrl_c).await?;
            recheck_agent(selected.clone()).await?;
        }
        remove_system_service(registration).await?;
        if has_secrets_in_files {
            // A login agent's service, such as the app's while the system service was turned off,
            // may hold the data folder the move takes; the agent is started again below.
            move_secrets_back(registration, program, selected.clone(), Some(ctrl_c)).await?;
        }
        Ok(())
    })?;
    let line = put_agent_back(
        registration,
        owner,
        selected.as_deref(),
        program,
        &mut context.stderr,
    )
    .context(
        "removed the background service that runs while you are logged out, but could not put \
         the login agent back",
    )?;
    write_line(context, line)
}

/// Moves the secrets back into the login keychain for an uninstall of the system service that
/// stopped after the removal, through `registration` and the daemon's program `program`: the
/// keychain checked first, then the service ended where `is_agent_loaded`, since the move holds the
/// data folder, then the move. Fails with [`CommandFailure::SecretsKeychainLocked`] under root's
/// rights and when the keychain refuses the check or the move, `ClientError::Canceled` after a
/// Ctrl-C while the service stops, and as the mode's run or the service's stop fails.
pub(crate) fn finish_moving_secrets_back(
    registration: &impl LoggedOutServiceUninstall,
    program: &Path,
    is_agent_loaded: bool,
    selected: Option<Arc<LoginAgentSelection>>,
) -> anyhow::Result<()> {
    if registration.runs_as_root() {
        return Err(CommandFailure::SecretsKeychainLocked(None).into());
    }
    run_listening_for_ctrl_c(async |ctrl_c| {
        check_keychain(registration, program).await?;
        move_secrets_back(
            registration,
            program,
            selected,
            is_agent_loaded.then_some(ctrl_c),
        )
        .await
    })
}

/// Whether the record in the account's data folder names the system service's files, so some
/// sign-ins and secrets may be there. Fails with [`CommandFailure::HomeUnreadable`] where root
/// cannot read the account's home, and as the home's or the record's read fails.
pub(crate) fn are_secrets_in_files(
    registration: &impl LoggedOutServiceRegistration,
) -> anyhow::Result<bool> {
    let home = registration
        .account_home()
        .map_err(|failure| registration_failure(failure, "could not read this account's home"))?;
    let place = read_secrets_place(&home);
    let place = if registration.runs_as_root() {
        place.map_err(read_home_refusal)?
    } else {
        place?
    };
    Ok(place.is_some_and(PlaceRecord::names_logged_out_service_file))
}

/// Puts the login agent back through `registration` and starts it: the command line's agent for
/// `program` unless the app's agent is the `owner`. Only the originally selected
/// list may be replaced. Start a loaded agent since it could not run beside the system service.
/// Report the next login when the agent is not loaded. Fail on install, start or handshake errors.
pub(crate) fn put_agent_back(
    registration: &impl LoggedOutServiceUninstall,
    owner: ServiceOwner,
    selected: Option<&LoginAgentSelection>,
    program: &Path,
    stderr: &mut impl Write,
) -> anyhow::Result<&'static str> {
    if owner != ServiceOwner::App {
        let installed = registration.install(program, selected).map_err(|failure| {
            registration_failure(failure, "could not install the login agent")
        })?;
        match installed {
            ServiceInstall::Loaded => {
                registration.wait_for_agent(stderr)?;
                return Ok(REMOVED_RUNNING_LINE);
            }
            ServiceInstall::AtNextLogin => return Ok(REMOVED_AT_NEXT_LOGIN_LINE),
            ServiceInstall::Unchanged => {}
        }
    }
    let is_loaded = registration.is_agent_loaded().map_err(|failure| {
        registration_failure(failure, "could not read whether the login agent is loaded")
    })?;
    if !is_loaded {
        return Ok(REMOVED_AT_NEXT_LOGIN_LINE);
    }
    kickstart_selected(registration, selected)?;
    registration.wait_for_agent(stderr)?;
    Ok(REMOVED_RUNNING_LINE)
}

/// Removes the system service through `registration`, behind the administrator password unless
/// the run has root's rights. Fails with [`CommandFailure::SystemServiceKept`] when the prompt is
/// canceled or macOS does not remove it, and as the spawner's start or another failure.
async fn remove_system_service(
    registration: &impl LoggedOutServiceUninstall,
) -> anyhow::Result<()> {
    let spawner = Spawner::new(Handle::current())
        .context("could not start the thread the administrator step runs from")?;
    let Err(failure) = registration.uninstall_system_service(&spawner).await else {
        return Ok(());
    };
    Err(
        match read_root_step_failure(failure, registration.runs_as_root()) {
            RootStepFailure::Canceled => {
                CommandFailure::SystemServiceKept(SystemServiceKeptCause::PasswordNotGiven).into()
            }
            RootStepFailure::NotDone { message } => {
                CommandFailure::SystemServiceKept(SystemServiceKeptCause::NotRemoved { message })
                    .into()
            }
            RootStepFailure::Other(failure) => registration_failure(
                failure,
                "could not remove the background service that runs while you are logged out",
            ),
        },
    )
}

/// Checks through the daemon's program `program` that the login keychain takes a value now.
/// Fails with [`CommandFailure::SecretsKeychainLocked`] when it refuses, and as the mode's run
/// fails.
async fn check_keychain(
    registration: &impl LoggedOutServiceUninstall,
    program: &Path,
) -> anyhow::Result<()> {
    let arguments = SECRETS_KEYCHAIN_CHECK_MODE
        .into_iter()
        .map(OsString::from)
        .collect();
    registration
        .run_daemon_mode(program, arguments)
        .await
        .map_err(|failure| {
            if store_details::<DaemonDataStoreUnavailableDetails>(&failure)
                .is_some_and(|details| details.cause == KeychainRefusalCause::Locked)
            {
                locked_keychain(failure)
            } else {
                failure
            }
        })
}

/// Moves the secrets from the system service's files back into the login keychain through the
/// daemon's program `program`. Fails with [`CommandFailure::SecretsKeychainLocked`] when the
/// keychain refuses, and as the mode's run or its other refusals fail.
async fn move_secrets_back(
    registration: &impl LoggedOutServiceUninstall,
    program: &Path,
    selected: Option<Arc<LoginAgentSelection>>,
    stop: Option<&mut CtrlCListener>,
) -> anyhow::Result<()> {
    if let Some(ctrl_c) = stop {
        recheck_agent(selected.clone()).await?;
        registration.end_running_service(ctrl_c).await?;
    }
    recheck_agent(selected).await?;
    registration
        .run_daemon_mode(
            program,
            secrets_move_arguments(SecretsMoveDestination::OperatingSystem),
        )
        .await
        .map_err(
            |failure| match store_details::<SecretsMoveRefusalDetails>(&failure) {
                Some(details) if details.rollback == SecretsMoveRollback::Confirmed => {
                    if details.cause == KeychainRefusalCause::Locked {
                        locked_keychain(failure)
                    } else {
                        failure
                    }
                }
                _ => failure.context(
                    "Keep the background service stopped until the sign-ins and secrets are \
                 back in the login keychain",
                ),
            },
        )
}

// Keep the original typed refusal under the instructions for a locked keychain.
fn locked_keychain(failure: anyhow::Error) -> anyhow::Error {
    let refusal = failure
        .downcast::<ClientError>()
        .expect("a remote keychain refusal");
    CommandFailure::SecretsKeychainLocked(Some(refusal)).into()
}

impl SystemServiceKeptCause {
    /// The exit code the cause ends the run with: 77 for the password not given, 70 for a
    /// removal macOS failed.
    pub(crate) const fn exit_code(&self) -> ExitCode {
        match self {
            Self::PasswordNotGiven => ExitCode::NoPermission,
            Self::NotRemoved { .. } => ExitCode::Software,
        }
    }
}

impl fmt::Display for SystemServiceKeptCause {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PasswordNotGiven => formatter.write_str(
                "The background service still runs while you are logged out: the administrator \
                 password was not given.",
            ),
            Self::NotRemoved { message } => write!(
                formatter,
                "The background service could not be fully removed: {message}. Check it with \
                 sidekicks daemon status."
            ),
        }
    }
}

impl LoggedOutServiceUninstall for ServiceRegistration {
    fn wait_for_agent(&self, stderr: &mut impl Write) -> anyhow::Result<()> {
        if !self.runs_as_root() {
            return wait_for_installed_daemon(stderr, HANDSHAKE_DEADLINE, None);
        }
        let result = run_as_account(*self, ["daemon", "wait-for-login-agent"], Stdio::null())?;
        anyhow::ensure!(
            result == ExitCode::Success,
            "the login agent did not answer"
        );
        Ok(())
    }

    fn has_screen_session(&self) -> Result<bool, ServiceRegistrationError> {
        ServiceRegistration::has_screen_session(self)
    }

    async fn uninstall_system_service(
        &self,
        spawner: &Spawner,
    ) -> Result<(), ServiceRegistrationError> {
        ServiceRegistration::uninstall_system_service(self, spawner).await
    }

    async fn run_daemon_mode(
        &self,
        program: &Path,
        arguments: Vec<OsString>,
    ) -> anyhow::Result<()> {
        run_offline_mode(
            &sidekicks_platforms::DaemonInstance::Account,
            program,
            arguments,
        )
        .await
    }

    async fn flush_running_service(&self, ctrl_c: &mut CtrlCListener) -> anyhow::Result<()> {
        flush_running_daemon(ctrl_c).await
    }

    async fn end_running_service(&self, ctrl_c: &mut CtrlCListener) -> anyhow::Result<()> {
        end_running_daemon(
            &sidekicks_platforms::DaemonInstance::Account,
            DaemonEndingVerb::Stop,
            "could not stop the background service before moving the secrets back",
            ctrl_c,
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use sidekicks_client::error::{ClientError, RemoteError};
    use sidekicks_contracts::daemon::data::{
        DAEMON_DATA_FOLDER_NAME, DaemonDataStoreUnavailableDetails,
    };
    use sidekicks_contracts::daemon::secrets_place::{
        SECRETS_KEYCHAIN_CHECK_MODE, SECRETS_PLACE_RECORD_FILE_NAME,
    };
    use sidekicks_contracts::jsonrpc::error_code::JsonRpcErrorCode;
    use sidekicks_contracts::jsonrpc::message::JsonRpcErrorData;
    use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
    use sidekicks_contracts::jsonrpc::refusal::category::{KnownRefusalCategory, RefusalCategory};
    use sidekicks_contracts::keychain::KeychainRefusalCause;
    use sidekicks_platforms::{
        CtrlCListener, ServiceInstall, ServiceOwner, ServiceRegistrationError, Spawner,
        SystemServiceOwner,
    };

    use super::{LoggedOutServiceUninstall, SystemServiceKeptCause, uninstall_logged_out_service};
    use crate::command_context::CommandContext;
    use crate::commands::daemon::install::system_service::LoggedOutServiceRegistration;
    use crate::commands::daemon::registration::LoginRegistration;
    use crate::exit_codes::CommandFailure;

    /// A run at the screen for an account whose home is `home`, whose login keychain refuses every
    /// mode and whose administrator password prompt is canceled, which records each mode run and,
    /// in order, each flush of the running service, removal of the system service and stop of the
    /// running service.
    struct LockedKeychainRegistration {
        home: PathBuf,
        modes_run: RefCell<Vec<Vec<OsString>>>,
        steps: RefCell<Vec<&'static str>>,
    }

    impl LoginRegistration for LockedKeychainRegistration {
        fn owner(&self) -> Result<ServiceOwner, ServiceRegistrationError> {
            unreachable!("the uninstall is handed the owner")
        }

        fn install(
            &self,
            _program: &Path,
            _selected: Option<&sidekicks_platforms::LoginAgentSelection>,
        ) -> Result<ServiceInstall, ServiceRegistrationError> {
            unreachable!("a refused uninstall puts no agent back")
        }

        fn select_login_agent(
            &self,
        ) -> Result<sidekicks_platforms::LoginAgentSelection, ServiceRegistrationError> {
            unreachable!("uninstall selects no login agent")
        }
    }

    impl LoggedOutServiceRegistration for LockedKeychainRegistration {
        fn app_agent_program(&self) -> std::io::Result<Option<PathBuf>> {
            Ok(None)
        }

        fn system_service_owner(
            &self,
            _daemon_program: Option<&Path>,
        ) -> Result<SystemServiceOwner, ServiceRegistrationError> {
            unreachable!("the uninstall is reached once the owner is read")
        }

        fn is_agent_loaded(&self) -> Result<bool, ServiceRegistrationError> {
            unreachable!("a refused uninstall starts no agent")
        }

        fn boot_out_agent(
            &self,
            _agent: Option<&sidekicks_platforms::LoginAgentSelection>,
        ) -> Result<(), ServiceRegistrationError> {
            unreachable!("the uninstall unloads no agent")
        }

        fn kickstart(&self) -> Result<(), ServiceRegistrationError> {
            unreachable!("a refused uninstall starts no agent")
        }

        fn bootstrap_agent(
            &self,
            _agent: Option<&sidekicks_platforms::LoginAgentSelection>,
        ) -> anyhow::Result<()> {
            unreachable!("a refused uninstall loads no agent")
        }

        fn account_home(&self) -> Result<PathBuf, ServiceRegistrationError> {
            Ok(self.home.clone())
        }

        fn runs_as_root(&self) -> bool {
            false
        }

        #[expect(
            clippy::unused_async_trait_impl,
            reason = "the trait's install waits on its root step; the uninstall never calls it"
        )]
        async fn install_system_service(
            &self,
            _spawner: &Spawner,
            _daemon_program: &Path,
            _is_attributed_to_app: bool,
        ) -> Result<(), sidekicks_platforms::SystemServiceInstallError> {
            unreachable!("the uninstall installs no system service")
        }
    }

    impl LoggedOutServiceUninstall for LockedKeychainRegistration {
        fn wait_for_agent(&self, _stderr: &mut impl std::io::Write) -> anyhow::Result<()> {
            unreachable!("a refused uninstall starts no agent")
        }

        fn has_screen_session(&self) -> Result<bool, ServiceRegistrationError> {
            Ok(true)
        }

        #[expect(
            clippy::unused_async_trait_impl,
            reason = "the trait's removal waits on its root step; this one records the ask"
        )]
        async fn uninstall_system_service(
            &self,
            _spawner: &Spawner,
        ) -> Result<(), ServiceRegistrationError> {
            self.steps.borrow_mut().push("remove");
            Err(ServiceRegistrationError::Canceled)
        }

        #[expect(
            clippy::unused_async_trait_impl,
            reason = "the trait's mode waits on the daemon's program; this keychain refuses at once"
        )]
        async fn run_daemon_mode(
            &self,
            _program: &Path,
            arguments: Vec<OsString>,
        ) -> anyhow::Result<()> {
            self.modes_run.borrow_mut().push(arguments);
            Err(ClientError::Remote(RemoteError {
                code: i64::from(JsonRpcErrorCode::DomainRefusal.code()),
                message: "the login keychain is locked".to_owned(),
                data: Some(JsonRpcErrorData {
                    refusal: RefusalCode::DaemonDataStoreUnavailable.as_str().to_owned(),
                    category: RefusalCategory::Known(KnownRefusalCategory::Unavailable),
                    fields: Some(
                        serde_json::from_value(
                            serde_json::to_value(DaemonDataStoreUnavailableDetails {
                                cause: KeychainRefusalCause::Locked,
                            })
                            .expect("the locked cause serializes"),
                        )
                        .expect("the fields form a record"),
                    ),
                }),
            })
            .into())
        }

        #[expect(
            clippy::unused_async_trait_impl,
            reason = "the trait's flush waits on the service; this one records the ask"
        )]
        async fn flush_running_service(&self, _ctrl_c: &mut CtrlCListener) -> anyhow::Result<()> {
            self.steps.borrow_mut().push("flush");
            Ok(())
        }

        #[expect(
            clippy::unused_async_trait_impl,
            reason = "the trait's stop waits on the service; this one records the ask"
        )]
        async fn end_running_service(&self, _ctrl_c: &mut CtrlCListener) -> anyhow::Result<()> {
            self.steps.borrow_mut().push("stop");
            Ok(())
        }
    }

    // Fails when the check is dropped or comes after the removal or the stop (the removal or the
    // stop is recorded, and a dropped check runs the move in its place), and when the keychain's
    // refusal is not read as the locked line.
    #[test]
    fn a_locked_keychain_keeps_the_system_service() {
        let home = tempfile::tempdir().expect("a temporary home");
        let data_folder = home.path().join(DAEMON_DATA_FOLDER_NAME);
        std::fs::create_dir(&data_folder).expect("the data folder is made");
        std::fs::write(
            data_folder.join(SECRETS_PLACE_RECORD_FILE_NAME),
            r#"{"place":{"kind":"loggedOutServiceFile"}}"#,
        )
        .expect("the record is written");
        let registration = LockedKeychainRegistration {
            home: home.path().to_path_buf(),
            modes_run: RefCell::new(Vec::new()),
            steps: RefCell::new(Vec::new()),
        };
        let mut context = CommandContext {
            instance: sidekicks_platforms::DaemonInstance::Account,
            stdout: Vec::new(),
            stderr: Vec::new(),
            is_stdout_styled: false,
            is_stderr_styled: false,
        };

        let failure = uninstall_logged_out_service(
            &registration,
            ServiceOwner::CommandLine,
            None,
            Path::new("/usr/local/bin/sidekicks-daemon"),
            &mut context,
        )
        .expect_err("the uninstall refuses");

        assert!(matches!(
            failure.downcast_ref::<CommandFailure>(),
            Some(CommandFailure::SecretsKeychainLocked(Some(
                ClientError::Remote(_)
            )))
        ));
        assert_eq!(
            failure.to_string(),
            "The sign-ins and secrets cannot go back into the login keychain while it is locked. \
             Log in at this Mac, then run sidekicks daemon uninstall again."
        );
        assert!(
            registration.steps.borrow().is_empty(),
            "the running service was flushed or stopped, or the system service removed"
        );
        let check: Vec<OsString> = SECRETS_KEYCHAIN_CHECK_MODE
            .into_iter()
            .map(OsString::from)
            .collect();
        assert_eq!(*registration.modes_run.borrow(), vec![check]);
        assert!(context.stdout.is_empty(), "the uninstall printed a line");
    }

    // Fails when the running service is not asked to write what it holds before the system
    // service's removal, which ends it: the flush dropped or moved after the removal records the
    // removal alone, since the canceled prompt ends the uninstall there.
    #[test]
    fn the_running_service_is_flushed_before_the_system_service_is_removed() {
        let home = tempfile::tempdir().expect("a temporary home with no record");
        let registration = LockedKeychainRegistration {
            home: home.path().to_path_buf(),
            modes_run: RefCell::new(Vec::new()),
            steps: RefCell::new(Vec::new()),
        };
        let mut context = CommandContext {
            instance: sidekicks_platforms::DaemonInstance::Account,
            stdout: Vec::new(),
            stderr: Vec::new(),
            is_stdout_styled: false,
            is_stderr_styled: false,
        };

        let failure = uninstall_logged_out_service(
            &registration,
            ServiceOwner::CommandLine,
            None,
            Path::new("/usr/local/bin/sidekicks-daemon"),
            &mut context,
        )
        .expect_err("the canceled prompt keeps the system service");

        assert!(matches!(
            failure.downcast_ref::<CommandFailure>(),
            Some(CommandFailure::SystemServiceKept(
                SystemServiceKeptCause::PasswordNotGiven
            ))
        ));
        assert_eq!(*registration.steps.borrow(), ["flush", "remove"]);
        assert!(
            registration.modes_run.borrow().is_empty(),
            "a secrets mode ran with no secrets in the files"
        );
    }
}
