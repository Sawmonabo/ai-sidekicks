//! A run's checkout: where it works, the checkout that holds that folder, and the place, mount and
//! mount lineage of the repository it was mounted from, read from its execution context. A chat's
//! own folder writes no context, so a chat's run reads none here.

use std::collections::HashSet;
use std::path::PathBuf;

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::{RepoMountId, RepoMountState, WorkspaceState};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_store::database::stored_column::{place_column, text_column};
use sidekicks_workflow::runs::ownership::command_placement;
use sidekicks_workspace::git::diff::branch::recorded_base;
use sidekicks_workspace::git::turn_snapshot::capture::CheckoutCaptureInput;
use sidekicks_workspace::git::turn_snapshot::retention::RunContextKey;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::working_folder::{
    WorkingFolderReadError, read_held_chat_folder, read_working_folder,
};

use super::read::read_helper_lead;

/// The run's checkout, place, mount and lineage, and its branch context for a review.
pub const RUN_CHECKOUT_STATEMENT_CAPACITY: usize = 2;

// The run's checkout and the place, mount and lineage of the repository it was mounted from, by its
// execution context, whatever the mount's state.
const SELECT_RUN_CHECKOUT_SQL: &str = "SELECT context.execution_root, context.checkout_root,
       context.git_common_dir, coalesce(context.worktree_id, context.bound_worktree_id),
       context.checkout_identity, mount.place, mount.id, mount.lineage_id
  FROM run_execution_contexts AS context
  JOIN workspaces AS workspace ON workspace.id = context.workspace_id
  JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
 WHERE context.run_id = @run_id";

// A bound folder can be inside a worktree on another mount of the same repository.
const SELECT_REVIEW_BASE_SQL: &str = "SELECT branch.base_branch, branch.head_branch,
       context.bound_worktree_id IS NOT NULL
  FROM run_execution_contexts AS context
  JOIN branch_contexts AS branch ON branch.id = context.branch_context_id
   AND branch.workspace_id = context.workspace_id AND branch.worktree_id IS context.worktree_id
  JOIN workspaces AS workspace ON workspace.id = context.workspace_id
   AND workspace.session_id = context.session_id AND workspace.workflow_run_id IS NULL
  JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
 WHERE context.run_id = @run_id AND context.session_id = @session_id
   AND context.released_at IS NULL AND context.git_common_dir IS NOT NULL
   AND workspace.state = @ready AND mount.state = @attached";

/// Where a run works and the place git runs for.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RunCheckout {
    /// The paths and original registration of the admitted checkout.
    pub source: CheckoutSource,
    /// Where git runs for the repository, `None` on macOS and Linux.
    pub place: Option<Place>,
    /// The mount the checkout is on, which a command window records.
    pub repo_mount_id: RepoMountId,
    /// That mount's lineage, which the checkout's capture folder is named for.
    pub lineage_id: RepoMountId,
}

impl RunCheckout {
    /// The same checkout supplies both command images and turn snapshots.
    pub fn capture(
        &self,
        owner_folder: PathBuf,
        captured_at: jiff::Timestamp,
    ) -> CheckoutCaptureInput {
        CheckoutCaptureInput {
            owner_folder,
            source: self.source.clone(),
            lineage_id: self.lineage_id,
            captured_at,
        }
    }
}

/// Looks up the session that still owns this workflow run under its folder hold.
/// A deleted run has no owner. Fails on a database or session ID error.
pub fn read_workflow_run_session(
    reader: &Connection,
    run: WorkflowRunId,
    definition: WorkflowDefinitionId,
) -> rusqlite::Result<Option<SessionId>> {
    reader
        .prepare_cached(
            "SELECT run.session_id FROM workflow_runs AS run
             JOIN workflow_versions AS version ON version.id = run.workflow_version_id
             WHERE run.id = ?1 AND version.definition_id = ?2",
        )?
        .query_row([run.text().as_str(), definition.text().as_str()], |row| {
            text_column(row, 0, |text| SessionId::new(&text))
        })
        .optional()
}

/// The checkout the run `run_key` names works in, an agent run's or a workflow run's, `None` for a
/// run with no execution context. Fails as SQLite does, or when a stored place does not read.
pub fn read_run_checkout(
    reader: &Connection,
    run_key: RunContextKey,
) -> rusqlite::Result<Option<RunCheckout>> {
    reader
        .prepare_cached(SELECT_RUN_CHECKOUT_SQL)?
        .query_row(named_params! { "@run_id": run_key.to_string() }, |row| {
            Ok(RunCheckout {
                source: CheckoutSource::read(row, 0)?,
                place: place_column(row, 5)?,
                repo_mount_id: text_column(row, 6, |text| RepoMountId::new(&text))?,
                lineage_id: text_column(row, 7, |text| RepoMountId::new(&text))?,
            })
        })
        .optional()
}

