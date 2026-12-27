//! The origin index includes child frames for listing and clearing. An unpartitioned key
//! identifies the profile that can export the origin's unpartitioned storage.

use std::borrow::Cow;
use std::sync::Mutex;

use serde::Serialize;
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, json_list_binding, nullable_text_binding, text_binding,
};

use super::secondary::Baseline;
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
    Secondary(String, Mutex<Baseline>),
}

impl Profile {
    /// The identity belongs to the actual profile, independent of its sandbox mode.
    pub(crate) fn background(keep: bool, secondary: bool) -> Self {
        if secondary {
            Self::Secondary(mint_uuid_v7().to_string(), Mutex::default())
        } else if keep {
            Self::Shared
        } else {
            Self::Ephemeral(mint_uuid_v7().to_string())
        }
    }

    /// A temporary profile is only eligible to return verified changes to its seed.
    pub(crate) fn secondary(&self) -> Option<&Mutex<Baseline>> {
        match self {
            Self::Secondary(_, baseline) => Some(baseline),
            Self::Desktop | Self::Shared | Self::Ephemeral(_) => None,
        }
    }

    fn id(&self) -> &str {
        match self {
            Self::Desktop => "desktop",
            Self::Shared => "shared",
            Self::Ephemeral(id) | Self::Secondary(id, _) => id,
        }
    }
}

/// One committed web origin. A third-party frame cannot authorize a top-level overwrite.
#[derive(Clone, PartialEq, Eq, Hash, Serialize)]
pub(crate) struct Visit {
    /// No URL paths, credentials or queries are retained.
    pub(crate) origin: SiteOrigin,
    /// Chromium reports an unpartitioned key for a first-party document.
    pub(crate) first_party: bool,
    /// Keep partitioned keys for removal only, never for exporting unpartitioned data.
    pub(crate) partition: Option<String>,
}

/// The authority held when committed storage is indexed.
pub(crate) enum VisitSource<'a> {
    /// The profile is still current.
    Current(&'a Profile),
    /// A previously committed desktop write can only return through its original partition.
    DesktopCopy(&'a ClientUuid),
    /// Keep clear evidence without granting export rights.
    Accounting,
}

impl Store {
    /// A missing or discarded Chrome profile cannot supply an empty snapshot for old visits.
    pub(crate) async fn discard_shared_profile(&self) -> Result<()> {
        self.writer
            .write(vec![
                super::statement("DELETE FROM preview_cookie_copies"),
                WriteStatement {
                    sql: Cow::Borrowed(
                        "UPDATE preview_origins SET storage_owner=NULL
                     WHERE storage_owner=@shared",
                    ),
                    bindings: StatementBindings::Named(vec![text_binding(
                        "@shared",
                        Profile::Shared.id(),
                    )]),
                    expected_row_count: None,
                },
            ])
            .await?;
        Ok(())
    }

    /// Settle unchanged as well as changed visits before refreshing a secondary.
    pub(crate) async fn settled(&self, profile: &Profile) -> Result<()> {
        self.writer.write(vec![WriteStatement {
            sql: Cow::Borrowed(
                "UPDATE preview_origins SET secondary_writer=NULL WHERE secondary_writer=@profile",
            ),
            bindings: StatementBindings::Named(vec![text_binding("@profile", profile.id())]),
            expected_row_count: None,
        }]).await?;
        Ok(())
    }

    /// A secondary visit leaves the persistent owner intact until the copy succeeds.
    pub(crate) async fn visit(&self, source: VisitSource<'_>, origins: &[Visit]) -> Result<()> {
        if origins.is_empty() {
            return Ok(());
        }
        let (owner, secondary, partition) = match source {
            VisitSource::Current(profile) if profile.secondary().is_some() => {
                (None, Some(profile.id()), None)
            }
            VisitSource::Current(profile) => (Some(profile.id()), None, None),
            VisitSource::DesktopCopy(id) => (None, None, Some(id.as_str())),
            VisitSource::Accounting => (None, None, None),
        };
        self.writer
            .write(vec![
                WriteStatement {
                    sql: Cow::Borrowed(
                        "INSERT INTO preview_origins(
                            origin,visited_at,storage_owner,secondary_writer,desktop_copy)
                         SELECT value->>'origin',@at,
                                CASE WHEN value->>'first_party' THEN @owner END,
                                CASE WHEN value->>'first_party' THEN @secondary END,
                                (value->>'first_party') AND EXISTS(
                                    SELECT 1 FROM preview_desktop WHERE partition_id=@partition)
                         FROM json_each(@origins) WHERE true
                         ON CONFLICT(origin) DO UPDATE SET visited_at=excluded.visited_at,
                            storage_owner=coalesce(excluded.storage_owner,storage_owner),
                            secondary_writer=coalesce(excluded.secondary_writer,secondary_writer),
                            desktop_copy=desktop_copy OR excluded.desktop_copy",
                    ),
                    bindings: StatementBindings::Named(vec![
                        text_binding("@at", WireInstant::now().as_str()),
                        json_list_binding("@origins", &origins),
                        nullable_text_binding("@owner", owner),
                        nullable_text_binding("@secondary", secondary),
                        nullable_text_binding("@partition", partition),
                    ]),
                    expected_row_count: None,
                },
                WriteStatement {
                    sql: Cow::Borrowed(
                        "INSERT OR IGNORE INTO preview_partitions(storage_key,origin)
                         SELECT value->>'partition',value->>'origin' FROM json_each(@origins)
                         WHERE value->>'partition' IS NOT NULL",
                    ),
                    bindings: StatementBindings::Named(vec![json_list_binding(
                        "@origins", &origins,
                    )]),
                    expected_row_count: None,
                },
            ])
            .await?;
        Ok(())
    }

    pub(super) async fn partitions(&self, origins: &[String]) -> Result<Vec<String>> {
        let origins = serde_json::to_string(origins)?;
        self.pool
            .read(ReadLength::Short, move |connection| -> Result<_> {
                let mut statement = connection.prepare(
                    "SELECT storage_key FROM preview_partitions
                 WHERE origin IN (SELECT value FROM json_each(?1))",
                )?;
                let mut rows = statement.query([origins])?;
                let mut keys = Vec::new();
                while let Some(row) = rows.next()? {
                    keys.push(row.get(0)?);
                }
                Ok(keys)
            })
            .await
    }

    pub(super) async fn visits(&self, profile: Option<&Profile>) -> Result<Visits> {
        let owner = profile.map(|profile| profile.id().to_owned());
        self.pool
            .read(ReadLength::Short, move |connection| -> Result<_> {
                let mut statement = connection.prepare(
                    "SELECT origin,visited_at FROM preview_origins
                     WHERE (?1 IS NULL OR storage_owner=?1 OR secondary_writer=?1
                               OR (?1='desktop' AND desktop_copy))
                     ORDER BY visited_at DESC",
                )?;
                let mut rows = statement.query([owner])?;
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

    /// Only a visit can make a temporary copy eligible to return. Keep that marker until the
    /// sandbox is settled because an open tab can keep writing after a sign-in closes.
    pub(super) async fn transferred(
        &self,
        visits: &Visits,
        source: &Profile,
        target: &Profile,
    ) -> Result<()> {
        if target.secondary().is_some() || visits.is_empty() {
            return Ok(());
        }
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(
                    "UPDATE preview_origins SET storage_owner=@target,
                    desktop_copy=(@source='desktop')
                 WHERE (storage_owner=@source OR secondary_writer=@source
                     OR (@source='desktop' AND desktop_copy))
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
