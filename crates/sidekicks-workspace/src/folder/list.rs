//! The machine's folders, listed for another device's `Open folder…` (`machine.folder.list`): the
//! folder in view, the path down to it, and its folders in the order the person's language sorts
//! names, each marked when it is a git repository's own top level.
//!
//! - The listing starts at the home folder of the account the service runs as, leaves hidden
//!   folders out unless asked, and is cut only where it would overflow one message, with `more`
//!   saying the filter would narrow further.
//! - A read of the folder that fails in a way another moment can clear is tried once more; a read
//!   that still fails is refused with the system's own reason.
//! - Every file read is held to the bounded read's ceiling, off tokio's workers: the folder's own
//!   read past it is refused `notReadable`, an entry's read past it leaves that entry out, and a
//!   repository check whose resolve passes it lists its folder as no repository, each logged, so
//!   one hung network folder inside the one in view never holds or empties the list.
//! - Git is asked, one folder at a time and as many at once as the machine has processors, whether
//!   a folder is a repository's top level; git's files are never read. A check that runs out of
//!   time lists its folder as no repository.
//! - macOS and Linux have no top level above their folders and no WSL distribution, so both are
//!   refused.

use std::cmp::Ordering;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs::Metadata;
use std::io;
use std::path::{Component, Path, PathBuf};

use icu_collator::options::CollatorOptions;
use icu_collator::preferences::CollationNumericOrdering;
use icu_collator::{Collator, CollatorBorrowed, CollatorPreferences};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::jsonrpc::page::{PAGE_MAX_BYTES, count_entries_fitting_one_frame};
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::folders::{
    DistributionFile, MachineFolderListEntry, MachineFolderListFolderRequest,
    MachineFolderListFolderResponse, MachineFolderListRequest, MachineFolderListResponse,
    MachineFolderListTopResponse, MachineFolderNativePathRequest, MachineFolderNativePathResponse,
    MachineFolderPathSegment, MachineFolderTopEntry, RepoMountRootResolutionReason,
};
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::list::{BoundedVec, UniqueList};
use sidekicks_contracts::wire::text::TextError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::{
    LocaleCategory, PathRules, is_hidden_entry, path_from_program_output, resolve_path,
    system_locale,
};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::missing_entry::is_missing_entry;
use sidekicks_std::processor_bound::{map_with_processor_bound, processor_count};
use sidekicks_std::retry::read::{is_retryable_read_failure, read_with_one_retry};
use sidekicks_std::settle_all::SettleFailures;

use crate::folder::canonical_path::canonical_folder_path;
use crate::git::diff::document::ReviewTarget;
use crate::git::diff::document::workflow::WorkflowFolder;
use crate::git::process::{GitCall, GitError, GitRunner, background_read, strip_line_end};
use crate::repo::errors::RepoRefusal;
use crate::repo::root_resolver::{ROOT_RESOLUTION_GIT_TIMEOUT, refusal_of_filesystem_failure};
use crate::working_folder::SessionWorkingFolder;
use crate::wsl::{self, Request, Work, native_place};
use sidekicks_platforms::wsl::{distributions, drive_roots};

