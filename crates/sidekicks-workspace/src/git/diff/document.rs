//! A reply uses the session's working directory. Review uses the checkout's spelling of a
//! path, even when the session started in a subdirectory. Resolve both on the owning disk.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::artifacts::operations::ArtifactPictureSize;
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::local::DiffFileUnreadableReason;
use sidekicks_contracts::jsonrpc::framing::MessageBody;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::{
    GitObjectId, PROJECT_FILE_GAP_PIECE_BYTES, ProjectFileGapTag, ProjectFileLineRange,
    ProjectFileReadRequest, ProjectFileReadResponse, ProjectWorkingFileReadRequest, ReviewCheckout,
    ReviewFileOrigin,
};
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::path::{
    SavedPathAction, SavedPathPresence, TRANSCRIPT_PATH_BATCH, TranscriptFile, TranscriptPath,
    TranscriptPathResolveRequest,
};
use sidekicks_contracts::wire::attachment;
use sidekicks_contracts::wire::integer::{BoundedInt, SafeInt};
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{PathRules, entry_identity, real_path};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::missing_entry::is_missing_entry;
use sidekicks_std::random_hex::random_hex;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use unicode_normalization::UnicodeNormalization as _;

use super::editor::{
    CheckoutEntry, checkout_entry, creation_time, file_entry, file_offer, open_checkout_file,
};
use super::{DiffError, FilePatch};
use crate::git::is_checkout_path;
use crate::git::process::GitRunner;
use crate::git::turn_snapshot::capture_folder::CaptureFolder;
use crate::git::turn_snapshot::source::CheckoutSource;
use crate::managed::ManagedFile;
use crate::working_folder::{SessionWorkingFolder, WorkingFolderRepository};
use crate::wsl::{Request, Work, distribution_place, require_absolute};

mod gap;
pub mod picture;
pub mod workflow;
mod working;

pub(crate) use gap::snapshot::Snapshots;

/// The artifact reader inspects the already checked file on the machine that owns it.
pub type InspectPicture = fn(&mut File) -> io::Result<Option<ArtifactPictureSize>>;

/// A repository selected on the service side, never by a path from a file request.
#[derive(Serialize, Deserialize)]
pub(crate) enum Repository {
    /// A checked-out session project.
    Checkout(PathBuf),
    /// A workflow's capture folder and any borrowed objects.
    Workflow(Box<CaptureFolder>),
}

/// One read on the filesystem owning the selected bytes.
#[derive(Serialize, Deserialize)]
pub(crate) enum Document {
    /// A file opened directly in Review.
    Working(PathBuf, ReviewCheckout, ProjectWorkingFileReadRequest),
    /// A bounded set of lines in a comparison.
    Gap(Repository, gap::Read),
}

/// Resolves candidate links on the session's own disk, or rechecks just the checkout for a
/// subsequent read. A checkout that disappeared or changed during the check returns `None` so
/// the caller cannot retry against a replacement. Other disk and distribution failures propagate.
pub async fn resolve_paths(
    git: &GitRunner,
    session_id: SessionId,
    place: Option<&Place>,
    repository: &WorkingFolderRepository,
    folder: PathBuf,
    request: Option<TranscriptPathResolveRequest>,
) -> io::Result<Option<(ReviewCheckout, Vec<TranscriptPath>)>> {
    let Some((disk, paths)) = check_paths(
        git,
        place,
        repository.checkout(),
        folder,
        !repository.is_project(),
        request,
    )
    .await?
    else {
        return Ok(None);
    };
    let revision = workspace_revision(session_id, place, repository)?;
    let checkout = ReviewCheckout {
        workspace_id: repository.workspace_id,
        version: checkout_version(&revision, &disk)?,
        workflow_run_id: None,
    };
    Ok(Some((checkout, paths)))
}

