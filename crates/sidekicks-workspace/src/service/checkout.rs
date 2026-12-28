//! Ownership of a checkout surrounding a bound folder. A bound session can
//! sit below a registered worktree, including one on another mount of the
//! same repository. It follows that checkout without becoming its owner.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use rusqlite::types::Value;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::{RepoMountId, RepoMountState};
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::nullable_text_binding;
use sidekicks_store::database::stored_column::{parse_stored_json_object, text_column};

use super::{WorkspaceRow, WorkspaceService, WorkspaceServiceError, root_mismatch};
use crate::git::process::{GitRunner, read_git_common_folder};
use crate::git::worktree::occupancy::repository_mounts_of;
use crate::git::worktree::rows::{newest_branch_context_join, standing_worktree_state_predicate};
use crate::git::worktree::tree_records::ownership::{
    RegistrationRead, TreeRegistration, read_registration,
};
use crate::repo::root_resolver::RepoRootResolver;
use crate::row_guards::CHECKOUT_TREE_METADATA_PATH;
use crate::trust_envelope::same_location;

fn owners(join: &str) -> String {
    format!(
        "FROM worktrees AS owner JOIN repo_mounts AS home ON home.id = owner.repo_mount_id
          {join} WHERE home.state = '{}' AND owner.repo_mount_id IN ({})
            AND {} AND owner.pending_rebuild IS NULL AND owner.git_registration IS NOT NULL",
        <&'static str>::from(RepoMountState::Attached),
        repository_mounts_of("@repo_mount_id"),
        standing_worktree_state_predicate("owner"),
    )
}

static SELECT_OWNERS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT owner.id, owner.fs_root, owner.git_registration, owner.repo_mount_id,
                coalesce(newest.base_branch, owner.base_ref),
                coalesce(newest.head_branch, owner.branch_name), home.canonical_root
          {} AND (@bound_tree IS NULL OR owner.id = @bound_tree)",
        owners(&newest_branch_context_join("owner"))
    )
});

/// Compare the original spelling and registration in every publication.
pub(crate) static BOUND_OWNER_GUARD: LazyLock<String> = LazyLock::new(|| {
    format!(
        "(@bound_tree IS NULL OR EXISTS (
            SELECT 1 {} AND owner.id = @bound_tree AND owner.fs_root = @bound_checkout
              AND owner.git_registration = @bound_registration))",
        owners("")
    )
});

/// An existing tree surrounding the picked folder, verified on its disk.
#[derive(Debug)]
pub(crate) struct CheckoutOwner {
    /// The stable worktree id.
    pub(crate) id: WorktreeId,
    /// The repository used to locate its tree after a move.
    pub(crate) repository: PathBuf,
    /// Its owning mount, which may differ from the binding mount.
    pub(crate) mount: RepoMountId,
    /// The stored spelling of its checkout.
    pub(crate) checkout: PathBuf,
    /// The latest context's base or the base it started from.
    pub(crate) base_branch: String,
    /// The latest context's branch or its original branch.
    pub(crate) head_branch: String,
    /// Registration to verify again when a run takes its checkout lock.
    pub(crate) registration: TreeRegistration,
}

