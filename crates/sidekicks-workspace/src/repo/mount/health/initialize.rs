//! A plain project gains Git in place. The watcher and an explicit initialization share the
//! health pass's mount lock and the same identity write.

use std::borrow::Cow;
use std::path::Path;
use std::sync::LazyLock;

use sidekicks_contracts::repo::mount::{RepoMountId, RepoMountState, VcsType};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::writer::WriteError;

use super::{
    AttachedMount, MountHealthReadError, MountPassFailure, RepoMountHealthReprobe,
    read_attached_mount,
};
use crate::repo::errors::RepoRefusal;
use crate::repo::mount::SELECT_IDENTITY_HOLDER_SQL;
use crate::repo::root_resolver::{RepoRootResolver, has_visible_git_entry, require_unicode_path};
use crate::row_guards::{COMMON_DIR_METADATA_PATH, ROOT_COMMIT_METADATA_PATH};
use crate::service::root_mismatch;
use crate::trust_envelope::same_location;

// The first commit of an attached mount that recorded none, written only while it has none.
static RECORD_ROOT_COMMIT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE repo_mounts
    SET metadata = json_set(metadata, '{ROOT_COMMIT_METADATA_PATH}', @root_commit)
  WHERE id = @repo_mount_id AND state = '{}'
    AND json_extract(metadata, '{ROOT_COMMIT_METADATA_PATH}') IS NULL",
        <&'static str>::from(RepoMountState::Attached)
    )
});

static RECORD_GIT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE repo_mounts
    SET vcs_type = '{}', updated_at = @now,
        metadata = json_set(metadata, '{COMMON_DIR_METADATA_PATH}', @common_dir,
                            '{ROOT_COMMIT_METADATA_PATH}', @root_commit)
  WHERE id = @repo_mount_id AND state = '{}' AND vcs_type = '{}'
    AND canonical_root = @canonical_root
    AND NOT EXISTS ({})",
        <&'static str>::from(VcsType::Git),
        <&'static str>::from(RepoMountState::Attached),
        <&'static str>::from(VcsType::None),
        SELECT_IDENTITY_HOLDER_SQL.as_str(),
    )
});

/// Why initialization or adoption of a Git repository failed.
#[derive(Debug, thiserror::Error)]
pub enum GitInitializationError {
    /// The mount or Git refused the request.
    #[error(transparent)]
    Refused(#[from] RepoRefusal),
    /// The attached mount did not read.
    #[error(transparent)]
    Read(#[from] MountHealthReadError),
    /// The repository's identity could not be stored.
    #[error(transparent)]
    Write(#[from] WriteError),
}

impl From<GitInitializationError> for HandlerError {
    fn from(error: GitInitializationError) -> Self {
        match error {
            GitInitializationError::Refused(refusal) => Self::Refused(refusal.into()),
            fault @ (GitInitializationError::Read(_) | GitInitializationError::Write(_)) => {
                Self::Internal(Box::new(fault))
            }
        }
    }
}

impl RepoMountHealthReprobe {
    /// A live session switches to watching and fetching Git only after the identity is stored.
    pub fn on_git_added(&self) -> tokio::sync::broadcast::Receiver<RepoMountId> {
        self.git_changes.subscribe()
    }

    /// Records the first commit of a healthy project mount that recorded none, once its repository
    /// has one; a managed mount has no repository identity to keep.
    pub(super) async fn record_root_commit(
        &self,
        resolver: &RepoRootResolver,
        mount: &AttachedMount,
    ) -> Result<(), MountPassFailure> {
        if mount.has_root_commit || mount.common_dir_anchor.is_none() || self.stop.is_cancelled() {
            return Ok(());
        }
        let repo_mount_id = mount.id;
        let Some(root_commit) = resolver
            .read_root_commit(mount.place.as_ref(), &mount.canonical_root)
            .await
            .map_err(|source| MountPassFailure::RootCommitRead {
                repo_mount_id,
                source,
            })?
        else {
            return Ok(());
        };
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(RECORD_ROOT_COMMIT_SQL.as_str()),
                bindings: StatementBindings::Named(vec![
                    text_binding("@repo_mount_id", repo_mount_id.text().as_str()),
                    text_binding("@root_commit", &root_commit),
                ]),
                expected_row_count: None,
            }])
            .await
            .map(drop)
            .map_err(|source| MountPassFailure::RootCommitWrite {
                repo_mount_id,
                source,
            })
    }

