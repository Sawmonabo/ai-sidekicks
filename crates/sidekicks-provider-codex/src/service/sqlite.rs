//! Access only native databases already created by the selected Codex installation.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sidekicks_platforms::{
    EntryIdentity, HeldFolder, PathRules, entry_identity, file_facts, resolve_path_against,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_std::file::run_on_blocking_thread;

use super::home::{CodexHomeKind, CodexServiceKind};
use super::process::CodexProcessLaunch;
use super::supervisor::CodexService;
use crate::config_read::read_codex_config;
use crate::lifecycle::internal;
use crate::transport::connection::CodexAppServerConnection;

const STATE: &str = "state_5.sqlite";
const GOALS: &str = "goals_1.sqlite";

/// The databases this process opened. A reconnect or config reload cannot
/// retarget the process's thread store, including when the login changes.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Launch {
    home: PathBuf,
    state: EntryIdentity,
    goals: EntryIdentity,
}

impl std::fmt::Debug for Launch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Launch")
            .field("state", &self.state)
            .field("goals", &self.goals)
            .finish_non_exhaustive()
    }
}

impl Launch {
    fn read(home: PathBuf) -> io::Result<Self> {
        let held = HeldFolder::open_stored(&home, &home)?;
        let state = regular_file(&home.join(STATE))?;
        let goals = regular_file(&home.join(GOALS))?;
        held.require_named_entry(&home)?;
        Ok(Self { home, state, goals })
    }

    /// Open the process's original thread index, refusing a replacement.
    pub(crate) fn state<T>(
        &self,
        write: bool,
        operation: impl FnOnce(&mut Connection) -> io::Result<T>,
    ) -> io::Result<T> {
        access(
            &self.home,
            Path::new(STATE),
            Some(self.state),
            write,
            operation,
        )
    }

    /// Open the process's original goals database, refusing a replacement.
    pub(crate) fn goals<T>(
        &self,
        write: bool,
        operation: impl FnOnce(&mut Connection) -> io::Result<T>,
    ) -> io::Result<T> {
        access(
            &self.home,
            Path::new(GOALS),
            Some(self.goals),
            write,
            operation,
        )
    }
}

/// The effective environment and provider-side working directory at launch.
#[derive(Clone)]
pub(super) struct Inputs {
    cwd: PathBuf,
    override_path: Option<String>,
    user_home: Option<PathBuf>,
}

impl Inputs {
    /// Capture the effective environment after composing the actual child.
    pub(super) fn of(process: &CodexProcessLaunch) -> Self {
        let rules = if process.distribution.is_some() {
            PathRules::Posix
        } else {
            PathRules::NATIVE
        };
        let path = rules
            .environment_value(&process.environment, "CODEX_SQLITE_HOME")
            .map(str::trim)
            .filter(|path| !path.is_empty());
        let user_home = path
            .filter(|path| process.distribution.is_none() && Path::new(path).starts_with("~"))
            .and_then(|_| {
                rules.environment_value(&process.environment, rules.home_environment_name())
            })
            .filter(|home| !home.is_empty())
            .map(PathBuf::from);
        Self {
            cwd: process.working_folder.clone(),
            override_path: path.map(str::to_owned),
            user_home,
        }
    }

    fn environment_home(&self, service: &CodexService) -> io::Result<PathBuf> {
        let Some(path) = self.override_path.as_deref() else {
            return Ok(service.home().codex_home.clone());
        };
        let cwd = self.cwd.to_str().ok_or_else(invalid)?;
        if let Some(guest) = &service.dependencies().guest {
            let selected = PathRules::Posix.join(cwd, path);
            return Ok(guest.host_path(Path::new(&selected)));
        }
        // Codex expands a leading ~ component against the child's login
        // home before resolving the result against its launch directory.
        let expanded;
        let path = if let Ok(rest) = Path::new(path).strip_prefix("~") {
            let home = self
                .user_home
                .as_deref()
                .or_else(|| service.dependencies().personal_home.native_home())
                .ok_or_else(invalid)?;
            expanded = home.join(rest);
            expanded.to_str().ok_or_else(invalid)?
        } else {
            path
        };
        Ok(PathBuf::from(resolve_path_against(cwd, path)?))
    }

