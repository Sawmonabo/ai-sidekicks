//! The capture folder: a bare repository of the daemon's own, one per owner, mount lineage and
//! repository, that every capture step writes its objects and its ref into, so a capture leaves the
//! repository's own `.git` as it was. The repository is attached to each call by
//! `GIT_ALTERNATE_OBJECT_DIRECTORIES`, never by an `objects/info/alternates` file, so the folder
//! packs alone with nothing attached.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_platforms::{
    HeldFolder, create_new_private_folder, create_private_folder, entry_identity,
    is_folder_beneath, os_text_bytes, os_text_stable_bytes, path_from_program_output,
    rename_without_replacing,
};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::random_hex::random_hex;

use crate::folder::canonical_path::canonical_folder_path;
use crate::git::process::{GitCall, GitError, GitRunner};
use crate::git::turn_snapshot::capture::{ObjectFormat, UnrecognizedObjectFormat};
use crate::git::turn_snapshot::capture_steps::{INDEX_LOCK_SUFFIX, joined};
use crate::git::turn_snapshot::folder_work::OwnerFolderWork;
use crate::git::turn_snapshot::repack::CapturePacking;

pub(crate) mod carry;

/// The folder under an owner's folder that holds its capture folders.
pub const CAPTURES_SEGMENT: &str = "captures";

/// A git folder's object folder.
pub(crate) const OBJECTS_SEGMENT: &str = "objects";

/// The folder in a capture folder that holds the indexes captures stage into.
pub(crate) const INDEXES_SEGMENT: &str = "indexes";

/// The variable naming the object folder a git call writes into.
const OBJECT_FOLDER_VARIABLE: &str = "GIT_OBJECT_DIRECTORY";

/// The variable listing the object folders a git call also reads.
const ALTERNATE_OBJECT_FOLDERS_VARIABLE: &str = "GIT_ALTERNATE_OBJECT_DIRECTORIES";

/// The hex digits of a sha256 name: a capture folder's and a kept index's.
const SHA256_NAME_LENGTH: usize = 64;

/// The random bytes in the name of a capture folder still being made, so two makers never meet.
const PARTIAL_NAME_BYTES: usize = 8;

/// The extension that ends the name of a capture folder still being made.
const PARTIAL_EXTENSION: &str = "partial";

/// The name prefix of a capture's scratch index.
const SCRATCH_INDEX_PREFIX: &str = "scratch-";

/// The extension of a capture's scratch index.
const SCRATCH_INDEX_EXTENSION: &str = "index";

const SETUP_OPERATION: &str = "making the capture folder";

