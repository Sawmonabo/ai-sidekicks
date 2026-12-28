//! One workspace request per stream on the distribution's private channel. The Windows
//! service keeps the records. Resolution, Git and folder admission run on the owning disk.

use std::io;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::{DistroName, Place, PlacedPath, WindowsPlace, WslPlace};
use sidekicks_contracts::repo::folders::{
    MachineFolderListFolderRequest, RepoMountRootResolutionReason,
};
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_contracts::wire::text::TextError;
use sidekicks_platforms::wsl::{self, Operation, WslStream};
use sidekicks_platforms::{PathRules, Spawner, distribution_of};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::file::real_location::resolve_real_location;

use crate::folder::list::{FolderListError, FolderListService};
use crate::git::diff::document::{Document, InspectPicture, ReviewTarget};
use crate::git::process::{GitRunner, transport};
use crate::git::turn_snapshot::folder_work::OwnerFolderWork;
use crate::git::turn_snapshot::source::CheckoutSource;
use crate::repo::errors::RepoRefusal;
use crate::repo::root_resolver::{
    RepoRootResolver, has_visible_git_entry, refusal_of_filesystem_failure,
};
use crate::trust_envelope::{WorkspaceExecutionRootCandidate, validate_execution_root};

pub(crate) mod folders;

/// Locate private host data on the mounted disk, refusing names outside its root.
pub(crate) fn mounted(data: &Path, owner: &Path) -> io::Result<PathBuf> {
    if owner.as_os_str().is_empty()
        || !owner
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(io::Error::other("invalid private workspace folder"));
    }
    Ok(data.join(owner))
}

/// Operations dispatched by the Linux helper on its workspace streams.
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
pub struct Request(pub(crate) Work);

impl Operation for Request {
    const SERVICE: &'static str = "workspace";
}

/// The operation a workspace stream runs on the distribution's filesystem.
#[derive(Serialize, Deserialize)]
pub(crate) enum Work {
    /// Run Git with the distribution's executable and login environment.
    Git(transport::Command),
    /// Compare configured remotes locally so their URLs stay in the distribution.
    MatchRemotes(PathBuf, Option<crate::git::repository::RequestRepositories>),
    /// Prepare a patch privately and publish it after the host confirms its checkpoint.
    PatchIndex(PathBuf),
    /// Verify that no patch publisher still holds the checkout's index lock.
    PatchDrain(Box<CheckoutSource>),
    /// Inspect, keep, restore or clean up a worktree and its registration.
    Copies(crate::git::worktree::copies::Task),
    /// Preview, capture, verify or install a workspace transfer.
    Transfer(crate::git::transfer::distribution::Task),
    /// Verify a checkout or manage the captures used for review and recovery.
    Snapshot(crate::git::turn_snapshot::distribution::Task),
    /// Copy a setup file or run a setup command in a new worktree.
    Setup(crate::git::worktree::setup::distribution::Task),
    /// Resolve every link in an existing path.
    RealPath(PathBuf),
    /// Create a worktree or settle an interrupted creation on the same disk.
    Creation(crate::git::worktree::creation::disk::Task),
    /// Relay Git's credential prompts to the host during a clone.
    Askpass,
    /// Manage or watch the distribution's private session workspaces.
    Managed(crate::managed::Task),
    /// Inspect a clone source or manage its staged destination.
    Clone(crate::clone::storage::Task),
    /// Summarize or stream uncommitted changes, including untracked files.
    Changes(crate::git::diff::working::Query),
    /// Check which checkout files can be offered to the editor from Review.
    ReviewFiles(PathBuf, Vec<FilesystemPath>),
    /// Read a working file or a range of lines from a comparison.
    Document(Box<Document>),
    /// Stream a working or original picture from a reviewed change.
    Picture(Box<crate::git::diff::document::picture::Query>),
    /// Check the checkout identity and resolve any paths mentioned in a reply.
    ReplyPaths(
        PathBuf,
        PathBuf,
        bool,
        Option<sidekicks_contracts::transcript::path::TranscriptPathResolveRequest>,
    ),
    /// Translate a path to Windows after resolving its existing prefix.
    Translate(PathBuf),
    /// Read the distribution's current Windows drive aliases.
    DriveMounts,
    /// Return the Windows path and login, rechecking a review target when supplied.
    NativePath(FilesystemPath, Option<Box<ReviewTarget>>),
    /// List a folder using the distribution's login home for the default location.
    List(MachineFolderListFolderRequest),
    /// Resolve the project root and identify its checkout when managed by Git.
    Resolve(PathBuf),
    /// Read the common Git folder if the path is itself a working tree root.
    Repository(PathBuf),
    /// Find the working tree root containing a folder.
    Tree(PathBuf),
    /// List the repository's working trees, with links resolved.
    Trees(PathBuf),
    /// Check for a Git entry even if it is unreadable or a dangling link.
    GitEntry(PathBuf),
    /// Check that a directory can be opened for listing.
    Check(PathBuf),
    /// Compute the canonical comparison key for a folder.
    Key(PathBuf),
    /// Identify an entry without following its final symbolic link.
    Kind(PathBuf),
    /// Check whether a worktree's private Git record prevents automatic cleanup.
    RecordBusy(PathBuf),
    /// Verify that the selected execution folder belongs to the attached mount.
    Admit {
        /// The mount root or its selected child for a received plain workspace.
        anchor: PathBuf,
        /// Whether to check Git worktrees or admit only the anchor itself.
        vcs_type: VcsType,
        /// The selected folder, defaulting to the anchor.
        directory: Option<PathBuf>,
        /// Additional roots the daemon created for this mount.
        provenance_roots: Vec<PathBuf>,
    },
}

