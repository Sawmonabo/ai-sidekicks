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

use super::process::CodexProcessLaunch;
use super::supervisor::CodexService;
use crate::config_read::{read_codex_config, read_codex_requirements};
use crate::lifecycle::internal;
use crate::transport::connection::CodexAppServerConnection;

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

/// Only the process input relevant to Codex's database selection. A daemon
/// rejoining a running service cannot use the next launch's login environment.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Launch {
    cwd: PathBuf,
    override_path: Option<String>,
}

impl std::fmt::Debug for Launch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Launch")
            .field("has_override", &self.override_path.is_some())
            .finish_non_exhaustive()
    }
}

impl Launch {
    /// Capture the effective environment after composing the actual child.
    pub(super) fn of(process: &CodexProcessLaunch) -> Self {
        let rules = if process.distribution.is_some() {
            PathRules::Posix
        } else {
            PathRules::NATIVE
        };
        Self {
            cwd: process.working_folder.clone(),
            override_path: rules
                .environment_value(&process.environment, "CODEX_SQLITE_HOME")
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(str::to_owned),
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
        Ok(PathBuf::from(resolve_path_against(cwd, path)?))
    }
}

/// Resolve the selected process's state and goal databases. Rollout image
/// storage always lives directly under the conversation home.
pub(crate) async fn home(
    service: &CodexService,
    connection: &CodexAppServerConnection,
) -> Result<PathBuf, DriverError> {
    #[derive(Deserialize)]
    struct Config {
        #[serde(alias = "sqliteHome")]
        sqlite_home: Option<String>,
    }
    let managed = read_codex_requirements::<Config>(connection)
        .await?
        .and_then(|config| config.sqlite_home);
    let configured = read_codex_config::<Config>(connection, None, false)
        .await?
        .config
        .sqlite_home;
    let guest = service.dependencies().guest.as_ref();
    let launch = service.sqlite_launch().ok_or_else(|| internal(invalid()))?;
    if !service.has_primary(connection) {
        return Err(internal(invalid()));
    }
    let Some(selected) = managed.or(configured) else {
        return launch.environment_home(service).map_err(internal);
    };
    let path = if selected.starts_with("file:") {
        let uri = url::Url::parse(&selected).map_err(internal)?;
        if uri.query().is_some() || uri.fragment().is_some() {
            return Err(internal(invalid()));
        }
        if guest.is_some() && uri.host_str().is_none() {
            PathBuf::from(
                percent_encoding::percent_decode_str(uri.path())
                    .decode_utf8()
                    .map_err(internal)?
                    .as_ref(),
            )
        } else {
            uri.to_file_path().map_err(|()| internal(invalid()))?
        }
    } else {
        PathBuf::from(selected)
    };
    let rules = if guest.is_some() {
        PathRules::Posix
    } else {
        PathRules::NATIVE
    };
    if !path.to_str().is_some_and(|text| rules.is_absolute(text)) {
        return Err(internal(invalid()));
    }
    Ok(match guest {
        Some(guest) => guest.host_path(&path),
        None => path,
    })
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

/// Hold the selected parent and recheck its single-link database before and after use.
pub(crate) fn access<T>(
    home: &Path,
    relative: &Path,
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