/// Why a capture folder could not be opened or made.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CaptureFolderError {
    /// A file system call on the folder or the repository's path failed.
    #[error("the capture folder could not be made or reached")]
    Io(#[source] io::Error),
    /// The name of the folder being made could not be drawn.
    #[error("the capture folder being made could not be named")]
    PartialName(#[source] getrandom::Error),
    /// A git call making the folder failed.
    #[error(transparent)]
    Git(#[from] GitError),
    /// git named an object format this code does not know.
    #[error(transparent)]
    ObjectFormat(#[from] UnrecognizedObjectFormat),
    /// Making the folder failed and removing what was made of it failed too.
    #[error(transparent)]
    Setup(Box<CleanupFailures<CaptureFolderError, io::Error>>),
}

/// Where a capture's git calls write: a git folder for the snapshot refs and its object folder for
/// every object, with the repository's object folder attached to each call. A capture folder is
/// named for its mount lineage and the repository's common git folder by its real path, so two
/// checkouts of one repository share one folder, a symlinked spelling of it opens the same one, and
/// two lineages at one folder never share one.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub(crate) struct CaptureFolder {
    /// The git folder the snapshot refs are written in.
    folder: PathBuf,
    /// Its object folder, where every capture write lands.
    objects: PathBuf,
    /// The object folder as one quoted entry of git's alternate list.
    objects_alternate: PathBuf,
    /// The repository's common object folder, which a write reads the history it builds on from,
    /// as one quoted entry of git's alternate list.
    repository_objects: Option<PathBuf>,
    /// The unquoted original binding that a queued pack can resolve after a move.
    binding: Option<(RepoMountId, Option<PathBuf>)>,
    /// Whether this open made the folder, so it holds nothing an earlier daemon run left.
    is_made_in_this_run: bool,
    /// The file work in owners' folders the stop waits for, which every blocking write in this
    /// folder runs as.
    #[serde(skip)]
    work: OwnerFolderWork,
}

/// The self-contained capture store for a plain project. Its name follows the mount lineage
/// through a move and remains distinct from captures taken after Git is initialized.
pub fn plain_capture_folder(owner: &Path, lineage_id: RepoMountId) -> PathBuf {
    owner
        .join(CAPTURES_SEGMENT)
        .join(plain_folder_name(lineage_id))
}

fn plain_folder_name(lineage_id: RepoMountId) -> String {
    let mut digest = Sha256::new();
    digest.update(lineage_id.text().as_str().as_bytes());
    digest.update(b"\0plain");
    base16ct::lower::encode_string(&digest.finalize())
}

// Published with the bare repository, so a file, a link, a partial folder
// or another project's store cannot be mistaken for a completed capture.
pub(super) fn lineage_marker(lineage: RepoMountId) -> String {
    format!(".lineage-{}", lineage.text().as_str())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Use {
    Vacant,
    Owned,
    Occupied,
}

struct CaptureName {
    name: String,
    path: PathBuf,
    state: Use,
}

impl CaptureName {
    // A collision permanently retires that spelling for this owner. Only a
    // sibling marker changes. The occupant and everything beneath it stay put.
    async fn retire(&self, work: &OwnerFolderWork) -> io::Result<()> {
        let marker = self.path.with_extension("occupied");
        joined(
            work.run_blocking(move || match create_new_private_folder(&marker) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                result => result,
            })
            .await,
        )
    }

    async fn read(owner: &Path, lineage: RepoMountId, primary: &str) -> io::Result<Self> {
        let owner = owner.to_owned();
        let captures = owner.join(CAPTURES_SEGMENT);
        let mut name = primary.to_owned();
        joined(
            tokio::task::spawn_blocking(move || {
                if entry_identity(&owner)
                    .none_if_missing()?
                    .is_some_and(|entry| !entry.is_folder)
                    || entry_identity(&captures)
                        .none_if_missing()?
                        .is_some_and(|entry| !entry.is_folder)
                {
                    return Err(io::Error::other("the captures folder is not a directory"));
                }
                for _ in 0..MAX_CAPTURE_NAMES {
                    let path = captures.join(&name);
                    if entry_identity(&path.with_extension("occupied"))
                        .none_if_missing()?
                        .is_some()
                    {
                        name = base16ct::lower::encode_string(&Sha256::digest(name.as_bytes()));
                        continue;
                    }
                    let state = match entry_identity(&path).none_if_missing()? {
                        None => Use::Vacant,
                        Some(entry)
                            if entry.is_folder
                                && is_folder_beneath(
                                    &captures,
                                    &Path::new(&name).join(lineage_marker(lineage)),
                                )?
                                && is_folder_beneath(&path, Path::new(OBJECTS_SEGMENT))?
                                && entry_identity(&path.join(INDEXES_SEGMENT))
                                    .none_if_missing()?
                                    .is_none_or(|entry| entry.is_folder) =>
                        {
                            Use::Owned
                        }
                        Some(_) => Use::Occupied,
                    };
                    return Ok(Self { name, path, state });
                }
                Err(io::Error::other("all capture names are occupied"))
            })
            .await,
        )
    }
}

// Bound the search even if the storage directory was populated by another program.
const MAX_CAPTURE_NAMES: usize = 16;

impl CaptureFolder {
    /// Whether this folder owns all its objects and uses no repository as an alternate.
    pub(crate) fn is_plain(&self) -> bool {
        self.repository_objects.is_none()
    }

    /// The capture folder of the mount lineage `lineage_id` for the repository whose common git
    /// folder is `repository`, for the owner whose folder is `owner`: `<owner>/captures/<name>/`,
    /// the name [`capture_folder_name`]'s, made once as a bare repository in the repository's
    /// object format, with automatic gc and maintenance off, and reused when present; one made here
    /// answers so from [`is_made_in_this_run`](Self::is_made_in_this_run). A repository whose move
    /// `packing` still carries opens at its new folder's name, once the owner's folder is carried
    /// there or recorded as left behind. Fails as Git or the file system does.
    pub(crate) async fn open_or_create(
        git: &GitRunner,
        place: Option<&Place>,
        packing: &CapturePacking,
        owner: &Path,
        repository: &Path,
        lineage_id: RepoMountId,
    ) -> Result<Self, CaptureFolderError> {
        packing
            .carries()
            .wait(lineage_id)
            .await
            .map_err(CaptureFolderError::Io)?;
        let (primary, plain) = primary_name(owner, repository, lineage_id)
            .await
            .map_err(CaptureFolderError::Io)?;
        let work = packing.folder_work();
        for _ in 0..MAX_CAPTURE_NAMES {
            let candidate = CaptureName::read(owner, lineage_id, &primary)
                .await
                .map_err(CaptureFolderError::Io)?;
            if candidate.state == Use::Occupied {
                candidate
                    .retire(work)
                    .await
                    .map_err(CaptureFolderError::Io)?;
                continue;
            }
            let mut folder = Self::at_name(&candidate.path, repository, plain, lineage_id, work)
                .map_err(CaptureFolderError::Io)?;
            if candidate.state == Use::Owned {
                return Ok(folder);
            }
            let captures = owner.join(CAPTURES_SEGMENT);
            match folder
                .create(
                    git,
                    place,
                    repository,
                    &captures,
                    &candidate.name,
                    lineage_id,
                )
                .await
            {
                Ok(()) => {
                    folder.is_made_in_this_run = true;
                    return Ok(folder);
                }
                Err(error) => {
                    // Re-evaluate the winner through the same ownership check.
                    if CaptureName::read(owner, lineage_id, &primary)
                        .await
                        .map_err(CaptureFolderError::Io)?
                        .state
                        == Use::Vacant
                    {
                        return Err(error);
                    }
                }
            }
        }
        Err(CaptureFolderError::Io(io::Error::other(
            "the capture name kept changing",
        )))
    }

    /// Opens only a complete capture owned by this lineage. A reader never
    /// creates a folder or retries a move. Fails for inaccessible storage.
    pub(crate) async fn open_existing(
        packing: &CapturePacking,
        owner: &Path,
        repository: &Path,
        lineage_id: RepoMountId,
    ) -> io::Result<Option<Self>> {
        let mut common = packing
            .carries()
            .settled(lineage_id, owner, repository)
            .await?;
        for _ in 0..2 {
            let plain = common == plain_capture_folder(owner, lineage_id);
            let primary = if plain {
                plain_folder_name(lineage_id)
            } else {
                carry::recorded_name(None, lineage_id, &common)?
                    .as_str()
                    .to_owned()
            };
            let candidate = CaptureName::read(owner, lineage_id, &primary).await?;
            match candidate.state {
                Use::Owned => {
                    return Self::at_name(
                        &candidate.path,
                        &common,
                        plain,
                        lineage_id,
                        packing.folder_work(),
                    )
                    .map(Some);
                }
                Use::Occupied => {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "the capture name belongs to another entry",
                    ));
                }
                Use::Vacant => {
                    // The rename may have landed between lookup and open. Never
                    // report missing refs on the strength of a stale location.
                    let current = packing
                        .carries()
                        .settled(lineage_id, owner, &common)
                        .await?;
                    if current == common {
                        return Ok(None);
                    }
                    common = current;
                }
            }
        }
        Err(io::Error::other(
            "the capture folder moved again during the read",
        ))
    }

    fn at_name(
        folder: &Path,
        repository: &Path,
        plain: bool,
        lineage: RepoMountId,
        work: &OwnerFolderWork,
    ) -> io::Result<Self> {
        let mut opened = if plain {
            Self::new(folder.to_owned(), None, work)?
        } else {
            Self::for_repository(folder, repository, work)?
        };
        opened.binding = Some((lineage, (!plain).then(|| repository.to_owned())));
        Ok(opened)
    }

    /// The original binding for a pack queued before a project move.
    pub(super) fn binding(&self) -> Option<(RepoMountId, &Path)> {
        self.binding
            .as_ref()
            .and_then(|(lineage, common)| common.as_deref().map(|path| (*lineage, path)))
    }

    /// The lineage of an opened capture, including a plain project's store.
    pub(super) fn lineage(&self) -> Option<RepoMountId> {
        self.binding.as_ref().map(|(lineage, _)| *lineage)
    }

    /// Bind the capture store to the repository that supplies its borrowed objects.
    /// Fails when Git cannot represent a path in its object search list.
    pub(super) fn for_repository(
        folder: &Path,
        repository: &Path,
        work: &OwnerFolderWork,
    ) -> io::Result<Self> {
        Self::new(folder.into(), Some(&repository.join(OBJECTS_SEGMENT)), work)
    }

    // The capture folder at the git folder `folder`, attaching the object folder
    // `repository_objects` to its writes, its blocking writes run as `work`.
    fn new(
        folder: PathBuf,
        repository_objects: Option<&Path>,
        work: &OwnerFolderWork,
    ) -> io::Result<Self> {
        let objects = folder.join(OBJECTS_SEGMENT);
        Ok(Self {
            objects_alternate: quote_alternate(&objects)?,
            binding: None,
            repository_objects: repository_objects.map(quote_alternate).transpose()?,
            objects,
            folder,
            is_made_in_this_run: false,
            work: work.clone(),
        })
    }

    /// The git folder the snapshot refs are written in and read from.
    pub(crate) fn folder(&self) -> &Path {
        &self.folder
    }

    /// Whether [`open_or_create`](Self::open_or_create) made the folder rather than finding it.
    pub(crate) fn is_made_in_this_run(&self) -> bool {
        self.is_made_in_this_run
    }

    /// The file work the stop waits for, which every blocking write in this folder runs as.
    pub(crate) fn work(&self) -> &OwnerFolderWork {
        &self.work
    }

    /// The folder holding the indexes captures stage into; made by the first capture that needs
    /// it.
    pub(crate) fn indexes_folder(&self) -> PathBuf {
        self.folder.join(INDEXES_SEGMENT)
    }

    /// The scratch index named for `name` in the indexes folder, which one capture stages into and
    /// removes when it ends.
    pub(crate) fn scratch_index(&self, name: &str) -> PathBuf {
        self.indexes_folder().join(format!(
            "{SCRATCH_INDEX_PREFIX}{name}.{SCRATCH_INDEX_EXTENSION}"
        ))
    }

    /// The variables of a call in this folder that must see the repository's history, a write or a
    /// read: its objects go to this folder's object folder and the repository's is attached.
    pub(crate) fn write_environment(&self) -> impl Iterator<Item = (&'static str, &OsStr)> {
        std::iter::once((OBJECT_FOLDER_VARIABLE, self.objects.as_os_str())).chain(
            self.repository_objects
                .as_deref()
                .map(Path::as_os_str)
                .map(|objects| (ALTERNATE_OBJECT_FOLDERS_VARIABLE, objects)),
        )
    }

    /// The variable of a call run in the repository that must see the captures: this folder's
    /// object folder attached.
    pub(crate) fn read_environment(&self) -> [(&'static str, &OsStr); 1] {
        if self.is_plain() {
            [("GIT_DIR", self.folder.as_os_str())]
        } else {
            [(
                ALTERNATE_OBJECT_FOLDERS_VARIABLE,
                self.objects_alternate.as_os_str(),
            )]
        }
    }

    // Makes the folder beside its place under a name no other maker draws, then renames it in, so
    // a maker that stops midway leaves no half-made folder in its place; one another maker put
    // there first is kept.
    async fn create(
        &self,
        git: &GitRunner,
        place: Option<&Place>,
        repository: &Path,
        captures: &Path,
        name: &str,
        lineage: RepoMountId,
    ) -> Result<(), CaptureFolderError> {
        let suffix = random_hex(PARTIAL_NAME_BYTES).map_err(CaptureFolderError::PartialName)?;
        let partial = captures.join(format!("{name}.{suffix}.{PARTIAL_EXTENSION}"));
        let (parent, made) = (captures.to_path_buf(), partial.clone());
        let selected = joined(
            self.work
                .run_blocking(move || {
                    create_private_folder(&parent)?;
                    let owner = parent.parent().ok_or(io::ErrorKind::InvalidInput)?;
                    let captures = HeldFolder::open_stored(owner, &parent)?;
                    let child = captures.create_held_private_child(
                        &parent,
                        made.file_name().ok_or(io::ErrorKind::InvalidInput)?,
                    )?;
                    Ok(Arc::new((captures, child)))
                })
                .await,
        )
        .map_err(CaptureFolderError::Io)?;
        let placed = match self.set_up(git, place, repository, &partial).await {
            Ok(()) => {
                let (from, to) = (partial.clone(), self.folder.clone());
                let selected = Arc::clone(&selected);
                joined(
                    self.work
                        .run_blocking(move || {
                            let parent = from.parent().ok_or(io::ErrorKind::InvalidInput)?;
                            selected.0.require_named_entry(parent)?;
                            selected
                                .1
                                .create_private_child(&from, lineage_marker(lineage).as_ref())?;
                            selected.0.require_named_entry(parent)?;
                            selected.1.require_named_entry(&from)?;
                            rename_without_replacing(&from, &to)?;
                            selected.1.require_named_entry(&to)
                        })
                        .await,
                )
                .map_err(CaptureFolderError::Io)
            }
            Err(failure) => Err(failure),
        };
        let Err(failure) = placed else {
            return Ok(());
        };
        let removed = joined(
            self.work
                .run_blocking(move || {
                    selected.0.require_named_entry(
                        partial.parent().ok_or(io::ErrorKind::InvalidInput)?,
                    )?;
                    selected.1.remove_tree(&partial, None)
                })
                .await,
        );
        Err(CaptureFolderError::Setup(Box::new(CleanupFailures::new(
            failure,
            removed.err().into_iter().collect(),
            SETUP_OPERATION,
        ))))
    }

    // `partial` as a bare repository in the object format of the repository at `repository` and the
    // files ref format, with automatic gc and maintenance off, so nothing packs or prunes the
    // captures but the daemon.
    // Pruning is off too: since git 2.54 a maintenance run's geometric strategy reads no `gc.auto`
    // and its cruft repack expires unreachable objects after two weeks, and a capture with no ref
    // is unreachable.
    async fn set_up(
        &self,
        git: &GitRunner,
        place: Option<&Place>,
        repository: &Path,
        partial: &Path,
    ) -> Result<(), CaptureFolderError> {
        let format = if self.is_plain() {
            ObjectFormat::Sha1
        } else {
            let format_read = GitCall::read([
                git_folder_argument(repository),
                "rev-parse".into(),
                "--show-object-format".into(),
            ]);
            let output = git.run(place, format_read).await?;
            ObjectFormat::from_show_object_format(&output.stdout)?
        };
        // An empty template, so the person's template folder adds no hooks or settings here.
        let init = GitCall::read([
            OsString::from("init"),
            "--quiet".into(),
            "--bare".into(),
            "--template=".into(),
            format!("--object-format={}", format.name()).into(),
            partial.into(),
        ])
        // A ref write in a reftable folder deletes tables outside the packing lock; the variable
        // outranks the person's settings, and a git before 2.44 knows only the files format.
        .with_environment("GIT_DEFAULT_REF_FORMAT", "files");
        git.run(place, init).await?;
        if self.is_plain() {
            // Store the original bytes even when the folder contains a .gitattributes file.
            let info = partial.join("info");
            joined(
                self.work
                    .run_blocking(move || {
                        create_private_folder(&info)?;
                        std::fs::write(
                            info.join("attributes"),
                            b"* -text -filter -ident -working-tree-encoding -eol -crlf\n",
                        )
                    })
                    .await,
            )
            .map_err(CaptureFolderError::Io)?;
        }
        for [key, value] in [
            ["gc.auto", "0"],
            ["maintenance.auto", "false"],
            ["gc.pruneExpire", "never"],
        ] {
            let setting = GitCall::read([
                git_folder_argument(partial),
                "config".into(),
                key.into(),
                value.into(),
            ]);
            git.run(place, setting).await?;
        }
        Ok(())
    }
}

async fn primary_name(
    owner: &Path,
    repository: &Path,
    lineage: RepoMountId,
) -> io::Result<(String, bool)> {
    if repository == plain_capture_folder(owner, lineage) {
        Ok((plain_folder_name(lineage), true))
    } else {
        Ok((capture_folder_name(lineage, repository).await?, false))
    }
}

/// Whether `folder` is a capture folder by its path: its name is 64 lowercase hex digits and its
/// parent is an owner's captures folder, so a copy, a large file's folder and a folder still being
/// made are not.
pub fn is_capture_folder(folder: &Path) -> bool {
    let is_captures_parent = folder
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|parent| parent == CAPTURES_SEGMENT);
    let is_capture_name = folder
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(is_sha256_name);
    is_captures_parent && is_capture_name
}

