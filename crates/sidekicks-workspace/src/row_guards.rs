//! The keys the workspace and repository mount services keep in their rows' `metadata`, the probe
//! of a root's reachability, and the checks those services run against their rows: a root that
//! names one complete location, the one mode rule of a chat's managed mount, a write that expects
//! to change one row, and the stored `lastError` read back.

use std::error::Error;
use std::path::Path;

use serde_json::Value;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::{ExecutionMode, VcsType, WorkspaceId};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_platforms::PathRules;
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_store::database::stored_column::{StoredJsonFault, parse_stored_json_object};
use sidekicks_store::events::session::appender::SessionEventEmitError;

use crate::errors::{
    WorkspaceRefusal, WorkspaceServiceInvariantError, WorkspaceServiceInvariantKind,
};
use crate::git::process::GitRunner;
use crate::projector::FilesystemPathProbe;
use crate::service::{AttachedMount, WorkspaceServiceError};
use crate::wsl::{Request, Work};

/// The JSON path in `repo_mounts.metadata` of the mount's identity anchor: the git common folder,
/// each link resolved, that its attach recorded.
pub(crate) const COMMON_DIR_METADATA_PATH: &str = "$.commonDir";

/// The JSON path in `repo_mounts.metadata` of the first commit of the repository's history that
/// its attach recorded, which knows the repository after its folder moves; JSON `null` while it
/// had no commit.
pub(crate) const ROOT_COMMIT_METADATA_PATH: &str = "$.rootCommit";

/// The JSON path in `workspaces.metadata` of why a `rootLost` workspace's last preparation failed,
/// the one metadata key that reaches the wire.
pub(crate) const LAST_ERROR_METADATA_PATH: &str = "$.lastError";

/// A preparation records the selected tree or the one it is about to create.
/// A restart resumes that choice. Completion clears it.
pub(crate) const PREPARING_WORKTREE_METADATA_PATH: &str = "$.preparingWorktreeId";

/// Evidence of work applied to a new checkout. Survives adoption until stash release finishes.
pub(crate) const PENDING_CARRY_METADATA_PATH: &str = "$.pendingCarry";

/// The registered checkout, verified at admission. In a bound workspace this
/// is only the enclosing checkout. The mode determines whether the workspace
/// owns a provisioned branch context and may rebuild the tree.
pub(crate) const CHECKOUT_TREE_METADATA_PATH: &str = "$.checkoutWorktreeId";

/// The JSON path in `workspaces.metadata` of the folder the bind admitted, where a `boundRoot` run
/// works. The bind writes it and nothing clears it.
pub const BOUND_ROOT_METADATA_PATH: &str = "$.boundRoot";

/// The JSON path in `workspaces.metadata` of the top level of the working tree the workspace works
/// in now: the bound checkout's, or its worktree's once one is its execution root.
pub const CHECKOUT_ROOT_METADATA_PATH: &str = "$.checkoutRoot";

// The member name under the path's `$.`, so the key and its path are one fact.
const LAST_ERROR_METADATA_KEY: &str = LAST_ERROR_METADATA_PATH.split_at(2).1;

