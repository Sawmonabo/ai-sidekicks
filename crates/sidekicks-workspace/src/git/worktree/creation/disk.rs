//! Linux worktree folders and Git records stay together. The Windows daemon owns the
//! reservation, row and event append, and orders operations on each repository.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{HeldFolder, rename_without_replacing};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::file::real_location::resolve_real_path;

use super::undo;
use crate::git::process::GitRunner;
use crate::git::worktree::carry::CarriedStash;
use crate::git::worktree::naming::worktrees_folder;
use crate::git::worktree::reads::{RECORD_LOCK_FILE_NAME, read_pointer};
use crate::git::worktree::rows::{AttachedMountRow, CreationBase};
use crate::git::worktree::tree_records;
use crate::git::worktree::tree_records::ownership::{
    RegisteredWorktree, RegistrationRead, TreeRegistration, link_facts, read_registration,
};
use crate::wsl::{Request, Work, require_absolute};

/// Worktree actions on a distribution's own Git records.
#[derive(Serialize, Deserialize)]
pub(crate) enum Task {
    /// Locate the worktrees folder under the distribution's home.
    Root,
    /// Ensure the project's parent folder exists directly under that root.
    EnsureParent(PathBuf),
    /// Check whether a Git record already names the proposed checkout.
    Names(PathBuf, PathBuf),
    /// Verify the add's registration and release its matching Git lock.
    Claim(PathBuf, PathBuf, String, Option<Box<TreeRegistration>>),
    /// Roll back the registered checkout after checking its current state.
    Remove(PathBuf, PathBuf, Box<TreeRegistration>, undo::Rollback),
    /// Check that the common directory still belongs to the registered repository.
    CheckRepository(PathBuf, Box<TreeRegistration>),
    /// Move a staged rebuild to its unoccupied sibling path.
    Position(PathBuf, PathBuf, Box<TreeRegistration>),
    /// Resolve an interrupted add while preserving any later edits.
    Settle(Box<InterruptedAdd>),
    /// Release a stash after adoption of the carried work.
    ReleaseCarry(Box<CarriedStash>),
}

/// Performs one operation. Only records that Git itself identifies as this tree's are removed.
pub(crate) async fn serve(git: &GitRunner, task: Task, mut stream: WslStream) -> io::Result<()> {
    let root = worktrees_folder(&crate::wsl::folders::home(git.spawner())?);
    match task {
        Task::Root => stream.reply(&root).await,
        Task::EnsureParent(folder) => {
            require_absolute(&folder)?;
            if folder.parent() != Some(root.as_path()) {
                return Err(io::Error::other(
                    "worktree project is outside the worktrees folder",
                ));
            }
            tokio::fs::create_dir_all(folder).await?;
            stream.reply(&()).await
        }
        Task::Names(common, tree) => {
            require_absolute(&common)?;
            require_absolute(&tree)?;
            stream
                .reply(&tree_records::has_record_naming(&common, &tree).await?)
                .await
        }
        Task::Claim(common, tree, reason, expected) => {
            require_absolute(&common)?;
            require_absolute(&tree)?;
            let registration =
                claim_here(git, &common, &tree, &reason, expected.as_deref()).await?;
            stream.reply(&registration).await
        }
        Task::Remove(repository, tree, registration, rollback) => {
            require_absolute(&repository)?;
            require_absolute(&tree)?;
            undo::remove_here(git, &repository, &tree, &registration, rollback).await?;
            stream.reply(&()).await
        }
        Task::Settle(add) => {
            let present = add.settle_here(git).await?;
            stream.reply(&present).await
        }
        Task::ReleaseCarry(stash) => {
            stash.release_here(git).await.map_err(io::Error::other)?;
            stream.reply(&()).await
        }
        Task::Position(beside, folder, registration) => {
            require_absolute(&beside)?;
            require_absolute(&folder)?;
            position_here(&beside, &folder, &registration).await?;
            stream.reply(&()).await
        }
        Task::CheckRepository(common, registration) => {
            require_absolute(&common)?;
            let checked = registration.checked_repository(&common).await?;
            stream.reply(&checked).await
        }
    }
}

/// Everything needed to settle an interrupted add on its own machine. The
/// guest has no access to the host database.
#[derive(Serialize, Deserialize)]
pub(crate) struct InterruptedAdd {
    mount: AttachedMountRow,
    folder: PathBuf,
    registration: TreeRegistration,
    branch: String,
    base: CreationBase,
}

