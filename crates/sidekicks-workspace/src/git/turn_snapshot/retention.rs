//! What deleting one run's snapshot refs needs besides the service: the run context key and row it
//! reads, the snapshot ref listing parser, and the absence probe.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_platforms::is_path_gone;
use uuid::Uuid;

/// The key of one run's execution context row: an agent run's id or a workflow run's id. It
/// writes as the UUID's lowercase hyphenated text, so it is a safe ref path component.
#[derive(
    serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord,
)]
pub struct RunContextKey(Uuid);

impl RunContextKey {
    /// Reclaim files use only the spelling emitted for a daemon-minted run.
    /// Other UUID spellings remain valid as input to a run lookup.
    pub(super) fn from_mark_name(name: &str) -> Option<Self> {
        let id = RunId::new(name).ok()?;
        let run = Self::from(id);
        (run.0.get_version_num() == 7 && id.text().as_str() == name).then_some(run)
    }
}

impl fmt::Display for RunContextKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0.hyphenated(), formatter)
    }
}

/// Reads a key back from the text its `Display` writes, a UUID in any of the forms
/// [`Uuid::parse_str`] reads. Fails for text that is no UUID.
impl FromStr for RunContextKey {
    type Err = uuid::Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(text).map(Self)
    }
}

impl From<RunId> for RunContextKey {
    fn from(run_id: RunId) -> Self {
        Self(run_id.into())
    }
}

impl From<WorkflowRunId> for RunContextKey {
    fn from(workflow_run_id: WorkflowRunId) -> Self {
        Self(workflow_run_id.into())
    }
}

/// One run's context row as the prune reads it by its `RunContextKey`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunContextRow {
    /// The repository's common git folder, recorded when the run's context was made, which outlives
    /// the run's execution root.
    pub(crate) git_common_dir: Option<PathBuf>,
    /// When the run ended; `None` while it has not, which keeps its refs.
    pub(crate) released_at: Option<WireInstant>,
    /// The lineage of the run's workspace's mount, which its capture folder is named for.
    pub(crate) lineage_id: RepoMountId,
}

/// One `<object id> <ref name>` line of a snapshot ref listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SnapshotRefListingEntry {
    /// The object the ref named when listed.
    pub(crate) object_id: GitObjectId,
    /// The ref's full name.
    pub(crate) snapshot_ref: String,
}

/// Keeps the well-formed `<object id> <ref name>` lines of `listing` whose name starts with
/// `expected_prefix`. This judges the name git reported; `--no-deref` at deletion governs what it
/// resolves to. A bad line is dropped, not refused, so it cannot strand the refs beside it.
pub(crate) fn parse_snapshot_ref_listing(
    listing: &[u8],
    expected_prefix: &str,
) -> Vec<SnapshotRefListingEntry> {
    String::from_utf8_lossy(listing)
        .split('\n')
        .filter_map(|line| parse_snapshot_ref_line(line, expected_prefix))
        .collect()
}

impl RunContextRow {
    /// A plain run borrows no repository objects. Its own store is its common folder.
    pub(crate) fn common_folder(&self, owner: &Path) -> PathBuf {
        self.git_common_dir
            .clone()
            .unwrap_or_else(|| super::capture_folder::plain_capture_folder(owner, self.lineage_id))
    }
}

/// One `<object id> <ref name>` line of a snapshot ref listing, `None` when it is malformed or the
/// name does not start with `expected_prefix`.
pub(crate) fn parse_snapshot_ref_line(
    line: &str,
    expected_prefix: &str,
) -> Option<SnapshotRefListingEntry> {
    let (object_id, snapshot_ref) = line.split_once(' ')?;
    if !snapshot_ref.starts_with(expected_prefix) {
        return None;
    }
    Some(SnapshotRefListingEntry {
        object_id: GitObjectId::new(object_id.to_owned())?,
        snapshot_ref: snapshot_ref.to_owned(),
    })
}

/// Whether `path` is provably absent: only a missing entry or a file where a folder was expected
/// counts, so any other failure answers `false`, and the prune reads the folder as unusable.
pub(crate) async fn is_path_provably_absent(
    git: &crate::git::process::GitRunner,
    place: Option<&sidekicks_contracts::place::Place>,
    path: &Path,
) -> bool {
    if crate::wsl::distribution_place(place).is_some() {
        return matches!(crate::wsl::entry_kind(git, place, path).await, Ok(None));
    }
    tokio::fs::metadata(path)
        .await
        .is_err_and(|failure| is_path_gone(&failure))
}
