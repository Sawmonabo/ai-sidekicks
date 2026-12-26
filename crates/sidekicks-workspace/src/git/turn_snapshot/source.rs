//! The checkout selected before a capture. Released runs keep their original
//! observations, including the record of a personal linked tree. Plain folders
//! need a stable directory identity. An ambiguous directory number alone
//! can never authorize a capture or restore.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_platforms::{DirectoryIdentity, FileFacts};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_store::database::stored_column::{
    StoredJsonFault, optional_text_column, text_column,
};

use super::capture_steps::CaptureStepError;
use super::distribution::{Task, request};
use super::held_checkout::{read_live_top_level, resolve_symlinks};
use crate::git::process::{GitRunner, read_git_common_folder};
use crate::git::worktree::tree_records::ownership::{
    RegistrationRead, TreeRegistration, observe_config, read_registration,
};
use crate::trust_envelope::same_location;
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
    pub(crate) fn parse(text: String) -> Result<Self, StoredJsonFault> {
        serde_json::from_str(&text).map_err(StoredJsonFault::from)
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
    /// A whole Git checkout resolved by the caller outside a project run.
    pub fn unbound_git(root: &Path) -> Self {
        Self {
            execution_root: root.into(),
            checkout_root: root.into(),
            repository: Repository::UnboundGit,
        }
    }

    /// Bind a managed chat on the owning disk before the process starts. A
    /// close must receive the original observation, never take a new one.
    pub(super) async fn bind_command(
        &mut self,
        git: &GitRunner,
        place: Option<&Place>,
        opening: bool,
    ) -> Result<(), CaptureStepError> {
        if matches!(self.repository, Repository::UnboundGit) {
            if !opening {
                return Err(CaptureStepError::CheckoutMismatch);
            }
            let named = read_git_common_folder(git, place, &self.checkout_root, None).await?;
            let common = resolve_symlinks(named).await?;
            let identity = CheckoutIdentity::sample_here(
                git,
                &self.execution_root,
                &self.checkout_root,
                Some(&common),
            )
            .await
            .map_err(CaptureStepError::CheckoutUnresolved)?;
            self.repository = Repository::Project {
                common: Some(common),
                worktree_id: None,
                identity: Box::new(identity),
            };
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

    /// Whether the snapshot store is this checkout's only Git repository.
    pub fn is_plain(&self) -> bool {
        matches!(self.repository, Repository::Project { common: None, .. })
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
        if !root.is_absolute() || !self.execution_root.is_absolute() || self.is_ambiguous() {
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
        let (live, common) = tokio::try_join!(
            read_live_top_level(git, place, &self.execution_root),
            async {
                let named = read_git_common_folder(git, place, &self.execution_root, None).await?;
                resolve_symlinks(named).await
            }
        )?;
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
