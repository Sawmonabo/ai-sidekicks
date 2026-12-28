//! The checkout selected before a capture. Released runs keep their original
//! observations, including the record of a personal linked tree. Plain folders
//! need a stable directory identity. An ambiguous directory number alone
//! can never authorize a capture or restore.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::mount::{RepoMountId, VcsType};
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_platforms::{DirectoryIdentity, FileFacts, real_path};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{
    StoredJsonFault, optional_text_column, text_column,
};

use super::capture_steps::CaptureStepError;
use super::distribution::{Task, request};
use super::held_checkout::{read_live_top_level, resolve_symlinks};
use crate::folder::moved_path::rebased_path;
use crate::git::process::{GitRunner, read_git_common_folder};
use crate::git::worktree::reads::{RECORD_COMMONDIR_FILE_NAME, parse_git_file, read_pointer_here};
use crate::git::worktree::tree_records::ownership::{
    REPOSITORY_CONFIG, RegistrationRead, TreeRegistration, link_facts, observe_config,
    read_registration,
};
use crate::service::WorkspaceServiceError;
use crate::service::checkout::{read_checkout_owners, verify_checkout_path};
use crate::trust_envelope::same_location;
use crate::working_folder::{SessionWorkingFolder, WorkingFolderRepository};
use crate::wsl::distribution_place;

/// A conversion has an attached project but no run binding yet.
pub enum SessionStart {
    /// The exact checkout the run gate admitted.
    Run(CheckoutSource),
    /// The project just attached to receive a chat's files.
    Conversion(PathBuf),
}

/// Paths as seen on the owning filesystem, paired with the checkout admitted
/// by setup. The same evidence travels to the guest for snapshots and undo.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CheckoutSource {
    /// Where the command or agent works, possibly inside the checkout.
    pub execution_root: PathBuf,
    /// The entire tree recorded by a snapshot.
    pub checkout_root: PathBuf,
    repository: Repository,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
enum Repository {
    // A managed chat or a patch has no execution context.
    UnboundGit,
    Project {
        // Preserve plain-folder mode even if Git appeared during a command.
        common: Option<PathBuf>,
        // A released bound run can outlive its enclosing worktree's row.
        worktree_id: Option<WorktreeId>,
        identity: Box<CheckoutIdentity>,
    },
}

