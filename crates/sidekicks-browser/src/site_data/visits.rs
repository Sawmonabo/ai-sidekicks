//! The origin index includes child frames for listing and clearing. A top-level visit
//! identifies the profile that can export the origin's unpartitioned storage.

use std::borrow::Cow;

use serde::Serialize;
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, json_list_binding, nullable_text_binding, text_binding,
};

use crate::cdp::Result;
use crate::pages::Store;

pub(super) type Visits = Vec<(SiteOrigin, WireInstant)>;

/// Temporary identities expire with their connection, even after a crash or a failed carry.
pub(crate) enum Profile {
    /// Electron's Preview partition.
    Desktop,
    /// Chromium's saved profile.
    Shared,
    /// A primary browser running with persistence off.
    Ephemeral(String),
    /// A temporary copy for the other sandbox mode.
    Secondary(String),
}

impl Profile {
    /// The identity belongs to the actual profile, independent of its sandbox mode.
    pub(crate) fn background(keep: bool, secondary: bool) -> Self {
        if secondary {
            Self::Secondary(mint_uuid_v7().to_string())
        } else if keep {
            Self::Shared
        } else {
            Self::Ephemeral(mint_uuid_v7().to_string())
        }
    }

    fn id(&self) -> &str {
        match self {
            Self::Desktop => "desktop",
            Self::Shared => "shared",
            Self::Ephemeral(id) | Self::Secondary(id) => id,
        }
    }
}

/// One committed web origin. A third-party frame cannot authorize a top-level overwrite.
#[derive(Serialize)]
pub(crate) struct Visit {
    /// No URL paths, credentials or queries are retained.
    pub(crate) origin: SiteOrigin,
    /// Only the main document observes this origin as its own site.
    pub(crate) top_level: bool,
}

impl Visit {
    /// A committed sign-in document reported by its owning browser.
    pub(crate) fn top_level(origin: SiteOrigin) -> Self {
        Self {
            origin,
            top_level: true,
        }
    }
}

impl Store {
    /// A missing or discarded Chrome profile cannot supply an empty snapshot for old visits.
    pub(crate) async fn discard_shared_profile(&self) -> Result<()> {
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(
                    "UPDATE preview_origins SET storage_owner=NULL WHERE storage_owner=@shared",
                ),
                bindings: StatementBindings::Named(vec![text_binding(
                    "@shared",
                    Profile::Shared.id(),
                )]),
                expected_row_count: None,
            }])
            .await?;
        Ok(())
    }

    /// A secondary visit leaves the persistent owner intact until the copy succeeds.
    pub(crate) async fn visit(&self, profile: &Profile, origins: Vec<Visit>) -> Result<()> {
        if origins.is_empty() {
            return Ok(());
        }
        let secondary = matches!(profile, Profile::Secondary(_));
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(
                    "INSERT INTO preview_origins(origin,visited_at,storage_owner,secondary_writer)
                 SELECT value->>'origin',@at,
                        CASE WHEN value->>'top_level' THEN @owner END,
                        CASE WHEN value->>'top_level' THEN @secondary END
                 FROM json_each(@origins) WHERE true
                 ON CONFLICT(origin) DO UPDATE SET visited_at=excluded.visited_at,
                    storage_owner=coalesce(excluded.storage_owner,storage_owner),
                    secondary_writer=CASE WHEN excluded.storage_owner IS NULL
                        THEN coalesce(excluded.secondary_writer,secondary_writer) END",
                ),
                bindings: StatementBindings::Named(vec![
                    text_binding("@at", WireInstant::now().as_str()),
                    json_list_binding("@origins", &origins),
                    nullable_text_binding("@owner", (!secondary).then(|| profile.id())),
                    nullable_text_binding("@secondary", secondary.then(|| profile.id())),
                ]),
                expected_row_count: None,
            }])
            .await?;
        Ok(())
    }

    pub(super) async fn visits(
        &self,
        profile: Option<&Profile>,
        target: Option<&Profile>,
    ) -> Result<Visits> {
        let owner = profile.map(|profile| profile.id().to_owned());
        // Reopening a sign-in must not seed over this secondary's own pending edits.
        let pending = target.map(|profile| profile.id().to_owned());
        self.pool
            .read(ReadLength::Short, move |connection| -> Result<_> {
                let mut statement = connection.prepare(
                    "SELECT origin,visited_at FROM preview_origins
                     WHERE (?1 IS NULL OR storage_owner=?1 OR secondary_writer=?1)
                       AND (?2 IS NULL OR secondary_writer IS NOT ?2)
                     ORDER BY visited_at DESC",
                )?;
                let mut rows = statement.query([owner, pending])?;
                let mut visits = Vec::new();
                while let Some(row) = rows.next()? {
                    visits.push((
                        SiteOrigin::new(row.get(0)?).ok_or("Invalid saved origin.")?,
                        WireInstant::try_from(row.get::<_, String>(1)?)?,
                    ));
                }
                Ok(visits)
            })
            .await
    }

    /// A fresh sandbox copy alone cannot write back. Other handoffs commit together,
    /// provided no later visit or clear superseded the captured set.
    pub(super) async fn transferred(
        &self,
        visits: &Visits,
        source: &Profile,
        target: &Profile,
    ) -> Result<()> {
        if matches!(target, Profile::Secondary(_)) {
            return Ok(());
        }
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(
                    "UPDATE preview_origins SET storage_owner=@target, secondary_writer=NULL
                 WHERE (storage_owner=@source OR secondary_writer=@source)
                 AND (origin,visited_at) IN (
                     SELECT value->>0,value->>1 FROM json_each(@visits)
                 )",
                ),
                bindings: StatementBindings::Named(vec![
                    text_binding("@source", source.id()),
                    text_binding("@target", target.id()),
                    json_list_binding("@visits", visits),
                ]),
                expected_row_count: Some(visits.len()),
            }])
            .await?;
        Ok(())
    }
}