impl InterruptedAdd {
    async fn settle_here(mut self, git: &GitRunner) -> io::Result<bool> {
        self.mount.place = None;
        require_absolute(&self.folder)?;
        require_absolute(Path::new(self.mount.canonical_root.as_str()))?;
        let present = crate::wsl::entry_kind(git, None, &self.folder)
            .await?
            .is_some();
        let Some(common) = &self.mount.common else {
            return Ok(true);
        };
        let record = self.registration.record_path(common)?;
        if crate::wsl::entry_kind(git, None, &record).await?.is_none() {
            // A previous pass can remove the checkout and its record before
            // recording the outcome. Never infer branch ownership from absence.
            return Ok(present);
        }
        if present
            && crate::wsl::entry_kind(git, None, &self.folder.join(crate::git::GIT_ENTRY_NAME))
                .await?
                != Some(crate::wsl::EntryKind::File)
        {
            return Ok(true);
        }
        let failures = undo::remove_added_tree(
            git,
            &self.mount,
            &self.folder,
            &self.registration,
            undo::Rollback::Add {
                branch: self.branch,
                base: self.base,
                interrupted: true,
                held: None,
            },
        )
        .await;
        if let Some(error) = failures.into_iter().next() {
            if error.downcast_ref::<io::Error>().is_some_and(|error| {
                error.kind() == io::ErrorKind::NotADirectory
                    || error.get_ref().is_some_and(|cause| {
                        cause.is::<undo::AddChanged>()
                            || cause.is::<tree_records::ownership::RegistrationChanged>()
                    })
            }) {
                // Carry, setup or a later edit left work here. Preserve the
                // tree and its branch without holding a creation indefinitely.
                return Ok(true);
            }
            return Err(io::Error::other(error));
        }
        Ok(present)
    }
}

/// Settles one add on the checkout's machine. Returns whether it had a folder,
/// or none for a sleeping distribution. No call on this path starts a guest.
/// Fails if its registration, branch or links cannot be verified or removed.
pub(super) async fn settle(
    git: &GitRunner,
    mount: AttachedMountRow,
    folder: &Path,
    registration: &TreeRegistration,
    branch: &str,
    base: &CreationBase,
) -> io::Result<Option<bool>> {
    let add = InterruptedAdd {
        mount,
        folder: folder.into(),
        registration: registration.clone(),
        branch: branch.to_owned(),
        base: base.clone(),
    };
    if let Some(Place::Wsl(place)) = add.mount.place.clone() {
        let Some(common) = add.mount.common.as_deref() else {
            return Ok(Some(true));
        };
        let _host =
            tree_records::hold_listed_records(git, &Place::Wsl(place.clone()), common).await?;
        let task = Request(Work::Creation(Task::Settle(Box::new(add))));
        return wsl::request_if_running(git.spawner(), &place, &task).await;
    }
    add.settle_here(git).await.map(Some)
}

/// Runs a creation operation in the named distribution. Fails with the guest or transport.
pub(in crate::git::worktree) async fn request<T: serde::de::DeserializeOwned>(
    git: &GitRunner,
    place: &WslPlace,
    task: Task,
) -> io::Result<T> {
    git.guest_read(place, &Request(Work::Creation(task))).await
}

/// The worktrees folder under the home that owns this project.
pub(crate) async fn root(
    git: &GitRunner,
    place: Option<&Place>,
    native: &Path,
) -> io::Result<PathBuf> {
    match place {
        Some(Place::Wsl(place)) => request(git, place, Task::Root).await,
        _ => Ok(native.into()),
    }
}

pub(super) async fn ensure_parent(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
) -> io::Result<()> {
    match place {
        Some(Place::Wsl(place)) => request(git, place, Task::EnsureParent(folder.into())).await,
        _ => tokio::fs::create_dir_all(folder).await,
    }
}

pub(super) async fn has_record_naming(
    git: &GitRunner,
    place: Option<&Place>,
    common: &Path,
    tree: &Path,
) -> io::Result<bool> {
    match place {
        Some(Place::Wsl(place)) => {
            request(git, place, Task::Names(common.into(), tree.into())).await
        }
        _ => tree_records::has_record_naming(common, tree).await,
    }
}

/// Publishes the pending rebuild under the daemon's repository hold.
/// Fails if the hidden checkout changed or the destination is occupied.
pub(super) async fn position(
    git: &GitRunner,
    place: Option<&Place>,
    beside: &Path,
    folder: &Path,
    registration: &TreeRegistration,
) -> io::Result<()> {
    if let Some(Place::Wsl(place)) = place {
        let task = Task::Position(beside.into(), folder.into(), Box::new(registration.clone()));
        return request(git, place, task).await;
    }
    position_here(beside, folder, registration).await
}

async fn position_here(
    beside: &Path,
    folder: &Path,
    registration: &TreeRegistration,
) -> io::Result<()> {
    if beside.parent() != folder.parent() {
        return Err(io::Error::other("the staged checkout is in another folder"));
    }
    let from = beside.to_owned();
    let to = folder.to_owned();
    let owner = registration.clone();
    tokio::task::spawn_blocking(move || {
        owner.require_checkout(&from)?;
        rename_without_replacing(&from, &to)?;
        owner.require_checkout(&to)
    })
    .await
    .map_err(io::Error::other)?
}

