//! What live trees and put-backs under way hold in a repository: the folders live worktree rows
//! stand at, the records put-backs are making and the branches either is on. A kept copy's stale
//! record removal and a put-back's undo read them, so neither takes another tree's record or
//! branch. A branch is claimed only in its own repository, known by its git common folder: another
//! repository's branch of the same name is another branch.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::worktree::lifecycle::RemovedWorktreeId;
use sidekicks_store::database::statement::place_value;
use sidekicks_store::database::stored_column::text_column;

use super::copies::Desktop;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};

use crate::folder::canonical_path::canonical_folder_path;
use crate::git::worktree::reads::common_folder_of_record;
use crate::git::worktree::rows::live_worktree_state_predicate;
use crate::row_guards::COMMON_DIR_METADATA_PATH;
use crate::trust_envelope::components_equal;

// Each live tree's folder and branch, with the common folder its mount records, `NULL` for a mount
// that records none.
static SELECT_LIVE_TREES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT wt.fs_root, wt.branch_name, json_extract(mount.metadata, '{}')
  FROM worktrees AS wt JOIN repo_mounts AS mount ON mount.id = wt.repo_mount_id
 WHERE mount.place IS ? AND {}",
        COMMON_DIR_METADATA_PATH,
        live_worktree_state_predicate("wt")
    )
});

const SELECT_RESTORING_RECORDS_SQL: &str = "SELECT restoring_record, restoring_branch, kept.id
  FROM removed_worktrees AS kept JOIN repo_mounts AS mount ON mount.id = kept.mount_id
 WHERE mount.place IS ? AND restoring_record IS NOT NULL";

