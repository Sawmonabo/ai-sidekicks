//! Keep the clone, its temporary folder and its submodule reads on one disk.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_platforms::wsl::{self, WslStream};

use super::destination::{self, DestinationState, StagedClone, StagedCloneError, StagedFolder};
use super::large_files;
use crate::git::process::GitRunner;
use crate::wsl::{Request, Work, distribution_place, require_absolute};

/// Folder operations that need the distribution's path semantics or file identities.
#[derive(Serialize, Deserialize)]
pub(crate) enum Task {
    /// Check whether the destination is missing, empty or occupied.
    State(PathBuf),
    /// Choose a temporary folder name beside the destination.
    Name(PathBuf),
    /// Create the temporary folder and record its identity.
    Make(PathBuf),
    /// Verify that the temporary folder still has its original identity.
    Check(StagedClone),
    /// Move the verified clone into its destination if available.
    Move(StagedClone, PathBuf),
    /// Clean up the temporary folder after a failed clone.
    Remove(StagedFolder),
    /// List the cloned repository and its checked-out submodules.
    Repositories(PathBuf),
    /// Check the clone and its submodules for Git LFS filters.
    LargeFiles(PathBuf),
    /// Compute the repository key using the path rules of the disk holding the clone.
    RepositoryKey(String),
}

/// Run one clone operation and reply on the same stream.
/// Fail on invalid paths or a disk, Git or stream error.
pub(crate) async fn serve(git: &GitRunner, task: Task, mut stream: WslStream) -> io::Result<()> {
    match task {
        Task::State(path) => {
            require_absolute(&path)?;
            stream
                .reply(&destination::read_destination_state(&path).await?)
                .await
        }
        Task::Name(path) => {
            require_folder(&path)?;
            stream
                .reply(&destination::name_staged_clone(&path).map_err(io::Error::other)?)
                .await
        }
        Task::Make(path) => {
            require_folder(&path)?;
            stream
                .reply(
                    &destination::make_staged_clone(&path)
                        .await
                        .map_err(io::Error::other)?,
                )
                .await
        }
        Task::Check(staged) => {
            require_folder(&staged.path)?;
            staged.require_current().await.map_err(io::Error::other)?;
            stream.reply(&()).await
        }
        Task::Move(staged, path) => {
            require_folder(&path)?;
            require_folder(&staged.path)?;
            if staged.path.parent() != path.parent() {
                return Err(io::Error::other("clone destination changed folders"));
            }
            let placed = destination::move_staged_clone_into_place(&staged, &path).await?;
            stream.reply(&placed).await
        }
        Task::Remove(folder) => {
            require_folder(match &folder {
                StagedFolder::Named(path) => path,
                StagedFolder::Made(clone) => &clone.path,
            })?;
            destination::remove_staged_folder(&folder)
                .await
                .map_err(io::Error::other)?;
            stream.reply(&()).await
        }
        Task::Repositories(root) => {
            require_absolute(&root)?;
            let roots = large_files::clone_repositories(git, None, &root)
                .await
                .map_err(io::Error::other)?;
            stream.reply(&roots).await
        }
        Task::LargeFiles(root) => {
            require_absolute(&root)?;
            let keeps = large_files::keeps_large_files(git, None, &root)
                .await
                .map_err(io::Error::other)?;
            stream.reply(&keeps).await
        }
        Task::RepositoryKey(url) => stream.reply(&destination::repository_key_of(&url)?).await,
    }
}

fn require_folder(folder: &Path) -> io::Result<()> {
    require_absolute(folder)?;
    if folder.file_name().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a clone needs a folder name",
        ));
    }
    Ok(())
}

/// The disk chosen for a clone. Recorded paths always use that disk's spelling.
pub(super) struct Storage<'a> {
    git: &'a GitRunner,
    distribution: Option<&'a WslPlace>,
}

impl<'a> Storage<'a> {
    pub(super) fn new(git: &'a GitRunner, place: Option<&'a Place>) -> Self {
        Self {
            git,
            distribution: distribution_place(place),
        }
    }

    pub(super) async fn key(&self, url: &str) -> io::Result<String> {
        match self.distribution {
            Some(place) => {
                wsl::request(
                    self.git.spawner(),
                    place,
                    &Request(Work::Clone(Task::RepositoryKey(
                        destination::StoredAddress::new(url).as_str().to_owned(),
                    ))),
                )
                .await
            }
            None => destination::repository_key_of(url),
        }
    }

    pub(super) async fn state(&self, path: &Path) -> io::Result<DestinationState> {
        match self.distribution {
            Some(place) => {
                wsl::request(
                    self.git.spawner(),
                    place,
                    &Request(Work::Clone(Task::State(path.into()))),
                )
                .await
            }
            None => destination::read_destination_state(path).await,
        }
    }

    pub(super) async fn name(&self, path: &Path) -> Result<PathBuf, StagedCloneError> {
        match self.distribution {
            Some(place) => Ok(wsl::request(
                self.git.spawner(),
                place,
                &Request(Work::Clone(Task::Name(path.into()))),
            )
            .await?),
            None => destination::name_staged_clone(path),
        }
    }

    pub(super) async fn make(&self, path: &Path) -> Result<StagedClone, StagedCloneError> {
        match self.distribution {
            Some(place) => Ok(wsl::request(
                self.git.spawner(),
                place,
                &Request(Work::Clone(Task::Make(path.into()))),
            )
            .await?),
            None => destination::make_staged_clone(path).await,
        }
    }

    pub(super) async fn check(&self, staged: &StagedClone) -> Result<(), StagedCloneError> {
        match self.distribution {
            Some(place) => Ok(wsl::request(
                self.git.spawner(),
                place,
                &Request(Work::Clone(Task::Check(staged.clone()))),
            )
            .await?),
            None => staged.require_current().await,
        }
    }

    pub(super) async fn place(
        &self,
        staged: &StagedClone,
        path: &Path,
    ) -> io::Result<Option<StagedClone>> {
        match self.distribution {
            Some(place) => {
                wsl::request(
                    self.git.spawner(),
                    place,
                    &Request(Work::Clone(Task::Move(staged.clone(), path.into()))),
                )
                .await
            }
            None => destination::move_staged_clone_into_place(staged, path).await,
        }
    }

    pub(super) async fn remove(&self, folder: &StagedFolder) -> Result<(), StagedCloneError> {
        match self.distribution {
            Some(place) => Ok(wsl::request(
                self.git.spawner(),
                place,
                &Request(Work::Clone(Task::Remove(folder.clone()))),
            )
            .await?),
            None => destination::remove_staged_folder(folder).await,
        }
    }
}