async fn check_paths(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    folder: PathBuf,
    is_managed: bool,
    request: Option<TranscriptPathResolveRequest>,
) -> io::Result<Option<(Sha256Hex, Vec<TranscriptPath>)>> {
    if let Some(distribution) = distribution_place(place) {
        let passive = matches!(
            request,
            Some(
                TranscriptPathResolveRequest::Paths { literal: None, .. }
                    | TranscriptPathResolveRequest::Artifact {
                        action: SavedPathAction::Offer | SavedPathAction::Presence,
                        ..
                    }
            )
        );
        let work = Request(Work::ReplyPaths(
            root.to_owned(),
            folder,
            is_managed,
            request,
        ));
        if passive {
            // Rendering prose or a saved version never needs to start a distribution.
            Ok(wsl::request_if_running(git.spawner(), distribution, &work)
                .await?
                .flatten())
        } else {
            wsl::request(git.spawner(), distribution, &work).await
        }
    } else {
        local_paths(root, folder, is_managed, request).await
    }
}

// Only the service owns the session records. A distribution can check their digest against the
// expected checkout version using the identities it reads from its own disk.
fn workspace_revision(
    session_id: SessionId,
    place: Option<&Place>,
    repository: &WorkingFolderRepository,
) -> io::Result<Sha256Hex> {
    digest_canonical_json(&serde_json::json!([
        session_id,
        place,
        repository.workspace_id,
        repository.workspace_updated_at,
        repository.repo_mount_id,
        repository.lineage_id,
        repository.managed_session_id,
        repository.vcs_type,
        repository.common,
        repository.checkout_tree,
    ]))
    .map_err(io::Error::other)
}

fn checkout_version(revision: &Sha256Hex, disk: &Sha256Hex) -> io::Result<Sha256Hex> {
    digest_canonical_json(&serde_json::json!([revision, disk])).map_err(io::Error::other)
}

/// Bind a comparison to the real Git repository and its exact worktree registration.
/// A relink at an unchanged checkout path must not reuse the previous selection.
/// Disk and database failures propagate. Missing or changed owners return none.
pub async fn project_registration(
    git: &GitRunner,
    reads: &DatabaseReadPool,
    folder: &SessionWorkingFolder,
) -> io::Result<Option<Sha256Hex>> {
    let Some(source) = CheckoutSource::project(git, reads, folder).await? else {
        return Ok(None);
    };
    registration(&source, folder).map(Some)
}

/// Bind offers to the checkout that admitted this comparison. Fail on a missing or
/// inconsistent project or a serialization error.
pub fn registration(
    source: &CheckoutSource,
    folder: &SessionWorkingFolder,
) -> io::Result<Sha256Hex> {
    let repo = folder.repository.as_ref().ok_or_else(stale_target)?;
    digest_canonical_json(&serde_json::json!([
        repo.checkout_tree,
        source.common(),
        source.identity().ok_or_else(stale_target)?.text()
    ]))
    .map_err(io::Error::other)
}

/// The checkout's directories and the exact file a native action must still name.
#[derive(Serialize, Deserialize)]
pub(crate) struct ReviewTarget {
    root: PathBuf,
    folder: PathBuf,
    is_managed: bool,
    revision: Sha256Hex,
    expected: ReviewFileOrigin,
}

impl ReviewTarget {
    /// Compare the stored workspace first. Refuse detached and moved workspaces before doing I/O.
    pub(crate) fn new(
        session: SessionId,
        working: &SessionWorkingFolder,
        expected: ReviewFileOrigin,
    ) -> io::Result<Self> {
        let repository = working
            .repository
            .as_ref()
            .filter(|repo| {
                expected.checkout.workflow_run_id.is_none()
                    && repo.workspace_id == expected.checkout.workspace_id
            })
            .ok_or_else(stale_target)?;
        if expected.version.commit.is_some()
            && (!repository.is_project() || repository.vcs_type != VcsType::Git)
        {
            return Err(stale_target());
        }
        Ok(Self {
            root: repository.checkout().to_owned(),
            folder: working.working_folder.clone().ok_or_else(stale_target)?,
            is_managed: !repository.is_project(),
            revision: workspace_revision(session, working.place.as_ref(), repository)?,
            expected,
        })
    }

