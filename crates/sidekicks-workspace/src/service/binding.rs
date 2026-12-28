//! Admission and the guarded insert for a session's first workspace, including an imported one.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use rusqlite::named_params;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::{
    ExecutionMode, RepoMountId, VcsType, WorkspaceId, WorkspaceState,
};
use sidekicks_contracts::session::directory::SessionRequestHead;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::transfer::SessionTransferId;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, place_value, text_binding,
};
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};

use super::checkout::owner_bindings;
use super::{
    AttachedMount, BIND_WORKSPACE_SQL, WorkspaceBindTarget, WorkspaceService,
    WorkspaceServiceError, new_workspace_id, prelude, root_mismatch,
};
use crate::event_emitter::{EmitWorkspaceEventInput, binding_draft};
use crate::git::diff::checkout_head;
use crate::git::process::GitRunner;
use crate::git::process::hosting::{GitHosting, HostingError};
use crate::git::turn_snapshot::source::CheckoutSource;
use crate::git::worktree::creation::fork::ForkWorktree;
use crate::git::worktree::occupancy::FolderWriteHold;
use crate::git::worktree::uncommitted::has_uncommitted_work;
use crate::repo::errors::RepoRefusal;
use crate::trust_envelope::{AdmittedExecutionRoot, same_location};

/// A workspace ready to enter the same transaction as its imported session.
/// Keep the folder hold alive until the append settles.
pub struct ImportBinding {
    /// The workspace's event and the insert that must precede it.
    pub append: (SessionEventDraft, SessionEventLinkage),
    _hold: FolderWriteHold,
}

#[derive(Clone, Copy)]
pub(super) enum Arrival<'a> {
    Pending,
    Prepared(Option<&'a ForkWorktree>),
}

pub(super) struct PendingBinding {
    pub(super) workspace_id: WorkspaceId,
    pub(super) insert: WriteStatement,
    pub(super) hold: FolderWriteHold,
}

fn request_refusal(message: &'static str) -> DomainError {
    DomainError::new(message, RefusalCode::GitActionUnavailable)
        .with_detail(serde_json::json!({ "fallbackAction": message }))
}

fn host_failure(error: HostingError) -> DomainError {
    request_refusal("Couldn’t verify the request · Open the latest review").with_source(error)
}

/// Recheck the actual checkout before the first run can use it. Never switch a personal
/// checkout or let its uncommitted edits obscure the selected revision.
pub(crate) async fn verify_reviewed_checkout(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    mode: ExecutionMode,
    expected: &GitObjectId,
) -> Result<(), DomainError> {
    let unreadable = || request_refusal("Couldn’t check the working folder");
    let head = checkout_head(git, place, root)
        .await
        .map_err(|error| unreadable().with_source(error))?;
    if head.as_ref() != Some(expected) {
        return Err(request_refusal("Checkout differs · Choose a new worktree"));
    }
    if mode == ExecutionMode::BoundRoot
        && has_uncommitted_work(git, place, root)
            .await
            .map_err(|error| unreadable().with_source(error))?
    {
        return Err(request_refusal(
            "Uncommitted changes · Choose a new worktree",
        ));
    }
    Ok(())
}

// Whether the session holds the managed mount.
const SELECT_MANAGED_FOLDER_HOLD_SQL: &str = "SELECT EXISTS (SELECT 1 FROM managed_folder_holds
  WHERE repo_mount_id = @repo_mount_id AND session_id = @session_id AND state = @state)";