/// Whether `name` is a sha256 as [`capture_folder_name`] and [`real_path_name`] give it: 64
/// lowercase hex digits.
pub(crate) fn is_sha256_name(name: &str) -> bool {
    is_hex_name(name, SHA256_NAME_LENGTH)
}

fn is_hex_name(name: &str, length: usize) -> bool {
    name.len() == length
        && name
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `name`, an entry of an owner's captures folder, names a capture folder still being made:
/// `<name>.<suffix>.partial`. A name that is not UTF-8 is none.
pub(crate) fn is_partial_capture_folder_name(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_suffix(PARTIAL_EXTENSION))
        .and_then(|stem| stem.strip_suffix('.'))
        .and_then(|stem| stem.split_once('.'))
        .is_some_and(|(folder, suffix)| {
            is_sha256_name(folder) && is_hex_name(suffix, 2 * PARTIAL_NAME_BYTES)
        })
}

/// Whether `name`, an entry of a capture folder's indexes folder, names a scratch index or git's
/// lock file beside one. A name that is not UTF-8 is none.
pub(crate) fn is_scratch_index_file_name(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let index_name = name.strip_suffix(INDEX_LOCK_SUFFIX).unwrap_or(name);
    index_name
        .strip_prefix(SCRATCH_INDEX_PREFIX)
        .and_then(|rest| rest.strip_suffix(SCRATCH_INDEX_EXTENSION))
        .and_then(|rest| rest.strip_suffix('.'))
        .is_some_and(|suffix| is_hex_name(suffix, 2 * super::service::SCRATCH_INDEX_NAME_BYTES))
}