/// Serves one request using the distribution's own Git runner and home folder.
pub async fn serve(
    git: &GitRunner,
    folder_work: &OwnerFolderWork,
    inspect: InspectPicture,
    arguments: serde_json::Value,
    mut stream: WslStream,
) -> io::Result<()> {
    let Request(work) = serde_json::from_value(arguments)?;
    let resolver = RepoRootResolver::new(git.clone());
    match work {
        Work::Picture(query) => query.serve(git, stream).await,
        Work::Changes(query) => crate::git::diff::working::serve(git, query, stream).await,
        Work::Clone(task) => crate::clone::storage::serve(git, task, stream).await,
        Work::Managed(task) => crate::managed::serve(git, task, stream).await,
        Work::Askpass => crate::clone::askpass::relay::serve(git, stream).await,
        Work::Creation(task) => {
            crate::git::worktree::creation::disk::serve(git, task, stream).await
        }
        Work::Copies(task) => {
            Box::pin(crate::git::worktree::copies::serve(git, task, stream)).await
        }
        Work::Setup(task) => {
            crate::git::worktree::setup::distribution::serve(git.spawner(), task, stream).await
        }
        Work::Transfer(task) => {
            Box::pin(crate::git::transfer::distribution::serve(git, task, stream)).await
        }
        Work::Snapshot(task) => {
            Box::pin(crate::git::turn_snapshot::distribution::serve(
                git, task, stream,
            ))
            .await
        }
        Work::RealPath(path) => {
            require_absolute(&path)?;
            stream
                .reply(&sidekicks_std::file::real_location::resolve_real_path(&path).await?)
                .await
        }
        Work::MatchRemotes(path, request) => {
            require_absolute(&path)?;
            stream
                .reply(&crate::git::repository::match_remotes(git, None, &path, request).await?)
                .await
        }
        Work::PatchIndex(path) => {
            require_absolute(&path)?;
            crate::git::apply::serve(git, folder_work, &path, stream).await
        }
        Work::PatchDrain(source) => {
            require_absolute(&source.checkout_root)?;
            crate::git::apply::index::drained(git, &source, folder_work).await?;
            stream.reply(&()).await
        }
        Work::Git(command) => transport::serve(git, command, stream).await,
        Work::Document(document) => document.serve(git, inspect, stream).await,
        Work::ReplyPaths(root, folder, is_managed, request) => {
            require_absolute(&root)?;
            require_absolute(&folder)?;
            let reply =
                crate::git::diff::document::local_paths(&root, folder, is_managed, request).await?;
            stream.reply(&reply).await
        }
        Work::ReviewFiles(root, paths) => {
            require_absolute(&root)?;
            let checks = crate::git::diff::editor::local_files(&root, paths).await?;
            stream.reply(&checks).await
        }
        Work::NativePath(path, review) => {
            let absolute = Path::new(path.as_str());
            require_absolute(absolute)?;
            if let Some(target) = &review {
                target.verify_entry(&path).await?;
            }
            let (translated, account) = tokio::try_join!(
                folders::windows_path(git.spawner(), absolute.to_owned()),
                folders::login_name(),
            )?;
            if let Some(target) = &review {
                target.verify(git, &path).await?;
            }
            stream.reply(&(translated, account)).await
        }
        Work::DriveMounts => {
            let mounts = tokio::task::spawn_blocking(wsl::DriveMounts::read).await??;
            stream.reply(&mounts).await
        }
        Work::Translate(path) => {
            require_absolute(&path)?;
            let resolved = resolve_real_location(&path).await?;
            let translated = folders::windows_path(git.spawner(), resolved).await?;
            stream.reply(&translated).await
        }
        Work::List(request) => {
            let home = &wsl::guest_folders(git.spawner())?.login;
            let listing = FolderListService::new(home.clone(), git.clone());
            let result = match listing.local_listing(request).await {
                Ok(listing) => Ok(listing),
                Err(FolderListError::Refused(refusal)) => Err(refusal),
                Err(error) => return Err(io::Error::other(error)),
            };
            stream.reply(&result).await
        }
        Work::Resolve(path) => {
            let root = resolver.resolve_local_root(&path).await;
            stream.reply(&root).await
        }
        Work::Repository(path) => {
            require_absolute(&path)?;
            stream.reply(&resolver.local_identity(&path).await).await
        }
        Work::Tree(path) => {
            require_absolute(&path)?;
            stream
                .reply(&resolver.local_working_tree_root(&path).await)
                .await
        }
        Work::Trees(path) => {
            require_absolute(&path)?;
            stream
                .reply(&resolver.local_working_trees(&path).await)
                .await
        }
        Work::GitEntry(path) => {
            require_absolute(&path)?;
            stream.reply(&has_visible_git_entry(&path).await).await
        }
        Work::Key(path) => {
            require_absolute(&path)?;
            stream
                .reply(&crate::folder::canonical_path::canonical_folder_path(&path).await?)
                .await
        }
        Work::RecordBusy(path) => {
            require_absolute(&path)?;
            stream
                .reply(&crate::git::operations::record_busy(&path).await?)
                .await
        }
        Work::Kind(path) => {
            require_absolute(&path)?;
            stream.reply(&local_kind(&path).await?).await
        }
        Work::Check(path) => {
            require_absolute(&path)?;
            read_within_ceiling(&path, |folder| std::fs::read_dir(folder).map(drop)).await?;
            stream.reply(&()).await
        }
        Work::Admit {
            anchor,
            vcs_type,
            directory,
            provenance_roots,
        } => {
            require_absolute(&anchor)?;
            for path in &provenance_roots {
                require_absolute(path)?;
            }
            let candidate = WorkspaceExecutionRootCandidate {
                mount_canonical_root: &anchor,
                vcs_type,
                directory: directory.as_deref(),
                attached_mount_roots: std::slice::from_ref(&anchor),
                provenance_roots: &provenance_roots,
            };
            stream
                .reply(&validate_execution_root(&resolver, candidate).await)
                .await
        }
    }
}