impl WorkspaceService {
    // Whether the session holds the managed mount.
    pub(super) async fn holds_managed_mount(
        &self,
        session_id: SessionId,
        repo_mount_id: RepoMountId,
        state: &'static str,
    ) -> Result<bool, WorkspaceServiceError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(SELECT_MANAGED_FOLDER_HOLD_SQL)?
                    .query_row(
                        named_params! {
                            "@session_id": session_id.text().as_str(),
                            "@state": state,
                            "@repo_mount_id": repo_mount_id.text().as_str(),
                        },
                        |row| row.get(0),
                    )?)
            })
            .await
    }

    /// Recheck the target repository, permanent request, viewer and head both at creation
    /// and before first use, even when the commit is already in the local checkout.
    async fn request_host<'a>(
        &'a self,
        mount: &'a AttachedMount,
        folder: &'a Path,
        expected: &SessionRequestHead,
    ) -> Result<GitHosting<'a>, DomainError> {
        let mismatch = || request_refusal("Open the request’s repository");
        if mount.vcs_type != VcsType::Git || mount.managed_session_id.is_some() {
            return Err(mismatch());
        }
        let host = GitHosting::for_request(
            &self.resolver.git,
            mount.place.as_ref(),
            folder,
            &self.reads,
            &expected.request,
        )
        .await
        .map_err(host_failure)?;
        host.comparison_remote()
            .await
            .map_err(|error| mismatch().with_source(error))?;
        let (head, context) = host
            .reviewed_head(expected.request.number)
            .await
            .map_err(host_failure)?;
        if head != expected.head_commit_id
            || context.request_id != expected.review_context.request_id
            || context.viewer_id != expected.review_context.viewer_id
        {
            return Err(request_refusal(
                "Request or account changed · Open the latest review",
            ));
        }
        Ok(host)
    }

    /// Check the host's permanent request and viewer identities before recording a create.
    /// Refuse a stale review or an unsuitable existing checkout without consuming the draft.
    pub async fn verify_request_head(
        &self,
        repo_mount_id: RepoMountId,
        mode: ExecutionMode,
        expected: &SessionRequestHead,
    ) -> Result<(), WorkspaceServiceError> {
        let mount = self.require_attached_mount(repo_mount_id).await?;
        let (_, folder) = self.resolve_binding(&mount, None, false).await?;
        self.request_host(&mount, &folder, expected).await?;
        if mode == ExecutionMode::BoundRoot {
            verify_reviewed_checkout(
                &self.resolver.git,
                mount.place.as_ref(),
                &folder,
                mode,
                &expected.head_commit_id,
            )
            .await?;
        }
        Ok(())
    }

    /// Resolve the live head again when the first run actually prepares its workspace.
    /// Fetch only the reverified head, including commits from forks.
    pub(crate) async fn load_request_head(
        &self,
        repo_mount_id: RepoMountId,
        expected: &SessionRequestHead,
    ) -> Result<(), WorkspaceServiceError> {
        let mount = self.require_attached_mount(repo_mount_id).await?;
        let (_, folder) = self.resolve_binding(&mount, None, false).await?;
        self.request_host(&mount, &folder, expected)
            .await?
            .ensure_objects(&[&expected.head_commit_id])
            .await
            .map_err(host_failure)?;
        Ok(())
    }

    /// The folder a new session would bind on this mount, using the attached
    /// checkout when no directory is named. Fails if the mount or folder is unavailable.
    pub async fn check_binding(
        &self,
        repo_mount_id: RepoMountId,
        directory: Option<&Path>,
    ) -> Result<PathBuf, WorkspaceServiceError> {
        let mount = self.require_attached_mount(repo_mount_id).await?;
        let (_, path) = self.resolve_binding(&mount, directory, false).await?;
        Ok(path)
    }

    /// Reusing an earlier run's folder requires the same attached mount and the same
    /// checkout on its disk. Refuse a replacement even if it occupies the same path.
    pub async fn check_recorded_binding(
        &self,
        repo_mount_id: RepoMountId,
        place: Option<&Place>,
        source: &CheckoutSource,
    ) -> Result<(), WorkspaceServiceError> {
        let mount = self.require_attached_mount(repo_mount_id).await?;
        if mount.place.as_ref() != place {
            return Err(root_mismatch().into());
        }
        source
            .verify_bound(&self.resolver.git, place)
            .await
            .map_err(|error| {
                if CheckoutSource::is_mismatch(&error) {
                    root_mismatch().into()
                } else {
                    WorkspaceServiceError::Folder(error)
                }
            })
    }

    // A linked checkout can have a different root from the main repository.
    async fn resolve_binding(
        &self,
        mount: &AttachedMount,
        directory: Option<&Path>,
        prepared: bool,
    ) -> Result<(AdmittedExecutionRoot, PathBuf), WorkspaceServiceError> {
        let picked = directory.unwrap_or(&mount.local_path);
        let admitted = self
            .admit_on_healthy_mount(mount, picked, None, prepared)
            .await?;
        let root = if directory.is_some() {
            admitted.execution_root.clone()
        } else {
            admitted.checkout_root.clone()
        };
        Ok((admitted, root))
    }

    /// Admit an imported project's working folder before the session exists. The ordinary bind
    /// guard checks that the session and mount exist inside the write that creates both rows.
    pub async fn bind_import(
        &self,
        session_id: SessionId,
        repo_mount_id: RepoMountId,
        directory: &Path,
    ) -> Result<ImportBinding, WorkspaceServiceError> {
        let mount = self.require_attached_mount(repo_mount_id).await?;
        if mount.managed_session_id.is_some() {
            return Err(RepoRefusal::MountManaged { repo_mount_id }.into());
        }
        self.incoming(&mount, session_id, directory, Arrival::Pending)
            .await
    }

    /// Admit a transferred session. Publish an incoming checkout before this binding in
    /// the same transaction. A returning session leaves its previous workspace as history.
    /// Refuse a managed folder the session does not hold or a changed reservation.
    pub async fn bind_transfer(
        &self,
        session_id: SessionId,
        repo_mount_id: RepoMountId,
        directory: &Path,
        tree: Option<&ForkWorktree>,
        preflight_head: Option<&SessionRequestHead>,
    ) -> Result<ImportBinding, WorkspaceServiceError> {
        let mount = self.require_attached_mount(repo_mount_id).await?;
        if mount.managed_session_id.is_some()
            && (directory != mount.canonical_root
                || !self
                    .holds_managed_mount(session_id, repo_mount_id, "reserved")
                    .await?)
        {
            return Err(RepoRefusal::MountManaged { repo_mount_id }.into());
        }
        if let Some(head) = preflight_head {
            let (admitted, _) = self.resolve_binding(&mount, Some(directory), true).await?;
            self.request_host(&mount, &admitted.checkout_root, head)
                .await?;
            verify_reviewed_checkout(
                &self.resolver.git,
                mount.place.as_ref(),
                &admitted.checkout_root,
                ExecutionMode::BoundRoot,
                &head.head_commit_id,
            )
            .await?;
        }
        let mut binding = self
            .incoming(&mount, session_id, directory, Arrival::Prepared(tree))
            .await?;
        binding.append.1.transactional_prelude.insert(
            0,
            WriteStatement {
                sql: Cow::Borrowed(
                    "UPDATE workspaces SET state = @archived, updated_at = @now
                WHERE session_id = @session_id AND state <> @archived AND workflow_run_id IS NULL",
                ),
                bindings: StatementBindings::Named(vec![
                    text_binding("@archived", <&'static str>::from(WorkspaceState::Archived)),
                    text_binding("@now", WireInstant::now().as_str()),
                    text_binding("@session_id", session_id.text().as_str()),
                ]),
                expected_row_count: None,
            },
        );
        if mount.managed_session_id.is_some() {
            binding.append.1.transactional_prelude.splice(1..1, [
                WriteStatement {
                    sql: Cow::Borrowed("UPDATE managed_folder_holds SET state = 'retained'
                         WHERE session_id = @session_id AND state = 'current'"),
                    bindings: StatementBindings::Named(vec![text_binding("@session_id", session_id.text().as_str())]),
                    expected_row_count: None,
                },
                WriteStatement {
                    sql: Cow::Borrowed("UPDATE managed_folder_holds SET state = 'current'
                         WHERE session_id = @session_id AND repo_mount_id = @mount AND state = 'reserved'"),
                    bindings: StatementBindings::Named(vec![
                        text_binding("@session_id", session_id.text().as_str()),
                        text_binding("@mount", repo_mount_id.text().as_str()),
                    ]),
                    expected_row_count: Some(1),
                },
            ]);
        }
        Ok(binding)
    }

    async fn incoming(
        &self,
        mount: &AttachedMount,
        session_id: SessionId,
        directory: &Path,
        arrival: Arrival<'_>,
    ) -> Result<ImportBinding, WorkspaceServiceError> {
        let repo_mount_id = mount.id;
        let target = WorkspaceBindTarget {
            session_id,
            repo_mount_id,
            execution_mode: ExecutionMode::BoundRoot,
            named_folder: Some(directory),
            workflow_run_id: None,
        };
        let binding = self.prepare_binding(mount, &target, arrival).await?;
        let event = binding_draft(
            matches!(arrival, Arrival::Prepared(_)),
            EmitWorkspaceEventInput {
                session_id,
                workspace_id: binding.workspace_id,
                repo_mount_id: Some(repo_mount_id),
                actor: None,
            },
        )
        .map_err(WorkspaceServiceError::Append)?;
        Ok(ImportBinding {
            append: (event, prelude(binding.insert)),
            _hold: binding.hold,
        })
    }

    pub(super) async fn prepare_binding(
        &self,
        mount: &AttachedMount,
        target: &WorkspaceBindTarget<'_>,
        arrival: Arrival<'_>,
    ) -> Result<PendingBinding, WorkspaceServiceError> {
        let WorkspaceBindTarget {
            session_id,
            repo_mount_id,
            execution_mode,
            named_folder,
            workflow_run_id,
        } = *target;
        let prepared = matches!(arrival, Arrival::Prepared(_));
        let (admitted, bound_root) = self.resolve_binding(mount, named_folder, prepared).await?;
        let place = mount.place.as_ref();
        let owner = self
            .bound_checkout(mount.id, place, &admitted.checkout_root, None)
            .await?;
        // A wait must not turn the chosen folder into a different checkout.
        // The insert compares the same owner again in the write transaction.
        let written = self
            .occupancy
            .hold_folder_for_write(&self.resolver.git, place, &admitted.checkout_root)
            .await
            .map_err(WorkspaceServiceError::Folder)?;
        let (current, _) = self.resolve_binding(mount, named_folder, prepared).await?;
        if !same_location(place, &current.checkout_root, &admitted.checkout_root)
            || !same_location(place, &current.execution_root, &admitted.execution_root)
        {
            return Err(super::root_mismatch().into());
        }
        let verified = self
            .bound_checkout(
                mount.id,
                place,
                &current.checkout_root,
                owner.as_ref().map(|item| item.id),
            )
            .await?;
        if owner.as_ref().map(|item| &item.registration)
            != verified.as_ref().map(|item| &item.registration)
        {
            return Err(super::root_mismatch().into());
        }
        let owner = if let Arrival::Prepared(Some(tree)) = arrival {
            if owner.is_some() {
                return Err(root_mismatch().into());
            }
            tree.require_current(&self.resolver.git)
                .await
                .map_err(|error| WorkspaceServiceError::Folder(std::io::Error::other(error)))?;
            Some(
                tree.transfer_owner(session_id, repo_mount_id, &current.checkout_root)
                    .ok_or_else(root_mismatch)?,
            )
        } else {
            verified
        };
        let workspace_id = new_workspace_id();
        let workflow_run_text = workflow_run_id.map(|workflow_run_id| workflow_run_id.text());
        let mut bindings = Vec::from(owner_bindings(owner.as_ref()));
        bindings.extend([
            (Cow::Borrowed("@prepared"), i64::from(prepared).into()),
            text_binding("@mount_root", &mount.canonical_root.to_string_lossy()),
            text_binding("@local_path", &mount.local_path.to_string_lossy()),
            (Cow::Borrowed("@place"), place_value(place)),
            nullable_text_binding(
                "@common",
                mount
                    .common_folder_anchor
                    .as_deref()
                    .map(Path::to_string_lossy)
                    .as_deref(),
            ),
            text_binding("@id", workspace_id.text().as_str()),
            text_binding("@session_id", session_id.text().as_str()),
            text_binding("@repo_mount_id", repo_mount_id.text().as_str()),
            text_binding("@execution_mode", <&'static str>::from(execution_mode)),
            text_binding("@bound_root", &bound_root.to_string_lossy()),
            text_binding("@checkout_root", &admitted.checkout_root.to_string_lossy()),
            nullable_text_binding(
                "@workflow_run_id",
                workflow_run_text.as_ref().map(UuidText::as_str),
            ),
            text_binding("@now", WireInstant::now().as_str()),
        ]);
        let insert = WriteStatement {
            sql: Cow::Borrowed(BIND_WORKSPACE_SQL.as_str()),
            bindings: StatementBindings::Named(bindings),
            expected_row_count: Some(1),
        };
        Ok(PendingBinding {
            workspace_id,
            insert,
            hold: written,
        })
    }
}

// A plain project normally admits only its root. A received workspace owns a direct
// child selected by the receiver. Later preparations require that same stored binding.
// The caller still resolves the child on its own disk to reject redirection.
pub(super) fn received_folder(
    mount: &AttachedMount,
    folder: &Path,
    row: Option<&super::WorkspaceRow>,
    prepared: bool,
) -> bool {
    if mount.vcs_type != VcsType::None || folder.parent() != Some(mount.canonical_root.as_path()) {
        return false;
    }
    let Some(name) = folder.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if !name
        .strip_prefix("session-")
        .is_some_and(|id| SessionTransferId::new(id).is_ok())
    {
        return false;
    }
    prepared
        || row.is_some_and(|row| {
            let Ok(metadata) = serde_json::from_str::<serde_json::Value>(&row.metadata) else {
                return false;
            };
            metadata[super::BOUND_ROOT_METADATA_PATH.split_at(2).1]
                .as_str()
                .map(Path::new)
                == Some(folder)
        })
}