    /// Recheck the checkout and the regular file on this disk before using its path.
    /// Fail on a disk error, a replaced file or a changed workspace.
    pub(crate) async fn verify_entry(&self, path: &FilesystemPath) -> io::Result<()> {
        if !self.root.is_absolute() || !self.folder.is_absolute() {
            return Err(stale_target());
        }
        let folder = self.folder.clone();
        let is_managed = self.is_managed;
        let path = path.clone();
        let (disk, file) = read_within_ceiling(&self.root, move |root| {
            let disk = checkout_identity(root, &folder)?;
            let file =
                open_checkout_file(root, Path::new(path.as_str()))?.ok_or_else(stale_target)?;
            if is_managed && ManagedFile::checked_facts(&file)?.is_none() {
                return Err(stale_target());
            }
            Ok((disk, file_offer(path, &file)?))
        })
        .await?;
        if checkout_version(&self.revision, &disk)? != self.expected.checkout.version
            || file.version.entry != self.expected.version.entry
        {
            return Err(stale_target());
        }
        Ok(())
    }

    /// Verify immediately before returning the native name, propagating disk and Git errors.
    /// Refuse committed files that no longer match the tip and blob after Git's clean filters.
    pub(crate) async fn verify(&self, git: &GitRunner, path: &FilesystemPath) -> io::Result<()> {
        self.verify_entry(path).await?;
        if let Some(commit) = &self.expected.version.commit {
            let relative = Path::new(path.as_str())
                .strip_prefix(&self.root)
                .ok()
                .and_then(checkout_name)
                .ok_or_else(stale_target)?;
            let blobs = super::branch::working_blobs(
                git,
                None,
                &self.root,
                std::iter::once(relative.as_str()),
            )
            .await
            .map_err(io::Error::other)?;
            let head = super::checkout_head(git, None, &self.root)
                .await
                .map_err(io::Error::other)?;
            if head.as_ref() != Some(&commit.head) || blobs.first() != Some(&commit.blob) {
                return Err(stale_target());
            }
            self.verify_entry(path).await?;
        }
        Ok(())
    }
}

fn stale_target() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "The reviewed file has changed")
}

/// Check a batch on this disk. A disk failure leaves no partial set of links.
pub(crate) async fn local_paths(
    root: &Path,
    folder: PathBuf,
    is_managed: bool,
    request: Option<TranscriptPathResolveRequest>,
) -> io::Result<Option<(Sha256Hex, Vec<TranscriptPath>)>> {
    read_within_ceiling(root, move |root| {
        let disk = match checkout_identity(root, &folder) {
            Ok(disk) => disk,
            Err(error) if unavailable(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let Some(request) = request else {
            return Ok(Some((disk, Vec::new())));
        };
        let (paths, literal, saved) = match request {
            TranscriptPathResolveRequest::Paths { paths, literal, .. } => {
                (paths.into_vec(), literal.is_some(), None)
            }
            TranscriptPathResolveRequest::Artifact { path, action, .. } => {
                (vec![path], true, Some(action))
            }
        };
        let absent = (!literal).then(|| absent_words(&folder, &paths));
        let paths = paths
            .into_iter()
            .enumerate()
            .map(|(index, path)| {
                let target = TranscriptPath {
                    path,
                    file: None,
                    change_candidate: None,
                    presence: None,
                };
                if absent.as_ref().is_some_and(|missing| missing[index]) {
                    Ok(target)
                } else {
                    resolve_one(root, &folder, target, is_managed, literal, saved)
                }
            })
            .collect::<io::Result<_>>();
        match checkout_identity(root, &folder) {
            Ok(after) if after == disk => Ok(Some((disk, paths?))),
            Ok(_) => Ok(None),
            Err(error) if unavailable(&error) => Ok(None),
            Err(error) => Err(error),
        }
    })
    .await
}

// A name without an extension can also be an ordinary word in a paragraph. Rule out
// missing words with one directory listing, retaining only the batch's own candidates.
// A possible match still needs the same containment and file checks as an explicit path.
fn absent_words(folder: &Path, paths: &[FilesystemPath]) -> Vec<bool> {
    let mut absent = vec![false; paths.len()];
    let mut words = HashMap::<String, Vec<usize>>::new();
    let key = |name: &str| {
        let native = PathRules::NATIVE.environment_name_key(name);
        fold_name(&native.nfd().collect::<String>())
    };
    for (index, path) in paths.iter().enumerate() {
        let name = path.as_str();
        if name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
        {
            words.entry(key(name)).or_default().push(index);
        }
    }
    if words.len() < 2 {
        return absent;
    }
    let Ok(entries) = std::fs::read_dir(folder) else {
        return absent;
    };
    // An incomplete or very large directory falls back to checking the names directly.
    let limit = words.len().saturating_mul(TRANSCRIPT_PATH_BATCH);
    for (index, entry) in entries.enumerate() {
        if index >= limit || words.is_empty() {
            return absent;
        }
        let Ok(entry) = entry else { return absent };
        if let Some(name) = entry.file_name().to_str() {
            words.remove(&key(name));
        }
    }
    for index in words.into_values().flatten() {
        absent[index] = true;
    }
    absent
}

// An id alone can survive a rename or be recycled. Include the resolved names, on the
// filesystem that owns them, and never send those names or file ids to the desktop.
fn checkout_identity(root: &Path, folder: &Path) -> io::Result<Sha256Hex> {
    if !folder.starts_with(root) || real_path(root)? != root || real_path(folder)? != folder {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "The working folder no longer matches its checkout",
        ));
    }
    let key = |path: &Path| -> io::Result<_> {
        let entry = entry_identity(path)?;
        if !entry.is_folder {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "The checkout folder is unavailable",
            ));
        }
        let name: PathBuf = PathRules::NATIVE
            .comparable_components(path)
            .into_iter()
            .collect();
        let Ok(text) = name.into_os_string().into_string() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The folder name is not UTF-8",
            ));
        };
        let created = creation_time(&entry.metadata);
        Ok((text, entry.identity.to_string(), created))
    };
    let directory = (folder != root).then(|| key(folder)).transpose()?;
    digest_canonical_json(&serde_json::json!([key(root)?, directory])).map_err(io::Error::other)
}