/// Reject a relative path before it can resolve against the helper's working directory.
pub(crate) fn require_absolute(path: &Path) -> io::Result<()> {
    if path.is_absolute() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a workspace path must be absolute",
        ))
    }
}

/// Return the guest's result or refusal, mapping transport failures to filesystem refusals.
pub(crate) async fn repository<T: DeserializeOwned>(
    git: &GitRunner,
    place: &WslPlace,
    work: Work,
) -> Result<T, RepoRefusal> {
    git.guest_read(place, &Request(work))
        .await
        .map_err(|error| refusal_of_filesystem_failure(&error))?
}

/// Resolve the registered spelling of a WSL 2 distribution. Refuse a failed lookup or WSL 1.
pub(crate) async fn distribution(
    spawner: &Spawner,
    requested: &WslPlace,
) -> Result<WslPlace, RepoRefusal> {
    let rows = wsl::distributions(spawner)
        .await
        .map_err(|error| refusal_of_filesystem_failure(&error))?;
    let name = requested.distro.as_str();
    let row = rows
        .into_iter()
        .find(|row| {
            PathRules::Windows.environment_name_key(row.place.distro.as_str())
                == PathRules::Windows.environment_name_key(name)
        })
        .ok_or_else(|| RepoRefusal::DistributionNotFound {
            distro: requested.distro.clone(),
        })?;
    if row.version != 2 {
        return Err(RepoRefusal::DistributionNeedsWsl2 {
            distro: row.place.distro,
        });
    }
    Ok(row.place)
}

/// The native project place on this computer. A distribution always has its own place.
pub fn native_place() -> Option<Place> {
    PathRules::NATIVE
        .has_drive_letters()
        .then_some(Place::Windows(WindowsPlace::Value))
}

/// The distribution where a path is kept, absent for native paths.
pub fn distribution_place(place: Option<&Place>) -> Option<&WslPlace> {
    match place {
        Some(Place::Wsl(distribution)) => Some(distribution),
        _ => None,
    }
}

/// Joins one name without letting a Windows host insert a backslash into a Linux path.
pub fn join(place: Option<&Place>, folder: &Path, name: &str) -> PathBuf {
    if distribution_place(place).is_some() {
        return format!(
            "{}/{}",
            folder.to_string_lossy().trim_end_matches('/'),
            name
        )
        .into();
    }
    folder.join(name)
}

/// Separate a Windows distribution share from its Linux path without starting the distribution.
pub fn placed_path(path: &Path) -> Result<PlacedPath, RepoRefusal> {
    let text = path.to_str().ok_or_else(invalid_path)?;
    let (value, place) = if native_place().is_some()
        && let Some(unc) = distribution_of(path)
    {
        let distro = DistroName::new(unc.distro).ok_or_else(invalid_path)?;
        (unc.linux_path, Some(WslPlace { distro }))
    } else {
        (text.to_owned(), None)
    };
    Ok(PlacedPath {
        path: FilesystemPath::new(value).map_err(invalid_path_text)?,
        place,
    })
}