/// Requires the same registered repository before changing its Git records.
pub(crate) async fn check_repository(
    git: &GitRunner,
    place: Option<&Place>,
    common: &Path,
    registration: &TreeRegistration,
) -> io::Result<TreeRegistration> {
    let owned = Box::new(registration.clone());
    match place {
        Some(Place::Wsl(distribution)) => {
            request(
                git,
                distribution,
                Task::CheckRepository(common.into(), owned),
            )
            .await
        }
        _ => owned.checked_repository(common).await,
    }
}

/// Evidence of the just-completed add. On disks without birth times a local
/// handle keeps its inode from being reused even if the .git file disappears.
#[derive(Debug)]
pub(super) struct ClaimedCheckout {
    /// The durable service-owned proof.
    pub(super) registration: TreeRegistration,
    /// Local only. A guest cannot reuse this authority across a disconnect.
    pub(super) held: Option<Arc<HeldFolder>>,
}

/// Verifies Git made the linked checkout under this add's lock. Releases only
/// that lock, with the repository's record hold still taken on the daemon.
pub(super) async fn claim_added(
    git: &GitRunner,
    place: Option<&Place>,
    common: &Path,
    tree: &Path,
    reason: &str,
    expected: Option<&TreeRegistration>,
) -> io::Result<Option<ClaimedCheckout>> {
    let (registration, held) = if let Some(Place::Wsl(place)) = place {
        let task = Task::Claim(
            common.into(),
            tree.into(),
            reason.into(),
            expected.cloned().map(Box::new),
        );
        (request(git, place, task).await?, None)
    } else {
        let registration = claim_here(git, common, tree, reason, expected).await?;
        let held = if let Some(owner) = registration.as_ref().filter(|owner| owner.needs_handle()) {
            let owner = owner.clone();
            Some(
                read_within_ceiling(tree, move |tree| {
                    let held = HeldFolder::open(tree)?;
                    owner.require_checkout(tree)?;
                    Ok(Arc::new(held))
                })
                .await?,
            )
        } else {
            None
        };
        (registration, held)
    };
    Ok(registration.map(|registration| ClaimedCheckout { registration, held }))
}

async fn claim_here(
    git: &GitRunner,
    common: &Path,
    tree: &Path,
    reason: &str,
    expected: Option<&TreeRegistration>,
) -> io::Result<Option<TreeRegistration>> {
    let Some(registration) = read_registration(git, None, tree, RegistrationRead::Register)
        .await
        .map_err(io::Error::other)?
    else {
        return Ok(None);
    };
    let common = resolve_real_path(common).await?;
    if expected.is_some_and(|prior| prior != &registration) {
        return Err(io::Error::other(
            "the locked worktree changed before release",
        ));
    }
    let record = registration.record_path(&common)?;
    let registered = RegisteredWorktree {
        common,
        registration,
    };
    registered.require_record(&record).await?;
    let changed = || io::Error::other("the lock on the new worktree changed");
    let path = record.join(RECORD_LOCK_FILE_NAME);
    let Some(lock) =
        read_within_ceiling(&record, |record| link_facts(record, RECORD_LOCK_FILE_NAME)).await?
    else {
        return Ok(None);
    };
    let contents = read_pointer(&path).await?.ok_or_else(changed)?;
    if contents.strip_suffix(b"\n").unwrap_or(&contents) != reason.as_bytes() {
        return Ok(None);
    }
    let private = format!(".unlock-{}", mint_uuid_v7());
    let tree = tree.to_owned();
    tokio::task::spawn_blocking(move || {
        registered.registration.require_checkout(&tree)?;
        if link_facts(&record, RECORD_LOCK_FILE_NAME)? != Some(lock) {
            return Err(changed());
        }
        let held = record.join(&private);
        rename_without_replacing(&path, &held)?;
        let remove = || {
            // Renaming can update change time. Match the same file and bytes,
            // then bracket the final unlink with the post-rename facts.
            let moved = link_facts(&record, &private)?.ok_or_else(changed)?;
            if moved.identity != lock.identity
                || moved.modified != lock.modified
                || moved.size != lock.size
                || !lock_matches(&record, &private, &contents)?
                || link_facts(&record, &private)? != Some(moved)
            {
                return Err(changed());
            }
            sidekicks_platforms::remove_regular_file(&record, Path::new(&private))
        };
        if let Err(error) = remove() {
            rename_without_replacing(&held, &path)?;
            return Err(error);
        }
        Ok(Some(registered.registration))
    })
    .await
    .map_err(io::Error::other)?
}

fn lock_matches(record: &Path, name: &str, contents: &[u8]) -> io::Result<bool> {
    use std::io::Read as _;

    let sidekicks_platforms::RegularFileOpen::Opened(file) =
        sidekicks_platforms::open_regular_file(record, Path::new(name))?
    else {
        return Ok(false);
    };
    let mut bytes = Vec::new();
    file.take(contents.len() as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes == contents)
}