/// Evidence for reading a run's files. Observing a personal linked checkout
/// grants no authority to manage its worktree, branch or Git records.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CheckoutIdentity {
    root: CheckoutRoot,
    nested: Option<DirectoryIdentity>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum CheckoutRoot {
    Linked(Box<TreeRegistration>),
    Folder(Box<FolderIdentity>),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct FolderIdentity {
    checkout: DirectoryIdentity,
    common: Option<DirectoryIdentity>,
    config: Option<FileFacts>,
}

impl FolderIdentity {
    fn needs_anchor(&self) -> bool {
        self.checkout.is_ambiguous() || self.common.is_some_and(DirectoryIdentity::is_ambiguous)
    }
}

impl CheckoutIdentity {
    /// Reads the checkout, repository and any nested execution directory
    /// on their own machine. Fails on a lost or unidentifiable directory.
    pub async fn sample(
        git: &GitRunner,
        place: Option<&Place>,
        execution: &Path,
        checkout: &Path,
        common: Option<&Path>,
    ) -> io::Result<Self> {
        if let Some(distribution) = distribution_place(place) {
            return request(
                git,
                distribution,
                Task::Identify {
                    execution: execution.into(),
                    checkout: checkout.into(),
                    common: common.map(PathBuf::from),
                },
            )
            .await;
        }
        Self::sample_here(git, execution, checkout, common).await
    }

    /// Samples on the owning machine. The caller checks the canonical paths.
    pub(super) async fn sample_here(
        git: &GitRunner,
        execution: &Path,
        checkout: &Path,
        common: Option<&Path>,
    ) -> io::Result<Self> {
        Self::observe(git, execution, checkout, common, RegistrationRead::Register).await
    }

    async fn observe(
        git: &GitRunner,
        execution: &Path,
        checkout: &Path,
        common: Option<&Path>,
        purpose: RegistrationRead,
    ) -> io::Result<Self> {
        let linked = if common.is_some() {
            read_registration(git, None, checkout, purpose)
                .await
                .map_err(io::Error::other)?
        } else {
            None
        };
        let nested = (execution != checkout).then(|| execution.to_owned());
        let named = common.map(PathBuf::from);
        let mut reading = read_within_ceiling(checkout, move |path| {
            let root = match linked {
                Some(owner) => CheckoutRoot::Linked(Box::new(owner)),
                None => CheckoutRoot::Folder(Box::new(FolderIdentity {
                    checkout: DirectoryIdentity::read(path)?,
                    common: named.as_deref().map(DirectoryIdentity::read).transpose()?,
                    config: None,
                })),
            };
            Ok(Self {
                root,
                nested: nested.as_deref().map(DirectoryIdentity::read).transpose()?,
            })
        })
        .await?;
        // Only a main checkout containing its own Git directory can use its
        // config as a second identity. Leave an opaque directory usable for
        // ordinary work, with the capture explicitly unavailable.
        if let CheckoutRoot::Folder(folder) = &mut reading.root
            && folder.needs_anchor()
            && let Some(common) = common
            && common == checkout.join(crate::git::GIT_ENTRY_NAME)
        {
            folder.config = observe_config(common, purpose)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "no independent checkout evidence was available"
                    );
                    None
                });
        }
        Ok(reading)
    }

    fn allows_capture(&self) -> bool {
        if self.nested.is_some_and(DirectoryIdentity::is_ambiguous) {
            return false;
        }
        match &self.root {
            CheckoutRoot::Linked(_) => true,
            CheckoutRoot::Folder(folder) => !folder.needs_anchor() || folder.config.is_some(),
        }
    }

    /// The observation recorded on the run, including on plain projects.
    pub fn text(&self) -> String {
        serde_json::to_string(self).expect("the checkout identity holds only names and file facts")
    }

    /// Read a recorded observation without echoing any of the stored text on failure.
    pub(crate) fn parse(text: impl AsRef<str>) -> Result<Self, StoredJsonFault> {
        serde_json::from_str(text.as_ref()).map_err(StoredJsonFault::from)
    }

    /// Evidence of the linked pair, independent of service ownership.
    pub(crate) fn linked(&self) -> Option<&TreeRegistration> {
        match &self.root {
            CheckoutRoot::Linked(owner) => Some(owner),
            CheckoutRoot::Folder(_) => None,
        }
    }

    /// Use a confirmed registration for a known worktree so subsequent
    /// conditional writes match its exact original text across config edits.
    pub(crate) fn bind(&mut self, owner: &TreeRegistration) -> io::Result<()> {
        if self.linked() != Some(owner) {
            return Err(io::Error::other(CaptureStepError::CheckoutMismatch));
        }
        self.root = CheckoutRoot::Linked(Box::new(owner.clone()));
        Ok(())
    }

    /// A checkout move may renew the linked pair but never the execution directory.
    pub(crate) fn same_execution_folder(&self, other: &Self) -> bool {
        self.nested == other.nested && !self.nested.is_some_and(DirectoryIdentity::is_ambiguous)
    }
}

impl CheckoutSource {
    /// Bind a create-only ref to its checkout without naming a path or
    /// changing the commit. Evaluate only on the owning filesystem. Verified
    /// moves can change the root, never the execution folder within it.
    pub(super) fn snapshot_binding(&self, lineage: RepoMountId) -> Option<Sha256Hex> {
        let execution = self.execution_root.strip_prefix(&self.checkout_root).ok()?;
        if !execution.as_os_str().is_empty() && !crate::git::is_checkout_path(execution) {
            return None;
        }
        self.identity_binding(lineage, execution)
    }

    /// Hash the recorded identity with its execution path. A preview binds the full
    /// path reported by the guest. Only a movable snapshot uses a relative path.
    pub(in crate::git) fn identity_binding(
        &self,
        lineage: RepoMountId,
        execution: &Path,
    ) -> Option<Sha256Hex> {
        let Repository::Project {
            identity,
            worktree_id,
            ..
        } = &self.repository
        else {
            return None;
        };
        let context = (lineage, worktree_id, execution, identity.nested);
        let bytes = match &identity.root {
            CheckoutRoot::Folder(folder) => serde_json::to_vec(&(context, folder)),
            CheckoutRoot::Linked(owner) => {
                serde_json::to_vec(&(context, owner.snapshot_identity(worktree_id.is_some())))
            }
        }
        .ok()?;
        Sha256Hex::new(base16ct::lower::encode_string(&Sha256::digest(bytes)))
    }

    /// A whole Git checkout resolved by the caller outside a project run.
    pub fn unbound_git(root: &Path) -> Self {
        Self {
            execution_root: root.into(),
            checkout_root: root.into(),
            repository: Repository::UnboundGit,
        }
    }

