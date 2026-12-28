//! The host's last successful Linux installation in each distribution. Guest processes never
//! open this database, and the installation registry does not keep its writer alive at shutdown.

use std::borrow::Cow;
use std::io;
use std::sync::Weak;

use futures::future::BoxFuture;
use rusqlite::OptionalExtension as _;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::session::controls::events::{SessionNotice, SessionNoticePostedPayload};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_platforms::wsl::{Availability, InstalledRuntime, RuntimeStore};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::schema::SchemaPart;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{closed_word, place_column, text_column};
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::log_service::EventLogService;
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventLinkage,
};
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use sidekicks_store::events::session::version::SESSION_EVENT_VERSION;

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
    /// Records a successful installation.
    pub(crate) writer: Weak<DatabaseWriter>,
    /// Publishes each failure in the transcript of the sessions it stops.
    pub(crate) events: Weak<EventLogService>,
    /// A damaged transcript cannot take new notices.
    pub(crate) damage: Weak<DamagedFromSequenceReader>,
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
                        .query_row([place.distro.as_str()], installed_runtime)
                        .optional()?;
                    Ok::<_, ReadError>(row)
                })
                .await
                .map_err(io::Error::other)
        })
    }

    fn report(&self, change: Availability) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(async move {
            let damage = self.damage.upgrade().ok_or_else(closing)?;
            // Select stale rows at write time. A retired launch can already have
            // queued its first installation without any row visible to a reader.
            let mut cleanup = Vec::new();
            if let Availability::Inventory(places) = &change {
                let names = places
                    .iter()
                    .map(|place| place.distro.as_str())
                    .collect::<Vec<_>>();
                let names = serde_json::to_string(&names).map_err(io::Error::other)?;
                cleanup.push(WriteStatement {
                    sql: Cow::Borrowed(
                        "DELETE FROM wsl_runtimes
                         WHERE distro NOT IN (SELECT value FROM json_each(@installed))",
                    ),
                    bindings: StatementBindings::Named(vec![text_binding("@installed", &names)]),
                    expected_row_count: None,
                });
            }
            let (notices, occurred_at) = self
                .pool
                .upgrade()
                .ok_or_else(closing)?
                .read(ReadLength::Short, move |reader| {
                    // A delayed outage notice belongs only to sessions that existed
                    // when launches stopped. Both instants use stored UTC milliseconds.
                    let outage = match &change {
                        Availability::NotAnswering { since } => Some(since),
                        Availability::Inventory(_) | Availability::RestartFailed { .. } => None,
                    };
                    let mut sessions = reader.prepare(
                        "SELECT id, place FROM sessions WHERE place IS NOT NULL
                         AND state NOT IN ('closed','purgeRequested')
                         AND (?1 IS NULL OR created_at <= ?1)",
                    )?;
                    let mut already_removed = reader.prepare(
                        "SELECT EXISTS(SELECT 1 FROM session_events WHERE session_id=?1
                         AND type='session.notice.posted' AND CASE WHEN json_valid(payload)
                         THEN json_extract(payload,'$.kind')='distributionRemoved' END)",
                    )?;
                    let mut rows = sessions.query([outage.map(WireInstant::as_str)])?;
                    let mut notices = Vec::new();
                    while let Some(row) = rows.next()? {
                        let Some(Place::Wsl(place)) = place_column(row, 1)? else {
                            continue;
                        };
                        let session_id = text_column(row, 0, |id| SessionId::new(&id))?;
                        if damage(&session_id).is_some() {
                            continue;
                        }
                        let notice = match &change {
                            Availability::Inventory(places) => {
                                if places.contains(&place)
                                    || already_removed
                                        .query_row([session_id.text().as_str()], |row| {
                                            row.get::<_, bool>(0)
                                        })?
                                {
                                    continue;
                                }
                                SessionNotice::DistributionRemoved {
                                    session_id,
                                    distro: place.distro,
                                }
                            }
                            Availability::NotAnswering { .. } => {
                                SessionNotice::WslNotAnswering { session_id }
                            }
                            Availability::RestartFailed {
                                place: failed,
                                error,
                            } => {
                                if place != *failed {
                                    continue;
                                }
                                SessionNotice::DistributionRestartFailed {
                                    session_id,
                                    distro: place.distro,
                                    error: error.clone(),
                                }
                            }
                        };
                        notices.push((session_id, notice));
                    }
                    Ok::<_, ReadError>((notices, outage.cloned()))
                })
                .await
                .map_err(io::Error::other)?;
            if notices.is_empty() {
                if !cleanup.is_empty() {
                    self.writer
                        .upgrade()
                        .ok_or_else(closing)?
                        .write(cleanup)
                        .await
                        .map_err(io::Error::other)?;
                }
                return Ok(());
            }
            let events = SessionEventAppender::new(
                self.events.upgrade().ok_or_else(closing)?,
                SESSION_EVENT_VERSION.clone(),
            );
            // One commit for all affected transcripts and the inventory change.
            // A failed report can be retried without duplicating a partial delivery.
            let mut appends = Vec::with_capacity(notices.len());
            for (session, notice) in notices {
                let event =
                    SessionEvent::SessionNoticePosted(SessionNoticePostedPayload::Notice(notice));
                let draft =
                    SessionEventDraft::of_session(session, &event).map_err(io::Error::other)?;
                let linkage = SessionEventLinkage {
                    occurred_at: occurred_at.clone(),
                    transactional_prelude: std::mem::take(&mut cleanup),
                    ..SessionEventLinkage::default()
                };
                appends.push((draft, linkage));
            }
            events
                .append_together(appends)
                .await
                .map_err(io::Error::other)?;
            Ok(())
        })
    }

    fn record(&self, place: WslPlace, runtime: InstalledRuntime) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(async move {
            self.writer
                .upgrade()
                .ok_or_else(closing)?
                .write(vec![WriteStatement {
                    sql: Cow::Borrowed(
                        "INSERT INTO wsl_runtimes (distro, version, digest, home)
                           VALUES (@distro, @version, @digest, @home)
                         ON CONFLICT(distro) DO UPDATE SET
                           version = excluded.version, digest = excluded.digest,
                           home = excluded.home",
                    ),
                    bindings: StatementBindings::Named(vec![
                        text_binding("@distro", place.distro.as_str()),
                        text_binding("@version", runtime.version.as_str()),
                        text_binding("@digest", runtime.digest.as_str()),
                        text_binding("@home", &runtime.home),
                    ]),
                    expected_row_count: None,
                }])
                .await
                .map_err(io::Error::other)?;
            Ok(())
        })
    }
}

/// Reads an installation's version, digest and guest home in that order.
pub(super) fn installed_runtime(row: &rusqlite::Row<'_>) -> rusqlite::Result<InstalledRuntime> {
    Ok(InstalledRuntime {
        version: text_column(row, 0, closed_word)?,
        digest: text_column(row, 1, closed_word)?,
        home: row.get(2)?,
    })
}
