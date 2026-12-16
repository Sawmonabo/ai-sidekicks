//! The host's last successful Linux installation in each distribution. Guest processes never
//! open this database, and the installation registry does not keep its writer alive at shutdown.

use std::borrow::Cow;
use std::io;
use std::sync::Weak;

use futures::future::BoxFuture;
use rusqlite::OptionalExtension as _;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::release_manifest::{ReleaseVersion, Sha256Hex};
use sidekicks_platforms::wsl::{InstalledRuntime, RuntimeStore};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::schema::SchemaPart;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::database::writer::DatabaseWriter;

/// One cached query by distribution name.
pub(crate) const RUNTIME_STATEMENT_CAPACITY: usize = 1;

/// One host row per installed distribution, independent of the sessions using it.
pub(crate) fn schema_part() -> SchemaPart {
    SchemaPart::new(
        "wsl_runtimes",
        "
CREATE TABLE wsl_runtimes (
  distro TEXT PRIMARY KEY NOT NULL,
  version TEXT NOT NULL,
  digest TEXT NOT NULL CHECK(length(digest) = 64),
  home TEXT NOT NULL
) STRICT;
",
    )
}

/// Database handles for the lifetime of the host.
pub(crate) struct Runtimes {
    /// Reads before the first launch after a start or an idle exit.
    pub(crate) pool: Weak<DatabaseReadPool>,
    /// Writes surrounding installation.
    pub(crate) writer: Weak<DatabaseWriter>,
}

#[derive(Debug, thiserror::Error)]
enum ReadError {
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
}

fn closing() -> io::Error {
    io::Error::other("the WSL runtime store is closing")
}

impl RuntimeStore for Runtimes {
    fn installed(&self, place: WslPlace) -> BoxFuture<'_, io::Result<Option<InstalledRuntime>>> {
        Box::pin(async move {
            self.pool
                .upgrade()
                .ok_or_else(closing)?
                .read(ReadLength::Short, move |connection| {
                    let mut statement = connection.prepare_cached(
                        "SELECT version, digest, home FROM wsl_runtimes WHERE distro = ?1",
                    )?;
                    let row = statement
                        .query_row([place.distro.as_str()], |row| {
                            Ok(InstalledRuntime {
                                version: text_column(row, 0, ReleaseVersion::new)?,
                                digest: text_column(row, 1, Sha256Hex::new)?,
                                home: row.get(2)?,
                            })
                        })
                        .optional()?;
                    Ok::<_, ReadError>(row)
                })
                .await
                .map_err(io::Error::other)
        })
    }

    fn record(
        &self,
        place: WslPlace,
        runtime: Option<InstalledRuntime>,
    ) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(async move {
            let mut bindings = vec![text_binding("@distro", place.distro.as_str())];
            let sql = if let Some(runtime) = runtime {
                bindings.extend([
                    text_binding("@version", runtime.version.as_str()),
                    text_binding("@digest", runtime.digest.as_str()),
                    text_binding("@home", &runtime.home),
                ]);
                "INSERT INTO wsl_runtimes (distro, version, digest, home)
                   VALUES (@distro, @version, @digest, @home)
                 ON CONFLICT(distro) DO UPDATE SET
                   version = excluded.version, digest = excluded.digest, home = excluded.home"
            } else {
                "DELETE FROM wsl_runtimes WHERE distro = @distro"
            };
            self.writer
                .upgrade()
                .ok_or_else(closing)?
                .write(vec![WriteStatement {
                    sql: Cow::Borrowed(sql),
                    bindings: StatementBindings::Named(bindings),
                    expected_row_count: None,
                }])
                .await
                .map_err(io::Error::other)?;
            Ok(())
        })
    }
}
