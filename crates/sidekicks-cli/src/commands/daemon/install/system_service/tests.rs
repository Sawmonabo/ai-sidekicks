//! Logged-out installation under sudo and recovery of the login agent.

use std::cell::Cell;
use std::path::{Path, PathBuf};

use rstest::rstest;
use sidekicks_contracts::daemon::data::DAEMON_DATA_FOLDER_NAME;
use sidekicks_contracts::daemon::secrets_place::SECRETS_PLACE_RECORD_FILE_NAME;
use sidekicks_platforms::{
    ServiceInstall, ServiceOwner, ServiceRegistrationError, Spawner, SystemServiceOwner,
};

use super::{
    LoggedOutServiceRefusal, LoggedOutServiceRegistration, install_as_root, restore_agent_steps,
};
use crate::command_context::CommandContext;
use crate::commands::daemon::registration::LoginRegistration;
use crate::exit_codes::CommandFailure;

/// A run under `sudo` for an account whose login agent reads as `is_agent_loaded` and whose
/// home is `home`, which records the agent's unload and its load from the kept list and refuses
/// to install anything.
struct SudoRegistration {
    home: PathBuf,
    is_agent_loaded: bool,
    is_booted_out: Cell<bool>,
    is_bootstrapped: Cell<bool>,
}

impl LoginRegistration for SudoRegistration {
    fn owner(&self) -> Result<ServiceOwner, ServiceRegistrationError> {
        Ok(ServiceOwner::CommandLine)
    }

    fn install(
        &self,
        _program: &Path,
        _selected: Option<&sidekicks_platforms::LoginAgentSelection>,
    ) -> Result<ServiceInstall, ServiceRegistrationError> {
        unreachable!("nothing was unloaded, so nothing is loaded again")
    }

    fn select_login_agent(
        &self,
    ) -> Result<sidekicks_platforms::LoginAgentSelection, ServiceRegistrationError> {
        unreachable!("a keychain refusal precedes selection of the login agent")
    }
}

impl LoggedOutServiceRegistration for SudoRegistration {
    fn app_agent_program(&self) -> std::io::Result<Option<PathBuf>> {
        Ok(None)
    }

    fn system_service_owner(
        &self,
        _daemon_program: Option<&Path>,
    ) -> Result<SystemServiceOwner, ServiceRegistrationError> {
        Ok(SystemServiceOwner::NotInstalled)
    }

    fn is_agent_loaded(&self) -> Result<bool, ServiceRegistrationError> {
        Ok(self.is_agent_loaded)
    }

    fn boot_out_agent(
        &self,
        _agent: Option<&sidekicks_platforms::LoginAgentSelection>,
    ) -> Result<(), ServiceRegistrationError> {
        self.is_booted_out.set(true);
        Ok(())
    }

    fn kickstart(&self) -> Result<(), ServiceRegistrationError> {
        unreachable!("nothing was unloaded, so nothing is started again")
    }

    fn bootstrap_agent(
        &self,
        _agent: Option<&sidekicks_platforms::LoginAgentSelection>,
    ) -> anyhow::Result<()> {
        self.is_bootstrapped.set(true);
        Ok(())
    }

    fn account_home(&self) -> Result<PathBuf, ServiceRegistrationError> {
        Ok(self.home.clone())
    }

    fn runs_as_root(&self) -> bool {
        true
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "the trait's install waits on its root step; this one refuses at once"
    )]
    async fn install_system_service(
        &self,
        _spawner: &Spawner,
        _daemon_program: &Path,
        _is_attributed_to_app: bool,
    ) -> Result<(), sidekicks_platforms::SystemServiceInstallError> {
        unreachable!("a run under sudo installed the service while the keychain held the secrets")
    }
}

// Fails when the record's check is dropped or comes after the agent's unload (an unload is
// recorded), and when it reads only the record's place (the move into the keychain passes on
// to the install, which panics).
#[rstest]
#[case::kept_in_the_keychain(r#"{"place":{"kind":"operatingSystem"}}"#)]
#[case::moving_into_the_keychain(
    r#"{"place":{"kind":"loggedOutServiceFile"},"movingTo":{"kind":"operatingSystem"}}"#
)]
fn a_sudo_run_refuses_while_the_keychain_holds_the_secrets(#[case] record: &str) {
    let home = tempfile::tempdir().expect("a temporary home");
    let data_folder = home.path().join(DAEMON_DATA_FOLDER_NAME);
    std::fs::create_dir(&data_folder).expect("the data folder is made");
    std::fs::write(data_folder.join(SECRETS_PLACE_RECORD_FILE_NAME), record)
        .expect("the record is written");
    let registration = SudoRegistration {
        home: home.path().to_path_buf(),
        is_agent_loaded: true,
        is_booted_out: Cell::new(false),
        is_bootstrapped: Cell::new(false),
    };
    let mut context = CommandContext {
        instance: sidekicks_platforms::DaemonInstance::Account,
        stdout: Vec::new(),
        stderr: Vec::new(),
        is_stdout_styled: false,
        is_stderr_styled: false,
    };

    let failure = install_as_root(
        &registration,
        Some(Path::new("/usr/local/bin/sidekicks-daemon")),
        &mut context,
    )
    .expect_err("the run refuses");

    assert!(matches!(
        failure.downcast_ref::<CommandFailure>(),
        Some(CommandFailure::LoggedOutServiceRefused {
            cause: LoggedOutServiceRefusal::KeychainHoldsSecrets,
            put_back_failure: None,
        })
    ));
    assert_eq!(
        failure.to_string(),
        "This Mac cannot keep the background service running while you are logged out: the \
         sign-ins and secrets are in the login keychain. Log in at this Mac once, run the \
         command there, then it runs while you are logged out."
    );
    assert!(
        !registration.is_booted_out.get(),
        "the login agent was unloaded"
    );
    assert!(
        context.stdout.is_empty(),
        "the run printed before it refused"
    );
}

// Fails when the put-back leaves the command line's own unloaded agent out (no load from its
// kept list is recorded), and when it does not answer that the app's unloaded agent's service
// stays stopped, so no warning is written.
#[rstest]
#[case::command_line(ServiceOwner::CommandLine, true, false)]
#[case::app(ServiceOwner::App, false, true)]
fn an_unloaded_agent_is_loaded_again_or_named_as_left_stopped(
    #[case] owner: ServiceOwner,
    #[case] is_bootstrap_expected: bool,
    #[case] is_left_stopped_expected: bool,
) {
    let registration = SudoRegistration {
        home: PathBuf::new(),
        is_agent_loaded: false,
        is_booted_out: Cell::new(false),
        is_bootstrapped: Cell::new(false),
    };

    let is_left_stopped =
        restore_agent_steps(&registration, None, owner, true).expect("the put-back succeeds");

    assert_eq!(is_left_stopped, is_left_stopped_expected);
    assert_eq!(registration.is_bootstrapped.get(), is_bootstrap_expected);
}