/// The name of the capture folder of the mount lineage `lineage_id` for the repository whose common
/// git folder is `folder`: the sha256 of the lineage's id and the folder's real path as lowercase
/// hex, so every spelling of one folder gives one name and two lineages at one folder never share
/// one. Fails as resolving the path does.
pub(crate) async fn capture_folder_name(
    lineage_id: RepoMountId,
    folder: &Path,
) -> io::Result<String> {
    hashed_real_path(Some(lineage_id.text().as_str().as_bytes()), folder).await
}

/// The sha256 of `folder`'s real path as lowercase hex, so every spelling of one folder gives one
/// name. Fails as resolving the path does.
pub(crate) async fn real_path_name(folder: &Path) -> io::Result<String> {
    hashed_real_path(None, folder).await
}

// The sha256 of `prefix`, when given, then `folder`'s real path, as lowercase hex.
async fn hashed_real_path(prefix: Option<&[u8]>, folder: &Path) -> io::Result<String> {
    let real_folder = canonical_folder_path(folder).await?;
    Ok(path_digest(
        prefix,
        &os_text_stable_bytes(real_folder.as_os_str()),
    ))
}

fn path_digest(prefix: Option<&[u8]>, bytes: &[u8]) -> String {
    let mut digest = Sha256::new();
    if let Some(prefix) = prefix {
        digest.update(prefix);
    }
    digest.update(bytes);
    base16ct::lower::encode_string(&digest.finalize())
}