fn resolve_one(
    root: &Path,
    folder: &Path,
    mut target: TranscriptPath,
    is_managed: bool,
    literal: bool,
    saved: Option<SavedPathAction>,
) -> io::Result<TranscriptPath> {
    let candidate = target.path.as_str();
    let (text, line, column) = if literal {
        (candidate, None, None)
    } else {
        let text = candidate.strip_prefix('@').unwrap_or(candidate);
        match coordinate(text) {
            Some((prefix, last)) => match coordinate(prefix) {
                Some((path, first)) => (path, Some(first), Some(last)),
                None => (prefix, Some(last), None),
            },
            None => (text, None, None),
        }
    };
    let joined = folder.join(text);
    let Some(relative) = checkout_relative(root, &joined)? else {
        return Ok(target);
    };
    if !is_checkout_path(relative) {
        return Ok(target);
    }
    if let Some(action) = saved {
        match checkout_entry(root, &joined) {
            Ok(CheckoutEntry::Missing) => target.presence = Some(SavedPathPresence::Deleted),
            Ok(CheckoutEntry::File(file)) => {
                if ManagedFile::checked_facts(&file)?.is_none() {
                    return Ok(target);
                }
                let Some(path) = checkout_name(relative) else {
                    return Ok(target);
                };
                let Some(absolute) = joined
                    .to_str()
                    .and_then(|name| FilesystemPath::new(name.to_owned()).ok())
                else {
                    return Ok(target);
                };
                if action == SavedPathAction::Presence {
                    target.presence = Some(SavedPathPresence::Present {
                        entry: file_entry(&absolute, &file)?,
                    });
                } else {
                    target.file = Some(TranscriptFile {
                        path,
                        line: None,
                        column: None,
                        open_file: Some(file_offer(absolute, &file)?),
                    });
                }
            }
            Ok(CheckoutEntry::Unavailable) => {}
            Err(error) if unavailable(&error) => {}
            Err(error) => return Err(error),
        }
        return Ok(target);
    }
    target.file = checked_file(root, &joined, is_managed, line, column)?;
    if literal {
        // Keep only the supplied name in checkout coordinates. A missing file, a link
        // outside the checkout and a denied read all give the same lexical answer.
        target.change_candidate = checkout_name(relative)
            .filter(|name| target.file.as_ref().is_none_or(|file| &file.path != name));
    }
    Ok(target)
}