/// Whether `path` can be reached in `place` now, read on this computer: the folder opens for
/// listing, as running there needs, within the bounded read's ceiling, so a hung network folder
/// reads as unreachable. The instant is read first, so it is never newer than the observation it
/// stamps. The probe names `path` exactly as given, since the projector refuses a probe of any
/// other spelling.
pub(crate) async fn probe_filesystem_path(
    git: &GitRunner,
    path: &Path,
    place: Option<&Place>,
) -> FilesystemPathProbe {
    let checked_at = WireInstant::now();
    let checked = match place {
        Some(Place::Wsl(place)) => {
            git.guest_read(place, &Request(Work::Check(path.to_owned())))
                .await
        }
        _ => read_within_ceiling(path, |path| std::fs::read_dir(path).map(drop)).await,
    };
    let is_reachable = match checked {
        Ok(()) => true,
        // The failure is the verdict; its cause stays in the log for whoever looks into it.
        Err(error) => {
            tracing::debug!(
                error = &error as &(dyn Error + 'static),
                "a probed root could not be opened"
            );
            false
        }
    };
    FilesystemPathProbe {
        probed_path: path.to_path_buf(),
        probed_place: place.cloned(),
        is_reachable,
        checked_at,
    }
}

/// Refuses an execution root that would need the daemon's own state to become concrete: a
/// relative path, `~`, or a Windows root with no drive (`\repos\app`). Fails with
/// [`WorkspaceServiceInvariantKind::NonAbsoluteExecutionRoot`], whose message does not echo the
/// candidate.
pub fn assert_absolute_execution_root(
    candidate: &Path,
    workspace_id: WorkspaceId,
    place: Option<&Place>,
) -> Result<(), WorkspaceServiceInvariantError> {
    let rules = match place {
        Some(Place::Wsl(_)) => PathRules::Posix,
        _ => PathRules::NATIVE,
    };
    if rules.names_complete_location(&candidate.to_string_lossy()) {
        return Ok(());
    }
    Err(WorkspaceServiceInvariantError {
        message: "execution root does not name one complete location; the daemon would have to \
                  supply the missing piece from its own state"
            .to_owned(),
        kind: WorkspaceServiceInvariantKind::NonAbsoluteExecutionRoot,
        workspace_id: Some(workspace_id),
        source: None,
    })
}

/// Refuses a worktree on a chat's managed folder or a project without Git.
pub(crate) fn assert_mode_offered(
    execution_mode: ExecutionMode,
    mount: &AttachedMount,
) -> Result<(), WorkspaceRefusal> {
    match execution_mode {
        ExecutionMode::ProvisionedWorktree
            if mount.managed_session_id.is_some() || mount.vcs_type == VcsType::None =>
        {
            Err(WorkspaceRefusal::ModeUnsupported { execution_mode })
        }
        ExecutionMode::ProvisionedWorktree | ExecutionMode::BoundRoot => Ok(()),
    }
}

/// `appended`, an event append whose prelude's guarded statement expects one row, with a refusal of
/// that statement read as the row having moved: [`WorkspaceServiceError::Invariant`] of kind
/// [`WorkspaceServiceInvariantKind::IllegalStateTransition`], naming `moved_subject` (the row
/// that failed the guard, such as the repo mount for a bind's conditional insert) and keeping the
/// refusal as its cause. Any other failure passes through as [`WorkspaceServiceError::Append`].
pub(crate) fn expect_single_row_changed<Appended>(
    appended: Result<Appended, SessionEventEmitError>,
    workspace_id: WorkspaceId,
    attempted_action: &str,
    moved_subject: &str,
) -> Result<Appended, WorkspaceServiceError> {
    match appended {
        Ok(appended) => Ok(appended),
        Err(error) if error.refused_statement_index().is_some() => {
            Err(WorkspaceServiceInvariantError {
                message: format!(
                    "cannot {attempted_action} workspace \"{workspace_id}\": {moved_subject} left \
                     its expected state before the write committed"
                ),
                kind: WorkspaceServiceInvariantKind::IllegalStateTransition,
                workspace_id: Some(workspace_id),
                source: Some(Box::new(error)),
            }
            .into())
        }
        Err(error) => Err(WorkspaceServiceError::Append(error)),
    }
}

/// The `lastError` a workspace row's `metadata` holds, `None` when it holds none or a value that
/// is not text. Fails with [`StoredJsonFault`] when the blob is no JSON object: only SQLite's JSON
/// functions write it, so that is a corrupt row.
pub(crate) fn read_last_error(metadata: &str) -> Result<Option<String>, StoredJsonFault> {
    let members = parse_stored_json_object(metadata)?;
    Ok(members
        .get(LAST_ERROR_METADATA_KEY)
        .and_then(Value::as_str)
        .map(ToOwned::to_owned))
}