/// `--git-dir=<folder>`, the argument that runs a call against the git folder `folder`.
pub(crate) fn git_folder_argument(folder: &Path) -> OsString {
    let mut argument = OsString::from("--git-dir=");
    argument.push(folder);
    argument
}

/// The arguments of a call against the git folder `folder`: each of `settings` in turn, then
/// `--git-dir=<folder>` and `arguments`.
pub(crate) fn in_git_folder(
    folder: &Path,
    settings: &[&[&str]],
    arguments: &[&str],
) -> Vec<OsString> {
    settings
        .iter()
        .flat_map(|setting| setting.iter().map(OsString::from))
        .chain([git_folder_argument(folder)])
        .chain(arguments.iter().map(OsString::from))
        .collect()
}

/// `objects` as one entry of git's alternate list, in the C-style quotes git reads there, so a path
/// holding the list's separator or a quote stays one entry. Fails for a path this system cannot
/// give as bytes.
pub(crate) fn quote_alternate(objects: &Path) -> io::Result<PathBuf> {
    let bytes = os_text_bytes(objects.as_os_str())?;
    let mut quoted = Vec::with_capacity(bytes.len() + 2);
    quoted.push(b'"');
    for &byte in bytes.iter() {
        if byte == b'"' || byte == b'\\' {
            quoted.push(b'\\');
        }
        quoted.push(byte);
    }
    quoted.push(b'"');
    path_from_program_output(quoted)
}

#[cfg(test)]
mod tests;