/// The parameters of [`BOUND_OWNER_GUARD`]. Personal checkouts bind none.
pub(crate) fn owner_bindings(owner: Option<&CheckoutOwner>) -> [(Cow<'static, str>, Value); 3] {
    [
        nullable_text_binding(
            "@bound_tree",
            owner
                .map(|owner| owner.id.text())
                .as_ref()
                .map(UuidText::as_str),
        ),
        nullable_text_binding(
            "@bound_checkout",
            owner
                .map(|owner| owner.checkout.to_string_lossy())
                .as_deref(),
        ),
        nullable_text_binding(
            "@bound_registration",
            owner.map(|owner| owner.registration.text()).as_deref(),
        ),
    ]
}

impl WorkspaceRow {
    /// The exact checkout named at binding. A missing key denotes a personal folder.
    pub(crate) fn checkout_tree(&self) -> Result<Option<WorktreeId>, WorkspaceServiceError> {
        let metadata = parse_stored_json_object(&self.metadata)
            .map_err(|error| WorkspaceServiceError::Folder(std::io::Error::other(error)))?;
        metadata
            .get(CHECKOUT_TREE_METADATA_PATH.split_at(2).1)
            .map(|value| {
                WorktreeId::new(value.as_str().ok_or_else(root_mismatch)?).map_err(|source| {
                    WorkspaceServiceError::Refused(
                        DomainError::from(root_mismatch()).with_source(source),
                    )
                })
            })
            .transpose()
    }
}

/// Read the recorded owners for this mount without resolving missing
/// folders. Location and identity must still be checked on the owning disk.
pub(crate) fn read_checkout_owners(
    connection: &rusqlite::Connection,
    mount: RepoMountId,
    required: Option<WorktreeId>,
) -> rusqlite::Result<Vec<CheckoutOwner>> {
    let id = required.map(|tree| tree.text());
    let mut statement = connection.prepare_cached(&SELECT_OWNERS)?;
    let rows = statement.query_map(
        rusqlite::named_params! {
            "@repo_mount_id": mount.text().as_str(),
            "@bound_tree": id.as_ref().map(UuidText::as_str),
        },
        |row| {
            Ok(CheckoutOwner {
                id: text_column(row, 0, |text| WorktreeId::new(&text))?,
                checkout: PathBuf::from(row.get::<_, String>(1)?),
                registration: text_column(row, 2, TreeRegistration::parse)?,
                mount: text_column(row, 3, |text| RepoMountId::new(&text))?,
                base_branch: row.get(4)?,
                head_branch: row.get(5)?,
                repository: PathBuf::from(row.get::<_, String>(6)?),
            })
        },
    )?;
    rows.collect()
}

impl WorkspaceService {
    /// The original registration to look for if the folder went away.
    pub(crate) async fn recorded_checkout(
        &self,
        mount: RepoMountId,
        tree: WorktreeId,
    ) -> Result<Option<CheckoutOwner>, WorkspaceServiceError> {
        Ok(self.checkout_candidates(mount, Some(tree)).await?.pop())
    }

    async fn checkout_candidates(
        &self,
        mount: RepoMountId,
        required: Option<WorktreeId>,
    ) -> Result<Vec<CheckoutOwner>, WorkspaceServiceError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, WorkspaceServiceError>(read_checkout_owners(connection, mount, required)?)
            })
            .await
    }

    /// Identify a registered checkout for a new bind, or require the exact tree
    /// originally bound. Refuse duplicate claims, an unavailable owner or a
    /// different checkout at the same path. Never enroll a personal checkout.
    pub(crate) async fn bound_checkout(
        &self,
        mount: RepoMountId,
        place: Option<&Place>,
        checkout: &Path,
        required: Option<WorktreeId>,
    ) -> Result<Option<CheckoutOwner>, WorkspaceServiceError> {
        let owners = self.checkout_candidates(mount, required).await?;
        let mut matches = owners
            .into_iter()
            .filter(|owner| same_location(place, &owner.checkout, checkout));
        let Some(owner) = matches.next() else {
            if required.is_some() {
                return Err(root_mismatch().into());
            }
            return Ok(None);
        };
        let current =
            read_registration(&self.resolver.git, place, checkout, RegistrationRead::Check)
                .await
                .map_err(|error| WorkspaceServiceError::Folder(std::io::Error::other(error)))?;
        if matches.next().is_some() || current.as_ref() != Some(&owner.registration) {
            return Err(root_mismatch().into());
        }
        Ok(Some(owner))
    }
}

/// Verify the exact working folder as well as its enclosing checkout and
/// repository. A substituted subfolder link may still have the right Git top.
pub(crate) async fn verify_checkout_path(
    git: &GitRunner,
    place: Option<&Place>,
    execution: &Path,
    checkout: &Path,
    common: Option<&Path>,
) -> Result<(), WorkspaceServiceError> {
    let root = crate::wsl::real_path(git, place, execution)
        .await
        .map_err(WorkspaceServiceError::Folder)?;
    if !same_location(place, &root, execution) {
        return Err(root_mismatch().into());
    }
    if let Some(expected) = common {
        let resolver = RepoRootResolver::new(git.clone());
        let (top, folder) = tokio::join!(
            resolver.read_working_tree_root(place, &root),
            read_git_common_folder(git, place, &root, None)
        );
        let top = top?.ok_or_else(root_mismatch)?;
        let folder =
            folder.map_err(|error| WorkspaceServiceError::Folder(std::io::Error::other(error)))?;
        let folder = crate::wsl::real_path(git, place, &folder)
            .await
            .map_err(WorkspaceServiceError::Folder)?;
        if !same_location(place, &folder, expected) || !same_location(place, &top, checkout) {
            return Err(root_mismatch().into());
        }
    }
    Ok(())
}