/// Why a folder listing failed.
#[derive(Debug, thiserror::Error)]
pub enum FolderListError {
    /// The request was refused: the top level, a WSL distribution, a path naming no complete
    /// location, or a folder that cannot be read, with the system's reason.
    #[error(transparent)]
    Refused(#[from] RepoRefusal),
    /// The folder in view has a path the wire cannot carry.
    #[error("the folder's path is longer than the wire carries")]
    PathNotSendable(#[source] TextError),
    /// The task sorting names in the person's language was interrupted.
    #[error("the folder names could not be sorted")]
    Sort(#[from] tokio::task::JoinError),
    /// git could not check one or more folders: it could not start, was ended, or printed what
    /// cannot be read.
    #[error(transparent)]
    RepositoryCheck(#[from] SettleFailures<RepositoryCheckError>),
}

/// Why one folder's repository check failed.
#[derive(Debug, thiserror::Error)]
pub enum RepositoryCheckError {
    /// git could not answer: it could not start, was ended, or printed what cannot be read.
    #[error("git could not check whether a folder is a repository")]
    Git(#[from] GitError),
    /// The folder or the top level git printed could not be resolved for the comparison.
    #[error("a folder could not be resolved to compare it with git's top level")]
    Resolve(#[from] io::Error),
}

/// The service-selected owner of a session file or a workflow editor offer.
#[derive(PartialEq, Eq)]
pub enum NativeFolder {
    /// The session's current working folder.
    Session(SessionWorkingFolder),
    /// The original run's execution folder, independent of later session moves.
    Workflow(WorkflowFolder),
}

/// Lists the machine's folders for another device's folder chooser.
pub struct FolderListService {
    home_folder: PathBuf,
    git: GitRunner,
}

impl FolderListService {
    /// The listing starting at `home_folder`, the home folder of the account the service runs as,
    /// asking `git` which folders are repositories.
    pub fn new(home_folder: PathBuf, git: GitRunner) -> Self {
        Self { home_folder, git }
    }

    /// Resolve a native path for an editor or file manager on the owning disk.
    /// Refuse failed translations and Review files that changed identity or checkout.
    pub async fn native_path(
        &self,
        request: MachineFolderNativePathRequest,
        folder: Option<&NativeFolder>,
    ) -> Result<MachineFolderNativePathResponse, RepoRefusal> {
        let (place, path, review) = match request {
            MachineFolderNativePathRequest::Project { place, path } => {
                (Some(Place::Wsl(place)), path, None)
            }
            MachineFolderNativePathRequest::Session {
                session_id,
                path,
                review,
            } => match (folder, review) {
                (Some(NativeFolder::Session(folder)), review) => {
                    let target = review
                        .map(|origin| ReviewTarget::new(session_id, folder, origin))
                        .transpose()
                        .map_err(|error| refusal_of_filesystem_failure(&error))?;
                    (folder.place.clone(), path, target)
                }
                (Some(NativeFolder::Workflow(folder)), Some(origin)) => {
                    let target = folder
                        .target(&self.git, session_id, origin)
                        .await
                        .map_err(|error| refusal_of_filesystem_failure(&error))?;
                    (folder.place.clone(), path, Some(target))
                }
                _ => {
                    return Err(RepoRefusal::RootResolutionFailed {
                        reason: RepoMountRootResolutionReason::NotReadable,
                        detail: None,
                    });
                }
            },
        };
        let Some(Place::Wsl(place)) = place else {
            if let Some(target) = review {
                target
                    .verify(&self.git, &path)
                    .await
                    .map_err(|error| refusal_of_filesystem_failure(&error))?;
            }
            return Ok(MachineFolderNativePathResponse {
                path,
                wsl: None,
                reveal_parent: None,
            });
        };
        let reviewed = review.is_some();
        let (windows, user): (String, String) = sidekicks_platforms::wsl::request(
            self.git.spawner(),
            &place,
            &Request(Work::NativePath(path.clone(), review.map(Box::new))),
        )
        .await
        .map_err(|error| refusal_of_filesystem_failure(&error))?;
        let reveal_parent = windows
            .chars()
            .any(|ch| ('\u{f001}'..='\u{f07f}').contains(&ch))
            .then(True::default);
        let share = sidekicks_platforms::distribution_of(Path::new(&windows));
        // Drive roots are already native at admission. An unrelated share, host path or a name
        // which changes under WSL's character escaping cannot redeem a distribution file.
        if reviewed
            && !share.as_ref().is_some_and(|unc| {
                unc.distro.eq_ignore_ascii_case(place.distro.as_str())
                    && unc.linux_path == path.as_str()
            })
        {
            return Err(RepoRefusal::RootResolutionFailed {
                reason: RepoMountRootResolutionReason::NotReadable,
                detail: None,
            });
        }
        let wsl = share.map(|_| DistributionFile {
            distro: place.distro,
            user,
            path,
        });
        let path = FilesystemPath::new(windows).map_err(|error| {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the translated folder path cannot be sent"
            );
            RepoRefusal::RootResolutionFailed {
                reason: RepoMountRootResolutionReason::PathTooLong,
                detail: None,
            }
        })?;
        Ok(MachineFolderNativePathResponse {
            path,
            wsl,
            reveal_parent,
        })
    }

    /// Lists drives and distributions at the top, then opens folders in their own place.
    pub async fn list(
        &self,
        request: MachineFolderListRequest,
    ) -> Result<MachineFolderListResponse, FolderListError> {
        let MachineFolderListRequest::Folder(mut request) = request else {
            if native_place().is_none() {
                return Err(RepoRefusal::TopLevelNotOffered.into());
            }
            let mut entries = Vec::new();
            for root in drive_roots().map_err(|error| refused(&error))? {
                let path = wire_path(root.as_os_str()).map_err(FolderListError::PathNotSendable)?;
                entries.push(MachineFolderTopEntry::Drive { path });
            }
            let distributions = distributions(self.git.spawner())
                .await
                .map_err(|error| refused(&error))?;
            entries.extend(
                distributions
                    .into_iter()
                    .filter(|row| row.version == 2)
                    .map(|row| MachineFolderTopEntry::Distribution { place: row.place }),
            );
            return Ok(MachineFolderListResponse::Top(
                MachineFolderListTopResponse {
                    top: True::default(),
                    entries: UniqueList::new(entries)
                        .expect("drives and distributions have distinct names"),
                },
            ));
        };
        let place = if let Some(path) = request.path.as_ref() {
            let (path, place) =
                wsl::locate(self.git.spawner(), path, request.place.as_ref()).await?;
            request.path = Some(path);
            place
        } else if let Some(place) = request.place.as_ref() {
            Some(Place::Wsl(
                wsl::distribution(self.git.spawner(), place).await?,
            ))
        } else {
            native_place()
        };
        request.place = None;
        let mut listing = match &place {
            Some(Place::Wsl(place)) => {
                wsl::repository(&self.git, place, Work::List(request)).await?
            }
            _ => self.local_listing(request).await?,
        };
        if place.is_some() {
            let mut segments = listing.segments.into_vec();
            segments.insert(0, MachineFolderPathSegment::Top {});
            listing.segments = BoundedVec::new(segments).expect("a folder has a root");
        }
        if let Some(Place::Wsl(distro)) = &place {
            let path = listing.path.as_str();
            let host = sidekicks_platforms::wsl::host_path(Some(distro), Path::new(path));
            // WSL escapes names into the private-use range. An ambiguous name must
            // never choose a different folder in a field that cannot carry a place.
            listing.host_path = sidekicks_platforms::distribution_of(&host)
                .filter(|decoded| {
                    decoded.distro == distro.distro.as_str() && decoded.linux_path == path
                })
                .and_then(|_| wire_path(host.as_os_str()).ok());
        }
        listing.place = place;
        Ok(MachineFolderListResponse::Folder(listing))
    }

    /// List a folder on this disk. Fail if it cannot be read, sorted or checked for repositories.
    pub(crate) async fn local_listing(
        &self,
        request: MachineFolderListFolderRequest,
    ) -> Result<MachineFolderListFolderResponse, FolderListError> {
        let folder = self.folder_in_view(request.path.as_ref())?;
        let filter = request
            .filter
            .as_ref()
            .map(|filter| fold_name(filter.as_str()))
            .filter(|filter| !filter.is_empty());
        let is_hidden_shown = request.show_hidden == Some(true);

        let mut candidate_names = read_with_one_retry(
            || {
                let filter = filter.clone();
                read_within_ceiling(&folder, move |folder| {
                    read_candidate_names(folder, filter.as_deref())
                })
            },
            is_retryable_read_failure,
        )
        .await
        .map_err(|error| refused(&error))?;
        let candidate_names = tokio::task::spawn_blocking(move || {
            sort_folder_names(&mut candidate_names, &folder_name_collator());
            candidate_names
        })
        .await?;
        // Cut to one message before git is asked, so no folder past the cut costs a git call.
        let (candidates, more) =
            read_page_entries(&folder, candidate_names, is_hidden_shown).await?;
        let entries = map_with_processor_bound(
            candidates,
            "checking which folders are repositories",
            |(path, entry)| self.mark_repository(path, entry),
        )
        .await?;

        Ok(MachineFolderListFolderResponse {
            top: None,
            place: None,
            path: wire_path(folder.as_os_str()).map_err(FolderListError::PathNotSendable)?,
            host_path: None,
            segments: segments_of(&folder, &self.home_folder)?,
            entries,
            more,
        })
    }

    // The folder the request names, `.` and `..` folded as typed and no link followed, so the
    // folder in view keeps the address the person walked; the home folder when it names none. A
    // relative path, `~` or a Windows root with no drive would be completed from the daemon's own
    // state, so it is refused, and the home folder is held to the same rule.
    fn folder_in_view(&self, requested: Option<&FilesystemPath>) -> Result<PathBuf, RepoRefusal> {
        let not_absolute = || RepoRefusal::RootResolutionFailed {
            reason: RepoMountRootResolutionReason::NotAbsolute,
            detail: None,
        };
        let Some(requested) = requested else {
            return if PathRules::NATIVE.names_complete_location(&self.home_folder.to_string_lossy())
            {
                Ok(self.home_folder.clone())
            } else {
                Err(not_absolute())
            };
        };
        if !PathRules::NATIVE.names_complete_location(requested.as_str()) {
            return Err(not_absolute());
        }
        resolve_path(requested.as_str())
            .map(PathBuf::from)
            .map_err(|error| refusal_of_filesystem_failure(&error))
    }

    // `entry` with git's answer for the folder at `path`.
    async fn mark_repository(
        &self,
        path: PathBuf,
        mut entry: MachineFolderListEntry,
    ) -> Result<MachineFolderListEntry, RepositoryCheckError> {
        entry.is_repository = self.is_repository(&path).await?;
        Ok(entry)
    }

    // A repository's own top level, as git reports it; a folder inside one, or in none, is not.
    async fn is_repository(&self, folder: &Path) -> Result<bool, RepositoryCheckError> {
        let call = GitCall::read(background_read(folder, &["rev-parse", "--show-toplevel"]))
            .with_timeout(Some(ROOT_RESOLUTION_GIT_TIMEOUT));
        let output = match self.git.run(None, call).await {
            Ok(output) => output,
            // git answered with a refusal: no repository, a bare one, a folder it cannot read.
            Err(GitError::Exited { code: Some(_), .. }) => return Ok(false),
            Err(timed_out @ GitError::TimedOut { .. }) => {
                tracing::warn!(
                    error = &timed_out as &(dyn Error + 'static),
                    folder = %folder.display(),
                    "a folder's repository check got no answer in time; it lists as no repository"
                );
                return Ok(false);
            }
            Err(
                failure @ (GitError::Exited { code: None, .. }
                | GitError::NotFound
                | GitError::Start(_)
                | GitError::OutputTooLarge { .. }
                | GitError::Read(_)
                | GitError::PathText(_)
                | GitError::UnreadableVersion
                | GitError::NotStartable),
            ) => return Err(failure.into()),
        };
        let top_level =
            path_from_program_output(strip_line_end(output.stdout)).map_err(GitError::PathText)?;
        // Both resolved and in the system's comparable form, since git prints the top level with
        // each link resolved, and with forward slashes on Windows.
        let keys = async {
            Ok::<_, io::Error>(
                canonical_folder_path(&top_level).await? == canonical_folder_path(folder).await?,
            )
        };
        match keys.await {
            Ok(is_top_level) => Ok(is_top_level),
            Err(timed_out) if timed_out.kind() == io::ErrorKind::TimedOut => {
                tracing::warn!(
                    error = &timed_out as &(dyn Error + 'static),
                    folder = %folder.display(),
                    "a folder's repository check could not resolve it in time; it lists as no \
                     repository"
                );
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }
}

impl From<FolderListError> for HandlerError {
    /// A refusal is answered with its code. An unsendable path, interrupted sort or failed
    /// repository check is a fault.
    fn from(error: FolderListError) -> Self {
        match error {
            FolderListError::Refused(refusal) => Self::Refused(refusal.into()),
            fault @ (FolderListError::PathNotSendable(_)
            | FolderListError::Sort(_)
            | FolderListError::RepositoryCheck(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

// A read of the folder or of an entry, failed after its retry, as the listing's refusal.
fn refused(error: &io::Error) -> FolderListError {
    FolderListError::Refused(refusal_of_filesystem_failure(error))
}

// The folders among `names`, sorted already, that fit one message, with their paths, and whether
// a folder is left past the cut. The names are read as the page fills, in batches that double from
// the processor count, so the reads stop within one batch of the cut, never at the folder's end.
async fn read_page_entries(
    folder: &Path,
    names: Vec<OsString>,
    is_hidden_shown: bool,
) -> Result<(Vec<(PathBuf, MachineFolderListEntry)>, bool), FolderListError> {
    let mut names = names.into_iter();
    let mut candidates = Vec::new();
    let mut entry_bytes = Vec::new();
    let mut batch_size = processor_count();
    loop {
        let batch: Vec<OsString> = names.by_ref().take(batch_size).collect();
        if batch.is_empty() {
            return Ok((candidates, false));
        }
        let shown = map_with_processor_bound(batch, "reading the entries of a folder", |name| {
            read_folder_entry(folder, name, is_hidden_shown)
        })
        .await
        .map_err(|failures| match failures {
            SettleFailures::One(error) => refused(&error),
            SettleFailures::Many { failures, .. } => refused(&failures[0]),
        })?;
        for (path, entry) in shown
            .into_iter()
            .flatten()
            .filter_map(|name| entry_of(folder, &name))
        {
            entry_bytes.push(
                json_utf8_byte_length(&entry)
                    .expect("a folder entry of paths and a flag serializes to JSON"),
            );
            candidates.push((path, entry));
        }
        let fitted = count_entries_fitting_one_frame(
            &entry_bytes,
            entry_bytes.len(),
            PAGE_MAX_BYTES,
            |bytes| Ok(*bytes),
        )
        .expect("a counted length needs no serializing");
        if fitted < candidates.len() {
            candidates.truncate(fitted);
            return Ok((candidates, true));
        }
        batch_size = batch_size.saturating_mul(2);
    }
}

// The names in `folder` that may be folders, its folders and its links, by the type the listing
// gives without reading each entry, and only those whose folded name holds `filter`.
fn read_candidate_names(folder: &Path, filter: Option<&str>) -> io::Result<Vec<OsString>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(filter) = filter
            && !fold_name(&name.to_string_lossy()).contains(filter)
        {
            continue;
        }
        let entry_type = match entry.file_type() {
            Ok(entry_type) => entry_type,
            // Gone since the listing named it.
            Err(error) if is_missing_entry(&error) => continue,
            Err(error) => return Err(error),
        };
        if entry_type.is_dir() || entry_type.is_symlink() {
            names.push(name);
        }
    }
    Ok(names)
}

// `name` when `folder`'s entry of that name is a folder, or a link to one, that the listing shows:
// hidden ones only when `is_hidden_shown`. Its read is held to the bounded read's ceiling; an
// entry gone since the listing, or whose read gets no answer in time (logged), is left out. Fails
// with the entry's read failure.
async fn read_folder_entry(
    folder: &Path,
    name: OsString,
    is_hidden_shown: bool,
) -> io::Result<Option<OsString>> {
    let path = folder.join(&name);
    let read = read_with_one_retry(
        || {
            let name = name.clone();
            read_within_ceiling(&path, move |path| {
                // The entry's own facts, no link followed, so a link's hidden mark is its own.
                let metadata = match std::fs::symlink_metadata(path) {
                    Ok(metadata) => metadata,
                    Err(error) if is_missing_entry(&error) => return Ok(false),
                    Err(error) => return Err(error),
                };
                Ok((is_hidden_shown || !is_hidden_entry(&name, &metadata))
                    && is_folder(path, &metadata))
            })
        },
        is_retryable_read_failure,
    )
    .await;
    match read {
        Ok(is_shown) => Ok(is_shown.then_some(name)),
        Err(timed_out) if timed_out.kind() == io::ErrorKind::TimedOut => {
            tracing::warn!(
                error = &timed_out as &(dyn Error + 'static),
                entry = %path.display(),
                "a folder entry's read got no answer in time; it is left out of the listing"
            );
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

// A folder, or a link to one; a link whose target cannot be read, whatever the reason (it leads
// nowhere, loops, lacks access, or sits on a network folder that failed), is no folder, never the
// listing's failure, and any reason but leading nowhere is logged.
fn is_folder(path: &Path, metadata: &Metadata) -> bool {
    if metadata.is_dir() {
        return true;
    }
    if !metadata.is_symlink() {
        return false;
    }
    match std::fs::metadata(path) {
        Ok(target) => target.is_dir(),
        Err(error) => {
            if !is_missing_entry(&error) {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    link = %path.display(),
                    "a link's target could not be read; it lists as no folder"
                );
            }
            false
        }
    }
}

// The collator of the person's language with numbers ordered by value, read once per listing.
fn folder_name_collator() -> CollatorBorrowed<'static> {
    // No locale is the POSIX locale, which orders by the root collation.
    numeric_collator(
        system_locale(LocaleCategory::Messages)
            .map_or_else(CollatorPreferences::default, CollatorPreferences::from),
    )
}

// The collator `preferences` name with numbers ordered by value, so `build-9` comes before
// `build-10`; the root collation, which every language's order tailors, where the compiled data
// cannot build one for them.
fn numeric_collator(mut preferences: CollatorPreferences) -> CollatorBorrowed<'static> {
    preferences.numeric_ordering = Some(CollationNumericOrdering::True);
    Collator::try_new(preferences, CollatorOptions::default()).unwrap_or_else(|error| {
        tracing::warn!(
            error = &error as &(dyn Error + 'static),
            "the language's collation could not be built; folders list in the root order"
        );
        let mut root = CollatorPreferences::default();
        root.numeric_ordering = Some(CollationNumericOrdering::True);
        Collator::try_new(root, CollatorOptions::default())
            .expect("the root collation is in the compiled data")
    })
}

// `names` in `collator`'s order, names it ranks equal (`build-01` and `build-1` under numeric
// order) by their bytes, so the order is total; bytes that are not UTF-8 compare as U+FFFD.
fn sort_folder_names(names: &mut [OsString], collator: &CollatorBorrowed<'_>) {
    names.sort_by(|left, right| folder_name_order(collator, left, right));
}

fn folder_name_order(collator: &CollatorBorrowed<'_>, left: &OsStr, right: &OsStr) -> Ordering {
    let (left, right) = (left.as_encoded_bytes(), right.as_encoded_bytes());
    collator
        .compare_utf8(left, right)
        .then_with(|| left.cmp(right))
}

// The entry of `folder`'s folder `name`, with its path kept as bytes for git; `None`, logged, for a
// path the wire's cap refuses, longer than macOS and Linux open whole but one Windows still opens.
fn entry_of(folder: &Path, name: &OsStr) -> Option<(PathBuf, MachineFolderListEntry)> {
    let path = folder.join(name);
    match (wire_path(name), wire_path(path.as_os_str())) {
        (Ok(wire_name), Ok(wire_folder)) => Some((
            path,
            MachineFolderListEntry {
                name: wire_name,
                path: wire_folder,
                is_repository: false,
            },
        )),
        (Err(error), _) | (_, Err(error)) => {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "a folder whose path the wire cannot carry is left out of a listing"
            );
            None
        }
    }
}

// The path from its root down, each step pressable, the last the folder itself. A Windows drive or
// share and the root after it are one step.
fn segments_of(
    folder: &Path,
    home: &Path,
) -> Result<BoundedVec<MachineFolderPathSegment, 1, { usize::MAX }>, FolderListError> {
    let mut walked = PathBuf::new();
    let mut segments = Vec::new();
    for component in folder.components() {
        walked.push(component);
        let name = match component {
            Component::Prefix(_) => continue,
            Component::RootDir => walked.as_os_str(),
            Component::CurDir | Component::ParentDir | Component::Normal(_) => {
                component.as_os_str()
            }
        };
        segments.push(MachineFolderPathSegment::Folder {
            name: wire_path(name).map_err(FolderListError::PathNotSendable)?,
            path: wire_path(walked.as_os_str()).map_err(FolderListError::PathNotSendable)?,
            home: (walked == home).then(True::default),
        });
    }
    Ok(BoundedVec::new(segments).expect("a complete location's root is its first segment"))
}

// A path as the wire carries it: its text, each sequence that is not UTF-8 one U+FFFD.
fn wire_path(path: &OsStr) -> Result<FilesystemPath, TextError> {
    FilesystemPath::new(path.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use rstest::rstest;
    use sidekicks_contracts::repo::folders::{
        MachineFolderListFolderRequest, MachineFolderListRequest, MachineFolderListResponse,
    };
    use sidekicks_platforms::real_path;
    use sidekicks_std::file::bounded_read::stall_reads_of;

    use super::FolderListService;
    use crate::git::process::{GitCall, test_git_runner};

    // Which read of the held folder never answers.
    #[derive(Clone, Copy, Debug)]
    enum HeldRead {
        // Its own entry's read.
        Entry,
        // A resolve its repository check makes, after its entry's read answered.
        RepositoryCheck,
    }

    // Catches a read past the ceiling that holds the listing, keeps the held folder listed, or
    // marks it a repository without its check.
    #[rstest]
    #[case::its_entry_read(HeldRead::Entry)]
    #[case::its_repository_check(HeldRead::RepositoryCheck)]
    #[tokio::test]
    async fn a_folder_whose_read_never_answers_leaves_the_rest_of_the_listing(
        #[case] held_read: HeldRead,
    ) {
        let git = test_git_runner();
        let temporary = tempfile::tempdir().expect("the temporary folder is made");
        let folder = real_path(temporary.path()).expect("the temporary folder resolves");
        let held = folder.join("held");
        std::fs::create_dir(folder.join("plain")).expect("the plain folder is made");
        git.run(None, GitCall::read([OsStr::new("init"), held.as_os_str()]))
            .await
            .expect("the held folder is a repository");
        let passed_reads = match held_read {
            HeldRead::Entry => 0,
            HeldRead::RepositoryCheck => 1,
        };
        let _held = stall_reads_of(&held, passed_reads);

        let listing = FolderListService::new(folder, git)
            .list(MachineFolderListRequest::Folder(
                MachineFolderListFolderRequest {
                    top: None,
                    place: None,
                    path: None,
                    filter: None,
                    show_hidden: None,
                },
            ))
            .await
            .expect("the listing answers");

        let MachineFolderListResponse::Folder(listing) = listing else {
            panic!("a folder's listing answers as a folder");
        };
        let entries: Vec<(&str, bool)> = listing
            .entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry.is_repository))
            .collect();
        let expected = match held_read {
            HeldRead::Entry => vec![("plain", false)],
            HeldRead::RepositoryCheck => vec![("held", false), ("plain", false)],
        };
        assert_eq!(entries, expected);
    }
}
