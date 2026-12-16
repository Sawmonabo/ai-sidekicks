//! A mount's health without the time of the probe, read from the session's last health event.

use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::repo::mount::{RepoMountHealth, RepoMountId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::stored_column::{StoredJsonFault, text_column};

use super::MountHealthReadError;

static SELECT_LAST_LOGGED_HEALTH_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT payload -> '$.health'
   FROM session_events
  WHERE session_id = @session_id AND type = '{}'
    AND json_extract(payload, '$.repoMountId') = @repo_mount_id
  ORDER BY sequence DESC
  LIMIT 1",
        SessionEventType::RepoMountHealthChanged.as_str()
    )
});

/// A mount root's health without its instant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RootVerdict {
    /// The root holds the repository the mount was attached as.
    Healthy,
    /// The root cannot be reached.
    Unreachable,
    /// The root holds another repository, or none.
    IdentityMismatch {
        /// Whether git still answers for the root.
        is_repository: bool,
    },
}

impl RootVerdict {
    /// The verdict of `health`.
    pub(crate) fn of(health: &RepoMountHealth) -> Self {
        match health {
            RepoMountHealth::Healthy { .. } => Self::Healthy,
            RepoMountHealth::Unreachable { .. } => Self::Unreachable,
            RepoMountHealth::IdentityMismatch { is_repository, .. } => Self::IdentityMismatch {
                is_repository: *is_repository,
            },
        }
    }
}

/// The verdict each of `sessions` last read in its log for the mount, the assumed one where it
/// read none. Fails as the read or a stored payload does.
pub(super) fn read_logged_verdicts(
    connection: &Connection,
    repo_mount_id: RepoMountId,
    sessions: &[SessionId],
) -> Result<Vec<(SessionId, RootVerdict)>, MountHealthReadError> {
    let mut statement = connection.prepare_cached(&SELECT_LAST_LOGGED_HEALTH_SQL)?;
    let repo_mount_id = repo_mount_id.text();
    sessions
        .iter()
        .map(|session_id| {
            let logged = statement
                .query_row(
                    named_params! {
                        "@session_id": session_id.text().as_str(),
                        "@repo_mount_id": repo_mount_id.as_str(),
                    },
                    |row| {
                        let health = text_column(row, 0, |text| {
                            serde_json::from_str::<RepoMountHealth>(&text)
                                .map_err(StoredJsonFault::from)
                        })?;
                        Ok(RootVerdict::of(&health))
                    },
                )
                .optional()?;
            Ok((*session_id, logged.unwrap_or(RootVerdict::Healthy)))
        })
        .collect()
}