    /// Initializes a plain project on request. The mount reads as Git before this returns.
    pub async fn initialize_git(
        &self,
        repo_mount_id: RepoMountId,
    ) -> Result<(), GitInitializationError> {
        let _hold = self.passes.acquire(repo_mount_id).await;
        let mount = self.read_for_git(repo_mount_id).await?;
        if mount.vcs_type == VcsType::Git {
            return Err(RepoRefusal::GitAlreadyInitialized.into());
        }
        // Re-resolve before writing. A replaced symlink or a new parent repository cannot
        // redirect the person's request, and Git must not reinitialize an existing repository.
        let root = &mount.canonical_root;
        let resolved = self
            .resolver
            .resolve_project_root(mount.place.as_ref(), root)
            .await?;
        if !same_location(mount.place.as_ref(), root, &resolved.canonical_root) {
            return Err(root_mismatch().into());
        }
        if let Some(common) = resolved.common_folder {
            self.record_git(&self.resolver, &mount, &common).await?;
            return Err(RepoRefusal::GitAlreadyInitialized.into());
        }
        self.resolver
            .initialize_git(mount.place.as_ref(), root)
            .await?;
        self.adopt_git(&self.resolver, &mount).await
    }

    async fn read_for_git(
        &self,
        repo_mount_id: RepoMountId,
    ) -> Result<AttachedMount, GitInitializationError> {
        let mount = self
            .reads
            .read(ReadLength::Short, move |reader| {
                read_attached_mount(reader, repo_mount_id)
            })
            .await?;
        mount.ok_or_else(|| RepoRefusal::MountNotFound { repo_mount_id }.into())
    }

    /// Checks a plain mount on demand when a read or attach outruns the watch.
    pub async fn detect_git(
        &self,
        repo_mount_id: RepoMountId,
        root: &Path,
    ) -> Result<bool, GitInitializationError> {
        let _hold = self.passes.acquire(repo_mount_id).await;
        let mount = self.read_for_git(repo_mount_id).await?;
        if !Self::git_entry(&self.resolver, &mount, root).await? {
            return Ok(false);
        }
        if mount.vcs_type == VcsType::None {
            self.adopt_git(&self.resolver, &mount).await?;
        }
        Ok(true)
    }

    async fn git_entry(
        resolver: &RepoRootResolver,
        mount: &AttachedMount,
        root: &Path,
    ) -> Result<bool, RepoRefusal> {
        if let Some(sidekicks_contracts::place::Place::Wsl(place)) = &mount.place {
            return crate::wsl::repository(
                &resolver.git,
                place,
                crate::wsl::Work::GitEntry(root.to_owned()),
            )
            .await;
        }
        has_visible_git_entry(root).await
    }

    pub(super) async fn adopt_git_if_present(
        &self,
        resolver: &RepoRootResolver,
        mount: &AttachedMount,
    ) -> Result<(), GitInitializationError> {
        if Self::git_entry(resolver, mount, &mount.canonical_root).await? {
            self.adopt_git(resolver, mount).await?;
        }
        Ok(())
    }

    async fn adopt_git(
        &self,
        resolver: &RepoRootResolver,
        mount: &AttachedMount,
    ) -> Result<(), GitInitializationError> {
        let resolved = resolver
            .resolve_canonical_root(mount.place.as_ref(), &mount.canonical_root)
            .await?;
        if !same_location(
            mount.place.as_ref(),
            &mount.canonical_root,
            &resolved.canonical_root,
        ) {
            return Err(root_mismatch().into());
        }
        self.record_git(resolver, mount, &resolved.common_folder)
            .await
    }

    async fn record_git(
        &self,
        resolver: &RepoRootResolver,
        mount: &AttachedMount,
        common: &Path,
    ) -> Result<(), GitInitializationError> {
        let root_commit = resolver
            .read_root_commit(mount.place.as_ref(), &mount.canonical_root)
            .await?;
        let results = self
            .writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(RECORD_GIT_SQL.as_str()),
                bindings: StatementBindings::Named(vec![
                    text_binding("@repo_mount_id", mount.id.text().as_str()),
                    text_binding(
                        "@canonical_root",
                        require_unicode_path(&mount.canonical_root)?,
                    ),
                    text_binding("@common_dir", require_unicode_path(common)?),
                    nullable_text_binding("@root_commit", root_commit.as_deref()),
                    text_binding("@now", WireInstant::now().as_str()),
                ]),
                expected_row_count: None,
            }])
            .await?;
        if results.first().is_none_or(|result| result.row_count == 0) {
            self.read_for_git(mount.id).await?;
            return Err(root_mismatch().into());
        }
        if self.git_changes.send(mount.id).is_err() {
            tracing::debug!(repo_mount_id = %mount.id, "a project gained Git with no live folders");
        }
        if let Some(project_id) = mount.project_id
            && self.folder_changes.send(project_id).is_err()
        {
            tracing::debug!(%project_id, "a project gained Git with no projects list open");
        }
        Ok(())
    }
}