    /// Admit a project before a comparison or patch. Return none for an unrelated
    /// or detached checkout. Disk and database errors propagate.
    pub async fn project(
        git: &GitRunner,
        reads: &DatabaseReadPool,
        folder: &SessionWorkingFolder,
    ) -> io::Result<Option<Self>> {
        let (Some(repo), Some(execution)) = (&folder.repository, &folder.working_folder) else {
            return Ok(None);
        };
        if !repo.is_project() || (repo.vcs_type == VcsType::Git) != repo.common.is_some() {
            return Ok(None);
        }
        let place = folder.place.as_ref();
        let root = repo.checkout();
        let common = repo.common.as_deref();
        match verify_checkout_path(git, place, execution, root, common).await {
            Ok(()) => {}
            Err(WorkspaceServiceError::Refused(_)) => return Ok(None),
            Err(error) => return Err(io::Error::other(error)),
        }
        let mut identity = CheckoutIdentity::sample(git, place, execution, root, common).await?;
        if !Self::bind_owner(reads, repo, place, &mut identity).await? {
            return Ok(None);
        }
        Ok(Some(Self::admitted(
            execution.clone(),
            root.to_path_buf(),
            common.map(PathBuf::from),
            repo.checkout_tree,
            Box::new(identity),
        )))
    }