/// Read the admitted Git checkout and its recorded base in one snapshot. Returns none
/// outside a live project run and fails on a database or stored checkout error.
pub(crate) fn read_review_checkout(
    reader: &Connection,
    session_id: SessionId,
    run_id: RunId,
) -> rusqlite::Result<Option<(RunCheckout, Option<String>)>> {
    let snapshot = reader.unchecked_transaction()?;
    let context = snapshot
        .prepare_cached(SELECT_REVIEW_BASE_SQL)?
        .query_row(
            named_params! {
                "@run_id": run_id.text().as_str(),
                "@session_id": session_id.text().as_str(),
                "@ready": <&'static str>::from(WorkspaceState::Ready),
                "@attached": <&'static str>::from(RepoMountState::Attached),
            },
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((base, head, bound_tree)) = context else {
        return Ok(None);
    };
    let Some(checkout) = read_run_checkout(&snapshot, run_id.into())? else {
        return Ok(None);
    };
    let (base, head) = if bound_tree {
        let Some(branches) = checkout.source.read_owner_branches(
            &snapshot,
            checkout.repo_mount_id,
            checkout.place.as_ref(),
        )?
        else {
            return Ok(None);
        };
        branches
    } else {
        (base, head)
    };
    snapshot.commit()?;
    Ok(Some((checkout, recorded_base(base, &head))))
}

/// The execution context or, for a chat without one, its managed checkout. Commands from
/// workflow steps and commands from agents capture the same tree in either kind of session.
pub fn read_command_checkout(
    reader: &Connection,
    session_id: SessionId,
    run: RunContextKey,
) -> Result<Option<RunCheckout>, WorkingFolderReadError> {
    if let Some(checkout) = read_run_checkout(reader, run)? {
        return Ok(Some(checkout));
    }
    let folder = match command_placement(reader, session_id, run)? {
        Some(placement) => match placement.chat_mount_id {
            Some(mount) => read_held_chat_folder(reader, &session_id, mount)?,
            // A private workflow must never acquire the session's current repository.
            None => return Ok(None),
        },
        None => read_working_folder(reader, &session_id)?,
    };
    Ok(
        match (folder.shape, folder.working_folder, folder.repository) {
            (SessionShape::Chat, Some(working_folder), Some(repository)) => Some(RunCheckout {
                source: CheckoutSource::unbound_git(&working_folder),
                place: folder.place,
                repo_mount_id: repository.repo_mount_id,
                lineage_id: repository.lineage_id,
            }),
            _ => None,
        },
    )
}

/// A native helper can share the process of its parent, including a separate agent.
/// An independent run must supply its own checkout even in the same session.
pub(crate) fn uses_checkout(
    reader: &Connection,
    caller: RunId,
    owner: RunId,
    selected: &RunCheckout,
) -> rusqlite::Result<bool> {
    Ok(
        checkout_owner(reader, caller, Some(owner))?.is_some_and(|(run, own)| {
            run == owner || own.is_some_and(|own| own.accepts(selected, false))
        }),
    )
}

/// Find the run that supplied the execution context, stopping at a known owner
/// or a run dispatched independently. Only native helpers inherit a checkout.
/// A cycle returns no owner. Fails on an unreadable checkout or parent.
pub fn checkout_owner(
    reader: &Connection,
    mut run: RunId,
    owner: Option<RunId>,
) -> rusqlite::Result<Option<(RunId, Option<RunCheckout>)>> {
    let mut seen = HashSet::new();
    while Some(run) != owner {
        if !seen.insert(run) {
            return Ok(None);
        }
        if let Some(own) = read_run_checkout(reader, run.into())? {
            return Ok(Some((run, Some(own))));
        }
        let Some(parent) = read_helper_lead(reader, &run)? else {
            break;
        };
        run = parent;
    }
    Ok(Some((run, None)))
}

impl RunCheckout {
    /// Compares an admission against the original captured checkout and its place.
    pub(crate) fn accepts(&self, original: &RunCheckout, opening: bool) -> bool {
        self.place == original.place
            && self.repo_mount_id == original.repo_mount_id
            && self.lineage_id == original.lineage_id
            && self.source.accepts(&original.source, opening)
    }
}