/// Why the claims could not be read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum KeptCopyClaimsReadError {
    /// A claimed folder could not be resolved on its own disk.
    #[error("a claimed worktree folder could not be resolved")]
    Resolve(#[source] std::io::Error),
    /// The distribution lost its connection to the database owner.
    #[error("the worktree claims could not be read from Windows")]
    Disconnected(#[from] std::io::Error),
    /// The read did not reach the database.
    #[error("the claims of live trees and put-backs did not reach the database")]
    Pool(#[from] DatabaseReadError),
    /// The rows could not be read.
    #[error("the claims of live trees and put-backs could not be read")]
    Database(#[from] rusqlite::Error),
}

// A live tree as its row stands.
#[derive(Serialize, Deserialize)]
struct LiveTreeClaim {
    folder: PathBuf,
    branch: String,
    common_folder: Option<PathBuf>,
}

// A put-back under way: the record it is making and the branch it makes, when it makes one.
#[derive(Serialize, Deserialize)]
struct RestoringClaim {
    id: RemovedWorktreeId,
    record: PathBuf,
    branch: Option<String>,
}

/// What live trees and put-backs under way hold, read from the database each time it is asked, so
/// a kept copy never removes another tree's record or branch, one claimed since included.
pub(crate) enum KeptCopyClaims {
    /// Read native checkout and restore claims from the local database.
    Database(Arc<DatabaseReadPool>),
    /// Ask the Windows owner for the claims in this distribution.
    Windows(Desktop),
}

/// The two lists a branch check must read in the same snapshot.
#[derive(Serialize, Deserialize)]
pub(crate) struct Claims {
    live: Vec<LiveTreeClaim>,
    restoring: Vec<RestoringClaim>,
}

impl KeptCopyClaims {
    /// The claims as `reads` holds them whenever asked.
    pub(crate) fn new(reads: Arc<DatabaseReadPool>) -> Self {
        Self::Database(reads)
    }

    /// Whether a live worktree row names this checkout, including through another spelling
    /// of a parent. Fails on a database read or a failed resolution on this disk.
    pub(crate) async fn is_live_tree_at(
        &self,
        folder: &Path,
    ) -> Result<bool, KeptCopyClaimsReadError> {
        let live = self.snapshot().await?.live;
        if live
            .iter()
            .any(|tree| components_equal(&tree.folder, folder))
        {
            return Ok(true);
        }
        let key = canonical_folder_path(folder)
            .await
            .map_err(KeptCopyClaimsReadError::Resolve)?;
        for tree in live {
            let candidate = canonical_folder_path(&tree.folder)
                .await
                .map_err(KeptCopyClaimsReadError::Resolve)?;
            if candidate == key {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether a put-back mark other than `except` names this record. Compares aliases
    /// on the disk holding the repository. Fails on a database or path resolution error.
    pub(crate) async fn is_record_being_restored(
        &self,
        record: &Path,
        except: Option<RemovedWorktreeId>,
    ) -> Result<bool, KeptCopyClaimsReadError> {
        let key = record_key(record).await?;
        for claim in self.snapshot().await?.restoring {
            if except == Some(claim.id) {
                continue;
            }
            let other = record_key(&claim.record).await?;
            if components_equal(&key, &other) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether, in the repository whose git common folder is `common_folder`, a live worktree row
    /// is on `branch` or a put-back other than the one making `record_folder` is making it, both
    /// read when asked in one read transaction, so a put-back that finishes meanwhile is seen as
    /// one or the other. A live tree whose mount records no common folder may be in this
    /// repository, so it claims. Fails with the pool's or SQLite's failure.
    pub(crate) async fn is_branch_claimed(
        &self,
        branch: &str,
        common_folder: &Path,
        record_folder: &Path,
    ) -> Result<bool, KeptCopyClaimsReadError> {
        let is_this_repository = |claim_common_folder: Option<&Path>| {
            claim_common_folder.is_none_or(|claim| components_equal(claim, common_folder))
        };
        let Claims {
            live: live_trees,
            restoring,
        } = self.snapshot().await?;
        let is_live_tree_on = live_trees
            .iter()
            .filter(|tree| tree.branch == branch)
            .any(|tree| is_this_repository(tree.common_folder.as_deref()));
        Ok(is_live_tree_on
            || restoring
                .iter()
                .filter(|claim| {
                    claim.branch.as_deref() == Some(branch)
                        && !components_equal(&claim.record, record_folder)
                })
                .any(|claim| is_this_repository(common_folder_of_record(&claim.record))))
    }

    async fn snapshot(&self) -> Result<Claims, KeptCopyClaimsReadError> {
        match self {
            Self::Windows(desktop) => Ok(desktop.claims().await?),
            Self::Database(reads) => read_claims(reads, crate::wsl::native_place()).await,
        }
    }
}

// Resolve the directory of records, never a link occupying the record name itself.
async fn record_key(record: &Path) -> Result<PathBuf, KeptCopyClaimsReadError> {
    let Some((parent, name)) = record.parent().zip(record.file_name()) else {
        return Err(KeptCopyClaimsReadError::Resolve(std::io::Error::other(
            "a Git record is missing its name",
        )));
    };
    let root = canonical_folder_path(parent)
        .await
        .map_err(KeptCopyClaimsReadError::Resolve)?;
    Ok(root.join(name))
}

/// Reads the claims for a single filesystem in one transaction, including concurrent put-backs.
pub(crate) async fn read_claims(
    reads: &DatabaseReadPool,
    place: Option<Place>,
) -> Result<Claims, KeptCopyClaimsReadError> {
    reads
        .read(ReadLength::Short, move |connection| {
            let snapshot = connection.unchecked_transaction()?;
            let claims = Claims {
                live: query_live_trees(&snapshot, place.as_ref())?,
                restoring: query_restoring(&snapshot, place.as_ref())?,
            };
            snapshot.commit()?;
            Ok(claims)
        })
        .await
}

// The live trees, with the common folder each one's mount records.
fn query_live_trees(
    connection: &Connection,
    place: Option<&Place>,
) -> rusqlite::Result<Vec<LiveTreeClaim>> {
    connection
        .prepare_cached(SELECT_LIVE_TREES_SQL.as_str())?
        .query_map([place_value(place)], |row| {
            Ok(LiveTreeClaim {
                folder: PathBuf::from(row.get::<_, String>(0)?),
                branch: row.get(1)?,
                common_folder: row.get::<_, Option<String>>(2)?.map(PathBuf::from),
            })
        })?
        .collect()
}

// The put-backs under way.
fn query_restoring(
    connection: &Connection,
    place: Option<&Place>,
) -> rusqlite::Result<Vec<RestoringClaim>> {
    connection
        .prepare_cached(SELECT_RESTORING_RECORDS_SQL)?
        .query_map([place_value(place)], |row| {
            Ok(RestoringClaim {
                id: text_column(row, 2, |text| RemovedWorktreeId::new(&text))?,
                record: PathBuf::from(row.get::<_, String>(0)?),
                branch: row.get(1)?,
            })
        })?
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use rusqlite::params;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::writer::test_file::TestDatabase;
    use sidekicks_store::events::log_service::test_fixture::open_log;

    use super::KeptCopyClaims;
    use crate::git::worktree::schema::schema_parts;
    use crate::test_rows::project_and_mount_rows;

    const READ_STATEMENT_CAPACITY: usize = 4;

    // Kills the claims answered from a read taken when the reader was made, which lets a put-back
    // delete a branch another put-back marked since.
    #[tokio::test]
    async fn a_put_back_s_mark_made_after_the_claims_are_made_is_seen() {
        let database = TestDatabase::new(schema_parts());
        // Opening the log makes the database's tables.
        let _log = open_log(&database, None).await;
        let connection = database.reader();
        for row in project_and_mount_rows("mount", None) {
            connection
                .execute_batch(&row)
                .expect("the project and its mount are stored");
        }
        let claims = KeptCopyClaims::new(Arc::new(DatabaseReadPool::new(
            database.path(),
            READ_STATEMENT_CAPACITY,
        )));
        let common_folder = Path::new("/repos/app/.git");
        let own_record = Path::new("/repos/app/.git/worktrees/own");
        assert!(
            !claims
                .is_branch_claimed("fix", common_folder, own_record)
                .await
                .expect("the claims read")
        );

        connection
            .execute(
                "INSERT INTO removed_worktrees (id, original_worktree_id, mount_id, \
                 project_id, created_by_session_id, \
                 worktree_name, original_path, kept_path, branch, base_ref, restoring_to, \
                 restoring_record, restoring_branch, restoring_branch_commit) \
                 VALUES (?3, 'tree', 'mount', 'mount', 'session', 'fix', '/trees/fix', \
                 '/kept/fix', 'fix', 'main', '/trees/fix', ?1, 'fix', ?2)",
                params![
                    "/repos/app/.git/worktrees/other",
                    "0".repeat(40),
                    mint_uuid_v7().to_string()
                ],
            )
            .expect("another put-back marks the branch");

        assert!(
            claims
                .is_branch_claimed("fix", common_folder, own_record)
                .await
                .expect("the claims read"),
            "the mark made since is seen"
        );
    }
}
