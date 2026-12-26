//! The login environment shared by launches in this place. On macOS and Linux it comes from
//! the login shell, on Windows from the account.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::watch;

/// Publishes a complete capture after an install in this place.
pub type LoginEnvironmentSender = watch::Sender<Arc<[(String, String)]>>;

/// The latest successful capture. Only the snapshot for one launch may span an await.
#[derive(Clone)]
pub struct LoginEnvironment(watch::Receiver<Arc<[(String, String)]>>);

impl LoginEnvironment {
    /// Follows the daemon's captures without retaining a previous environment.
    pub fn new(sender: &LoginEnvironmentSender) -> Self {
        Self(sender.subscribe())
    }

    /// A single capture for a standalone helper or an isolated launch.
    pub fn fixed(values: impl Into<Arc<[(String, String)]>>) -> Self {
        Self(watch::channel(values.into()).1)
    }

    /// Takes one consistent environment without holding up a later capture.
    pub fn snapshot(&self) -> Arc<[(String, String)]> {
        Arc::clone(&self.0.borrow())
    }

    /// Read the login for a watch and observe every subsequent capture through `changed`.
    pub fn snapshot_and_mark(&mut self) -> Arc<[(String, String)]> {
        Arc::clone(&self.0.borrow_and_update())
    }

    /// Waits for another capture. Returns false when this login has no more updates.
    pub async fn changed(&mut self) -> bool {
        self.0.changed().await.is_ok()
    }
}

/// Where the provider base environment comes from.
pub enum BaseEnvironmentSource {
    /// The login shell's environment, captured; `shell` is `None` where the account names none,
    /// and the capture then takes the account's default environment.
    LoginShell {
        /// The account's name, the default environment's `USER` and `LOGNAME`.
        account_name: String,
        /// The account's login shell.
        shell: Option<PathBuf>,
        /// The account's own temporary folder, the default environment's `TMPDIR`; `None` where a
        /// login gets none.
        temporary_folder: Option<String>,
    },
    /// The current account environment where there is no login shell.
    AccountEnvironment(Vec<(String, String)>),
}

/// Where this system's provider base environment comes from, read at each call. Fails with the
/// system's error from the account's read, and with `NotFound` when the account has no entry.
pub fn base_environment_source() -> io::Result<BaseEnvironmentSource> {
    #[cfg(unix)]
    {
        let crate::posix::current_user::CurrentUser {
            name: account_name,
            login_shell: shell,
        } = crate::posix::current_user::read_current_user()?;
        let temporary_folder = crate::posix::login_shell::user_temporary_folder()
            .inspect_err(|error| {
                tracing::warn!(
                    error = error as &(dyn std::error::Error + 'static),
                    "the account's temporary folder could not be read, so providers start with \
                     no TMPDIR when the login shell's capture fails"
                );
            })
            .ok()
            .flatten();
        Ok(BaseEnvironmentSource::LoginShell {
            account_name,
            shell,
            temporary_folder,
        })
    }
    #[cfg(target_os = "windows")]
    crate::windows::login_shell::account_environment()
        .map(BaseEnvironmentSource::AccountEnvironment)
}