    /// Resolve during the initial handshake, before handing over an account.
    /// Failure leaves database operations unavailable for this process. Ordinary
    /// service requests can still run without direct local database access.
    pub(super) async fn bind(
        self,
        service: &CodexService,
        connection: &CodexAppServerConnection,
    ) -> Option<Launch> {
        if service.home().kind == CodexHomeKind::CapabilityRead {
            service.remember_preview(self);
            return None;
        }
        if service.kind() != CodexServiceKind::Account {
            return None;
        }
        let selected = async {
            let home = self.configured_home(service, connection).await?;
            run_on_blocking_thread(move || Launch::read(home))
                .await
                .map_err(internal)
        };
        match selected.await {
            Ok(launch) => Some(launch),
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "Codex did not confirm its launch databases"
                );
                None
            }
        }
    }

    // Startup includes trusted project layers from the process directory.
    // config/read already applies exact managed settings to that same snapshot.
    async fn configured_home(
        &self,
        service: &CodexService,
        connection: &CodexAppServerConnection,
    ) -> Result<PathBuf, DriverError> {
        #[derive(Deserialize)]
        struct Config {
            sqlite_home: Option<String>,
        }
        if self.cwd.to_str().is_none() {
            return Err(internal(invalid()));
        }
        let config = read_codex_config::<Config>(connection, Some(&self.cwd), false)
            .await?
            .config;
        let Some(path) = config.sqlite_home else {
            return self.environment_home(service).map_err(internal);
        };
        let guest = service.dependencies().guest.as_ref();
        let rules = if guest.is_some() {
            PathRules::Posix
        } else {
            PathRules::NATIVE
        };
        if !rules.is_absolute(&path) {
            return Err(internal(invalid()));
        }
        Ok(match guest {
            Some(guest) => guest.host_path(Path::new(&path)),
            None => PathBuf::from(path),
        })
    }
}

/// Refuse an unconfirmed launch or a replaced connection. Never reread
/// mutable configuration to locate a running account's databases.
pub(crate) fn bound(
    service: &CodexService,
    connection: &CodexAppServerConnection,
) -> Result<Launch, DriverError> {
    let selected = service.sqlite_launch().ok_or_else(|| internal(invalid()))?;
    if !service.is_current_connection(connection) {
        return Err(internal(invalid()));
    }
    Ok(selected)
}

/// The preview starts on a new empty folder with `CODEX_SQLITE_HOME` withheld.
/// Require both files created by that startup under the held private home.
/// A system setting or managed requirement can redirect even an empty home.
pub(crate) async fn check_preview(
    service: &CodexService,
    connection: &CodexAppServerConnection,
    expected: &Path,
) -> Result<(), DriverError> {
    let inputs = service
        .preview_inputs()
        .ok_or_else(|| internal(invalid()))?;
    if service.home().kind != CodexHomeKind::CapabilityRead
        || service.home().codex_home != expected
        || inputs.configured_home(service, connection).await? != expected
    {
        return Err(internal(invalid()));
    }
    let home = expected.to_owned();
    run_on_blocking_thread(move || Launch::read(home))
        .await
        .map_err(internal)?;
    if !service.is_current_connection(connection) {
        return Err(internal(invalid()));
    }
    Ok(())
}

// Closing another handle can release SQLite's process-wide locks.
fn regular_file(path: &Path) -> io::Result<EntryIdentity> {
    let entry = entry_identity(path)?;
    if !entry.metadata.is_file() {
        return Err(invalid());
    }
    let facts = file_facts(path)?;
    if entry.identity != facts.identity || facts.link_count != 1 {
        return Err(invalid());
    }
    Ok(entry.identity)
}

/// Read images from `CODEX_HOME`, refusing a missing or replaced image database.
pub(crate) fn images<T>(
    home: &Path,
    operation: impl FnOnce(&mut Connection) -> io::Result<T>,
) -> io::Result<T> {
    let path = Path::new("rollout-images").join("images_1.sqlite");
    access(home, &path, None, false, operation)
}

fn access<T>(
    home: &Path,
    relative: &Path,
    expected: Option<EntryIdentity>,
    write: bool,
    operation: impl FnOnce(&mut Connection) -> io::Result<T>,
) -> io::Result<T> {
    let path = home.join(relative);
    let directory = path.parent().ok_or_else(invalid)?;
    let folder = HeldFolder::open_stored(home, directory)?;
    let identify = || {
        folder.require_named_entry(directory)?;
        for suffix in ["-journal", "-wal", "-shm"] {
            let mut name = path.as_os_str().to_os_string();
            name.push(suffix);
            match regular_file(Path::new(&name)) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        regular_file(&path)
    };
    let identity = identify()?;
    if expected.is_some_and(|bound| bound != identity) {
        return Err(invalid());
    }
    let access = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let mut connection =
        Connection::open_with_flags(&path, access | OpenFlags::SQLITE_OPEN_NOFOLLOW)
            .map_err(io::Error::other)?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(io::Error::other)?;
    connection.set_prepared_statement_cache_capacity(4);
    connection
        .execute_batch("PRAGMA trusted_schema=OFF; PRAGMA cache_size=-1024;")
        .map_err(io::Error::other)?;
    if identify()? != identity {
        return Err(invalid());
    }
    let result = operation(&mut connection)?;
    drop(connection);
    if identify()? != identity {
        return Err(invalid());
    }
    Ok(result)
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