/// Read one live mount table for a batch of paths without waking a stopped distribution.
/// Fails if the running guest cannot supply the table.
pub async fn drive_mounts(
    spawner: &Spawner,
    place: &WslPlace,
) -> io::Result<Option<wsl::DriveMounts>> {
    wsl::request_if_running(spawner, place, &Request(Work::DriveMounts)).await
}

/// The path and its actual disk. A Windows drive reached through a Linux mount stays on Windows.
pub async fn locate(
    spawner: &Spawner,
    path: &FilesystemPath,
    requested: Option<&WslPlace>,
) -> Result<(FilesystemPath, Option<Place>), RepoRefusal> {
    let PlacedPath { path, place } = placed_path(Path::new(path.as_str()))?;
    if let (Some(explicit), Some(share)) = (requested, place.as_ref())
        && explicit != share
    {
        return Err(invalid_path());
    }
    let requested = place.as_ref().or(requested);
    let Some(requested) = requested else {
        if !PathRules::NATIVE.names_complete_location(path.as_str()) {
            return Err(invalid_path());
        }
        return Ok((path, native_place()));
    };
    let place = distribution(spawner, requested).await?;
    if !PathRules::Posix.names_complete_location(path.as_str()) {
        return Err(invalid_path());
    }
    let windows: String = wsl::request(
        spawner,
        &place,
        &Request(Work::Translate(path.as_str().into())),
    )
    .await
    .map_err(|error| refusal_of_filesystem_failure(&error))?;
    match distribution_of(Path::new(&windows)) {
        Some(unc) if unc.distro.eq_ignore_ascii_case(place.distro.as_str()) => {
            Ok((path, Some(Place::Wsl(place))))
        }
        None if PathRules::Windows.names_complete_location(&windows) => {
            let drive = FilesystemPath::new(windows).map_err(invalid_path_text)?;
            Ok((drive, native_place()))
        }
        _ => Err(invalid_path()),
    }
}

fn invalid_path_text(error: TextError) -> RepoRefusal {
    tracing::debug!(
        error = &error as &(dyn std::error::Error + 'static),
        "workspace path cannot be represented on the wire"
    );
    invalid_path()
}

fn invalid_path() -> RepoRefusal {
    RepoRefusal::RootResolutionFailed {
        reason: RepoMountRootResolutionReason::NotAbsolute,
        detail: None,
    }
}

/// Follows links in the distribution where the path is valid.
pub async fn real_path(git: &GitRunner, place: Option<&Place>, path: &Path) -> io::Result<PathBuf> {
    match place {
        Some(Place::Wsl(place)) => {
            wsl::request(git.spawner(), place, &Request(Work::RealPath(path.into()))).await
        }
        _ => sidekicks_std::file::real_location::resolve_real_path(path).await,
    }
}

/// The entry itself, without following a symbolic link.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum EntryKind {
    /// A regular file.
    File,
    /// A directory.
    Folder,
    /// A symbolic link.
    Link,
    /// A device, pipe, socket or other special entry.
    Other,
}

/// Looks up one name on the disk of its project. A missing name has no kind.
pub async fn entry_kind(
    git: &GitRunner,
    place: Option<&Place>,
    path: &Path,
) -> io::Result<Option<EntryKind>> {
    match place {
        Some(Place::Wsl(place)) => {
            wsl::request(git.spawner(), place, &Request(Work::Kind(path.into()))).await
        }
        _ => local_kind(path).await,
    }
}

/// Looks up a name for a live process without waking its distribution.
/// A missing entry is distinct from an unavailable guest, which fails the lookup.
pub async fn live_entry_kind(
    git: &GitRunner,
    place: Option<&Place>,
    path: &Path,
) -> io::Result<Option<EntryKind>> {
    match place {
        Some(Place::Wsl(place)) => {
            wsl::request_if_running(git.spawner(), place, &Request(Work::Kind(path.into())))
                .await?
                .ok_or_else(|| io::ErrorKind::NotConnected.into())
        }
        _ => local_kind(path).await,
    }
}

async fn local_kind(path: &Path) -> io::Result<Option<EntryKind>> {
    read_within_ceiling(path, |path| match std::fs::symlink_metadata(path) {
        Ok(entry) if entry.is_file() => Ok(Some(EntryKind::File)),
        Ok(entry) if entry.is_dir() => Ok(Some(EntryKind::Folder)),
        Ok(entry) if entry.is_symlink() => Ok(Some(EntryKind::Link)),
        Ok(_) => Ok(Some(EntryKind::Other)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    })
    .await
}