// A drive or folder can be printed in another case. Check only a prefix the native
// rules consider equal and verify it names this checkout before resolving a child.
fn checkout_relative<'a>(root: &Path, path: &'a Path) -> io::Result<Option<&'a Path>> {
    if let Ok(relative) = path.strip_prefix(root) {
        return Ok(Some(relative));
    }
    if !PathRules::NATIVE.is_within(root, path) {
        return Ok(None);
    }
    let mut parts = path.components();
    let prefix: PathBuf = parts.by_ref().take(root.components().count()).collect();
    match real_path(&prefix) {
        Ok(resolved) => Ok((resolved == root).then_some(parts.as_path())),
        Err(error) if unavailable(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn checked_file(
    root: &Path,
    joined: &Path,
    is_managed: bool,
    line: Option<SafeInt<1>>,
    column: Option<SafeInt<1>>,
) -> io::Result<Option<TranscriptFile>> {
    let path = match real_path(joined) {
        Ok(path) => path,
        Err(error) if unavailable(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    match open_checkout_file(root, &path) {
        Ok(None) => return Ok(None),
        Ok(Some(file)) => {
            if is_managed && ManagedFile::checked_facts(&file)?.is_none() {
                return Ok(None);
            }
        }
        Err(error) if unavailable(&error) => return Ok(None),
        Err(error) => return Err(error),
    }
    let relative = path
        .strip_prefix(root)
        .expect("the checked file is in the checkout");
    let Some(relative) = checkout_name(relative) else {
        return Ok(None);
    };
    Ok(Some(TranscriptFile {
        path: relative,
        line,
        column,
        open_file: None,
    }))
}

fn checkout_name(relative: &Path) -> Option<FilesystemPath> {
    // A lossy replacement could select another file. Normalize redundant separators and dots
    // only after the path has passed the checkout's component checks.
    relative.to_str()?;
    let name: PathBuf = relative.components().collect();
    FilesystemPath::new(PathRules::NATIVE.posix_form(&name)).ok()
}

fn unavailable(error: &io::Error) -> bool {
    is_missing_entry(error)
        || sidekicks_platforms::is_link_loop(error)
        || matches!(
            error.kind(),
            io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidInput
        )
}

fn coordinate(text: &str) -> Option<(&str, SafeInt<1>)> {
    let (path, digits) = text.rsplit_once(':')?;
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((path, SafeInt::new(digits.parse().ok()?)?))
}

/// Keep a note's one-line quote within one piece, including the ellipsis.
pub(super) fn note_excerpt(line: &str) -> String {
    excerpt(line, line.len() > PROJECT_FILE_GAP_PIECE_BYTES)
}

fn excerpt(line: &str, more: bool) -> String {
    if !more {
        return line.to_owned();
    }
    let end = line.floor_char_boundary(PROJECT_FILE_GAP_PIECE_BYTES - "…".len());
    format!("{}…", &line[..end])
}

/// Quote unchanged context only from a patch in a previously checked comparison.
/// Return one quote per requested line in order, sharing the verified index
/// only within this call. Missing lines have no quote. Disk and Git failures propagate.
pub async fn read_note_gaps(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    patch: &FilePatch,
    commit: Option<&GitObjectId>,
    lines: &[SafeInt<1>],
) -> Result<Vec<Option<String>>, DiffError> {
    let (Some(side), Some(blob)) = (patch.gap_side(commit), &patch.new_blob_id) else {
        return Ok(vec![None; lines.len()]);
    };
    // A private batch id cannot reuse or issue a renderer's proof. Keep it
    // on the owning disk only until the final line or the first failed check.
    let key = ProjectFileGapTag::new(random_hex(32).map_err(io::Error::other)?)
        .expect("32 random bytes are 64 lowercase hex digits");
    let path = FilesystemPath::new(patch.path.clone())?;
    let mut excerpts = Vec::with_capacity(lines.len());
    for (index, &line) in lines.iter().enumerate() {
        let file = gap::Read {
            path: path.clone(),
            blob: blob.clone(),
            side: side.clone(),
            lines: ProjectFileLineRange {
                from: line,
                count: BoundedInt::new(1).expect("a page can hold one line"),
                offset: None,
            },
            key: key.clone(),
            retain: index + 1 < lines.len(),
        };
        let result = Document::Gap(Repository::Checkout(root.to_owned()), file)
            .read(git, place, None)
            .await?;
        let ProjectFileReadResponse::Lines {
            lines: page,
            next_offset,
            ..
        } = result
        else {
            return Ok(vec![None; lines.len()]);
        };
        excerpts.push(
            page.as_slice()
                .first()
                .map(|text| excerpt(text, next_offset.is_some())),
        );
    }
    Ok(excerpts)
}

/// Read the checked working file or a comparison in this checkout. Disk and Git
/// failures propagate from the machine that owns it.
pub async fn read_document(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    checkout: ReviewCheckout,
    request: ProjectFileReadRequest,
    inspect: InspectPicture,
) -> Result<ProjectFileReadResponse, DiffError> {
    let document = match request {
        ProjectFileReadRequest::WorkingFile(file) => {
            Document::Working(root.to_owned(), checkout, file)
        }
        ProjectFileReadRequest::Gap(file) => {
            Document::Gap(Repository::Checkout(root.to_owned()), file.into())
        }
    };
    document.read(git, place, Some(inspect)).await
}

impl Document {
    /// Only the bounded result crosses the distribution stream. Local and transport
    /// errors return to the service's one retry.
    pub(crate) async fn read(
        self,
        git: &GitRunner,
        place: Option<&Place>,
        inspect: Option<InspectPicture>,
    ) -> Result<ProjectFileReadResponse, DiffError> {
        let Some(distribution) = distribution_place(place) else {
            return self.read_local(git, inspect).await;
        };
        let passive = matches!(&self, Self::Working(_, _, file) if file.picture.is_some());
        let work = Request(Work::Document(Box::new(self)));
        if passive {
            return Ok(wsl::request_if_running_with(
                git.spawner(),
                distribution,
                &work,
                read_reply,
            )
            .await?
            .unwrap_or(ProjectFileReadResponse::Stale {}));
        }
        let mut stream = wsl::open(git.spawner(), distribution, &work).await?;
        Ok(read_reply(&mut stream).await?)
    }

    /// Send the same bounded attachment framing as the outer read.
    /// A local read or transport error closes this operation.
    pub(crate) async fn serve(
        self,
        git: &GitRunner,
        inspect: InspectPicture,
        mut stream: WslStream,
    ) -> io::Result<()> {
        let reply = self
            .read_local(git, Some(inspect))
            .await
            .map_err(io::Error::other)?;
        let (json, attachments) = attachment::write(&reply)?;
        let bytes = MessageBody {
            json: json.into(),
            attachments,
        }
        .encode()
        .map_err(io::Error::other)?;
        stream.reply_bytes(&bytes).await
    }

    async fn read_local(
        self,
        git: &GitRunner,
        inspect: Option<InspectPicture>,
    ) -> Result<ProjectFileReadResponse, DiffError> {
        match self {
            Self::Working(root, checkout, file) => {
                require_absolute(&root)?;
                let header = if file.picture.is_some() && file.window.is_none() {
                    Some(inspect.ok_or(DiffError::Incomplete)?)
                } else {
                    None
                };
                Ok(
                    working::checked(&root, file.path, file.window.is_some(), move |checked| {
                        working::read_window(checked, checkout, file.window.as_ref(), header)
                    })
                    .await?,
                )
            }
            Self::Gap(repository, file) => gap::read(git, repository, file).await,
        }
    }
}

async fn read_reply(stream: &mut WslStream) -> io::Result<ProjectFileReadResponse> {
    let bytes = stream.read_bytes_reply().await?;
    let body = MessageBody::decode(bytes).map_err(io::Error::other)?;
    attachment::parse_received(&body.json, body.attachments).map_err(io::Error::other)
}

fn unreadable(reason: DiffFileUnreadableReason) -> ProjectFileReadResponse {
    ProjectFileReadResponse::Unreadable { reason }
}