    async fn bind_owner(
        reads: &DatabaseReadPool,
        repo: &WorkingFolderRepository,
        place: Option<&Place>,
        identity: &mut CheckoutIdentity,
    ) -> io::Result<bool> {
        if let Some(tree) = repo.checkout_tree {
            let mount = repo.repo_mount_id;
            let owners = reads
                .read(ReadLength::Short, move |reader| {
                    read_checkout_owners(reader, mount, Some(tree))
                        .map_err(WorkspaceServiceError::from)
                })
                .await
                .map_err(io::Error::other)?;
            let [owner] = owners.as_slice() else {
                return Ok(false);
            };
            if !same_location(place, &owner.checkout, repo.checkout())
                || identity.bind(&owner.registration).is_err()
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Verify the stored worktree owner and both live endpoints for an already selected
    /// comparison. Fail if any registration changed. On filesystems without a stable
    /// directory identity, repeat full project admission instead of relying on an inode.
    pub async fn require_selection(
        &self,
        git: &GitRunner,
        reads: &DatabaseReadPool,
        folder: &SessionWorkingFolder,
    ) -> io::Result<()> {
        let mismatch = || io::Error::other(CaptureStepError::CheckoutMismatch);
        let repo = folder.repository.as_ref().ok_or_else(mismatch)?;
        let place = folder.place.as_ref();
        let Repository::Project {
            identity,
            worktree_id,
            common,
        } = &self.repository
        else {
            return Err(mismatch());
        };
        if !repo.is_project()
            || repo.checkout_tree != *worktree_id
            || repo.common != *common
            || repo.checkout() != self.checkout_root
            || folder.working_folder.as_ref() != Some(&self.execution_root)
        {
            return Err(mismatch());
        }
        if self.is_ambiguous() {
            let observed = Self::project(git, reads, folder)
                .await?
                .ok_or_else(mismatch)?;
            if observed != *self
                || observed.identity().map(CheckoutIdentity::text) != Some(identity.text())
            {
                return Err(mismatch());
            }
            return Ok(());
        }
        if let Some(distribution) = distribution_place(place) {
            super::distribution::verify(git, distribution, self, Task::CheckSelection).await?;
        } else {
            self.require_selection_here().await?;
        }
        if worktree_id.is_some() {
            let mut current = identity.as_ref().clone();
            if !Self::bind_owner(reads, repo, place, &mut current).await?
                || current.text() != identity.text()
            {
                return Err(mismatch());
            }
        }
        Ok(())
    }

    pub(super) async fn require_selection_here(&self) -> io::Result<()> {
        let source = self.clone();
        read_within_ceiling(&self.checkout_root, move |root| {
            if !root.is_absolute()
                || !source.execution_root.starts_with(root)
                || source.common().is_some_and(|common| !common.is_absolute())
            {
                return Err(io::Error::other(CaptureStepError::CheckoutMismatch));
            }
            source.require_original()?;
            // A newly nested repository or a main tree redirected to another
            // common directory can change Git discovery without replacing the root.
            let absent = |entry: PathBuf| match std::fs::symlink_metadata(entry) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
                Ok(_) => Err(io::Error::other(CaptureStepError::CheckoutMismatch)),
            };
            if !source.is_plain() {
                for folder in source
                    .execution_root
                    .ancestors()
                    .take_while(|path| *path != root)
                {
                    absent(folder.join(crate::git::GIT_ENTRY_NAME))?;
                }
            }
            if let Some(common) = source.common() {
                absent(common.join(RECORD_COMMONDIR_FILE_NAME))?;
            }
            Ok(())
        })
        .await
    }

    /// The identity observed at admission, absent for an unbound Git folder.
    pub(crate) fn identity(&self) -> Option<&CheckoutIdentity> {
        match &self.repository {
            Repository::Project { identity, .. } => Some(identity),
            Repository::UnboundGit => None,
        }
    }

    /// Bind a managed Git folder before a command or file edit. Fails if
    /// its repository or checkout cannot be identified on the owning disk.
    pub async fn bind_git(git: &GitRunner, place: Option<&Place>, root: &Path) -> io::Result<Self> {
        let named = read_git_common_folder(git, place, root, None)
            .await
            .map_err(io::Error::other)?;
        let common = crate::wsl::real_path(git, place, &named).await?;
        let identity = CheckoutIdentity::sample(git, place, root, root, Some(&common)).await?;
        Ok(Self::admitted(
            root.into(),
            root.into(),
            Some(common),
            None,
            Box::new(identity),
        ))
    }

    /// Bind a managed chat on the owning disk before the process starts. A
    /// close must receive the original observation, never take a new one.
    pub(super) async fn bind_command(
        &mut self,
        git: &GitRunner,
        place: Option<&Place>,
        opening: bool,
    ) -> Result<(), CaptureStepError> {
        if self.is_unbound_git() {
            if !opening {
                return Err(CaptureStepError::CheckoutMismatch);
            }
            *self = Self::bind_git(git, place, &self.checkout_root)
                .await
                .map_err(CaptureStepError::CheckoutUnresolved)?;
        }
        Ok(())
    }

    /// A managed folder's initial selection accepts its bound capture. Once bound,
    /// every capture and recovery must keep the original proof and exact path spelling.
    pub fn accepts(&self, answer: &Self, opening: bool) -> bool {
        self.execution_root.as_os_str() == answer.execution_root.as_os_str()
            && self.checkout_root.as_os_str() == answer.checkout_root.as_os_str()
            && match self.repository {
                Repository::UnboundGit => opening && answer.common().is_some(),
                Repository::Project { .. } => {
                    self.common().map(Path::as_os_str) == answer.common().map(Path::as_os_str)
                        && self.repository == answer.repository
                }
            }
    }

    /// The paths and exact observation verified before admission.
    pub(crate) fn admitted(
        execution_root: PathBuf,
        checkout_root: PathBuf,
        common: Option<PathBuf>,
        worktree_id: Option<WorktreeId>,
        identity: Box<CheckoutIdentity>,
    ) -> Self {
        Self {
            execution_root,
            checkout_root,
            repository: Repository::Project {
                common,
                worktree_id,
                identity,
            },
        }
    }

    /// Reads execution root, checkout root, common directory, enclosing
    /// worktree id and original checkout identity in that order.
    pub fn read(row: &rusqlite::Row<'_>, first: usize) -> rusqlite::Result<Self> {
        Ok(Self::admitted(
            PathBuf::from(row.get::<_, String>(first)?),
            PathBuf::from(row.get::<_, String>(first + 1)?),
            row.get::<_, Option<String>>(first + 2)?.map(PathBuf::from),
            optional_text_column(row, first + 3, |text| WorktreeId::new(&text))?,
            Box::new(text_column(row, first + 4, CheckoutIdentity::parse)?),
        ))
    }

    /// The enclosing worktree's recorded base and head, only while its registration
    /// still matches the admitted checkout. Fails if the owner cannot be read.
    pub fn read_owner_branches(
        &self,
        reader: &rusqlite::Connection,
        mount: RepoMountId,
        place: Option<&Place>,
    ) -> rusqlite::Result<Option<(String, String)>> {
        let Repository::Project {
            worktree_id: Some(tree),
            identity,
            ..
        } = &self.repository
        else {
            return Ok(None);
        };
        let Some(owner) = read_checkout_owners(reader, mount, Some(*tree))?.pop() else {
            return Ok(None);
        };
        Ok((same_location(place, &owner.checkout, &self.checkout_root)
            && identity.linked() == Some(&owner.registration))
        .then_some((owner.base_branch, owner.head_branch)))
    }

    /// Whether the snapshot store is this checkout's only Git repository.
    pub fn is_plain(&self) -> bool {
        matches!(self.repository, Repository::Project { common: None, .. })
    }

    /// Whether a managed Git folder still needs an opening observation.
    pub fn is_unbound_git(&self) -> bool {
        matches!(self.repository, Repository::UnboundGit)
    }

    /// The Git directory admitted at setup, absent outside a Git project.
    pub fn common(&self) -> Option<&Path> {
        match &self.repository {
            Repository::Project { common, .. } => common.as_deref(),
            Repository::UnboundGit => None,
        }
    }

    /// A bare directory number can be recycled. Ordinary work can continue
    /// even when this filesystem cannot establish a restorable identity.
    pub(crate) fn is_ambiguous(&self) -> bool {
        matches!(&self.repository, Repository::Project { identity, .. }
            if !identity.allows_capture())
    }

    /// Keep the admission when following a mount carry. A moved linked checkout
    /// must still have its original record and directory in the owner's rows.
    /// Returns none on mismatch and fails if the stored owner cannot be read.
    pub fn for_restore(
        mut self,
        reader: &rusqlite::Connection,
        place: Option<&Place>,
        mounted: &WorkingFolderRepository,
        carried: bool,
    ) -> rusqlite::Result<Option<Self>> {
        if self.is_ambiguous() {
            return Ok(None);
        }
        let Repository::Project {
            identity,
            common,
            worktree_id,
        } = &mut self.repository
        else {
            return Ok(None);
        };
        let root = mounted.checkout();
        if (mounted.vcs_type == VcsType::Git) != common.is_some()
            || mounted
                .checkout_tree
                .is_some_and(|id| Some(id) != *worktree_id)
        {
            return Ok(None);
        }
        if let Some(tree) = *worktree_id {
            let owners = read_checkout_owners(reader, mounted.repo_mount_id, Some(tree))?;
            let [owner] = owners.as_slice() else {
                return Ok(None);
            };
            if !same_location(place, &owner.checkout, root)
                || !identity
                    .linked()
                    .is_some_and(|old| old.same_moved_tree(&owner.registration))
            {
                return Ok(None);
            }
            identity.root = CheckoutRoot::Linked(Box::new(owner.registration.clone()));
        }
        if self.checkout_root.as_os_str() != root.as_os_str() {
            if !carried && worktree_id.is_none() && !same_location(place, &self.checkout_root, root)
            {
                return Ok(None);
            }
            let Some(execution) =
                rebased_path(place, &self.execution_root, &self.checkout_root, root)
            else {
                return Ok(None);
            };
            root.clone_into(&mut self.checkout_root);
            self.execution_root = execution.into();
        }
        if let Some(expected) = &mounted.common {
            if !carried
                && !common
                    .as_ref()
                    .is_some_and(|old| same_location(place, old, expected))
            {
                return Ok(None);
            }
            *common = Some(expected.clone());
        }
        Ok(Some(self))
    }

    /// Whether verification proved a different checkout. An unreadable
    /// checkout or a failed Git command leaves the binding unresolved.
    pub fn is_mismatch(error: &io::Error) -> bool {
        matches!(
            error
                .get_ref()
                .and_then(|cause| cause.downcast_ref::<CaptureStepError>()),
            Some(CaptureStepError::CheckoutMismatch)
        )
    }

    /// Check the bound admission once on its own disk. A path alone never
    /// authorizes a file edit or restore. Fails on any missing or changed evidence.
    pub async fn verify_bound(&self, git: &GitRunner, place: Option<&Place>) -> io::Result<()> {
        if self.identity().is_none() {
            return Err(io::Error::other(CaptureStepError::CheckoutMismatch));
        }
        if let Some(distribution) = distribution_place(place) {
            return super::distribution::verify(git, distribution, self, Task::Verify).await;
        }
        self.verify(git, place)
            .await
            .map(drop)
            .map_err(io::Error::other)
    }

    /// Repeat the identity checks on a blocking worker immediately before publication.
    /// Fails when a verified folder, registration or fallback anchor has changed.
    pub fn require_original(&self) -> io::Result<()> {
        let mismatch = || io::Error::other(CaptureStepError::CheckoutMismatch);
        let identity = self.identity().ok_or_else(mismatch)?;
        let root = &self.checkout_root;
        if real_path(root)? != *root || self.is_ambiguous() {
            return Err(mismatch());
        }
        if let Some(nested) = identity.nested
            && (real_path(&self.execution_root)? != self.execution_root
                || DirectoryIdentity::read(&self.execution_root)? != nested)
        {
            return Err(mismatch());
        }
        match &identity.root {
            CheckoutRoot::Linked(owner) => {
                owner.require_pair(root, self.common().ok_or_else(mismatch)?)?;
            }
            CheckoutRoot::Folder(folder) => {
                if DirectoryIdentity::read(root)? != folder.checkout
                    || self.common().map(DirectoryIdentity::read).transpose()? != folder.common
                {
                    return Err(mismatch());
                }
                if let Some(common) = self.common() {
                    // A main checkout can use a separate Git directory. The
                    // original directory still existing does not prove it is linked.
                    let entry = root.join(crate::git::GIT_ENTRY_NAME);
                    if entry != common {
                        let bytes = read_pointer_here(&entry)?.ok_or_else(mismatch)?;
                        let named = parse_git_file(&entry, &bytes)?.ok_or_else(mismatch)?;
                        if real_path(&named)? != common {
                            return Err(mismatch());
                        }
                    }
                }
                if let Some(config) = folder.config
                    && link_facts(self.common().ok_or_else(mismatch)?, REPOSITORY_CONFIG)?
                        != Some(config)
                {
                    return Err(mismatch());
                }
            }
        }
        Ok(())
    }

    /// Check a batch of undo evidence on its own disk. Refuse to publish
    /// any images if the checkout changed while they were being read.
    pub async fn read_checked<T>(
        &self,
        git: &GitRunner,
        read: impl Future<Output = io::Result<T>>,
    ) -> io::Result<T> {
        let before = self.verify(git, None).await.map_err(io::Error::other)?;
        let value = read.await?;
        let after = self.verify(git, None).await.map_err(io::Error::other)?;
        if before != after {
            return Err(io::Error::other(CaptureStepError::CheckoutMismatch));
        }
        Ok(value)
    }

    /// Check the supplied paths against the original binding, then read
    /// the live repository. Runs natively on the machine owning these names.
    pub(crate) async fn verify(
        &self,
        git: &GitRunner,
        place: Option<&Place>,
    ) -> Result<Option<PathBuf>, CaptureStepError> {
        let mismatch = CaptureStepError::CheckoutMismatch;
        let root = &self.checkout_root;
        if !root.is_absolute()
            || !self.execution_root.is_absolute()
            || self.common().is_some_and(|common| !common.is_absolute())
            || self.is_ambiguous()
        {
            return Err(mismatch);
        }
        if resolve_symlinks(root.clone()).await? != *root {
            return Err(mismatch);
        }
        if self.execution_root != *root
            && resolve_symlinks(self.execution_root.clone()).await? != self.execution_root
        {
            return Err(mismatch);
        }
        if let Repository::Project {
            identity,
            worktree_id,
            common,
        } = &self.repository
        {
            if let Some(owner) = identity.linked() {
                let proof = owner.clone();
                read_within_ceiling(root, move |path| proof.require_checkout(path))
                    .await
                    .map_err(CaptureStepError::CheckoutUnresolved)?;
            } else if worktree_id.is_some() {
                return Err(mismatch);
            }
            let sampled = CheckoutIdentity::observe(
                git,
                &self.execution_root,
                root,
                common.as_deref(),
                RegistrationRead::Check,
            )
            .await
            .map_err(CaptureStepError::CheckoutUnresolved)?;
            if &sampled != identity.as_ref() {
                return Err(mismatch);
            }
            if common.is_none() {
                return if self.execution_root == *root {
                    Ok(None)
                } else {
                    Err(mismatch)
                };
            }
        }
        let (live, common) = read_live_roots(git, place, &self.execution_root).await?;
        if live != *root
            || self
                .common()
                .is_some_and(|old| !same_location(place, old, &common))
        {
            return Err(mismatch);
        }
        Ok(Some(common))
    }
}

/// Resolve the worktree and common folder together, stopping if either lookup fails.
async fn read_live_roots(
    git: &GitRunner,
    place: Option<&Place>,
    execution_root: &Path,
) -> Result<(PathBuf, PathBuf), CaptureStepError> {
    tokio::try_join!(read_live_top_level(git, place, execution_root), async {
        let named = read_git_common_folder(git, place, execution_root, None).await?;
        resolve_symlinks(named).await
    })
}
