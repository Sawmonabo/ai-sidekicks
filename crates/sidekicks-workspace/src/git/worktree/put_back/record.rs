//! Git's record of a tree put back: its name by git's own rule and counter, the linking files
//! between the tree and its record as git writes them, and the record's files written from the
//! kept one.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use sidekicks_contracts::place::Place;
use sidekicks_platforms::{
    DirectoryIdentity, EntryIdentity, HeldFolder, PathRules, create_new_file, open_file_identity,
    real_path, rename_without_replacing,
};
use sidekicks_std::file::clone_or_copy::{CopyPolicy, CopyRoot};
use sidekicks_std::file::tree_copy::{TreeCopyPolicy, copy_tree};
use tokio::task::JoinError;

use super::placement::PlacementWriter;
use super::unmarked_names::Reservation;
use super::{PutBackBranch, PutBackFailure, PutBackStepError, PutBackTools, at};
use crate::git::process::{
    CONFIG_UNSET_EXIT_CODE, GitCall, GitError, GitRunner, background_read, in_folder,
};
use crate::git::turn_snapshot::capture::INDEX_COPY_GUARDS;
use crate::git::turn_snapshot::capture_steps::{index_lock_path, joined};
use crate::git::worktree::kept_copy::KEPT_RECORD_ENTRY;
use crate::git::worktree::kept_copy::folder_move::FolderCopyError;
use crate::git::worktree::kept_copy::saved_state::{
    RefStorePayload, read_rebase_folder, write_back_ref_store,
};
use crate::git::worktree::reads::{
    BRANCH_REF_PREFIX, LINKED_RECORDS_FOLDER_NAME, RECORD_COMMONDIR_FILE_NAME,
    RECORD_GITDIR_FILE_NAME, RECORD_LOCK_FILE_NAME,
};
pub(super) use crate::git::worktree::tree_records::links::LinkingFiles;
use crate::git::worktree::tree_records::{INDEX_FILE_NAME, hold_records};

// What a record's `commondir` holds: the repository's git common folder, two folders up.
pub(super) const COMMONDIR_TEXT: &[u8] = b"../..\n";
// A rebase's file naming the branch being rebased.
const REBASE_HEAD_NAME_FILE_NAME: &str = "head-name";

// The one config read of how a tree's linking files are written, in the repository: whether they
// are relative, and whether the repository already reads relative ones.
const LINKING_SETTINGS_PATTERN: &str =
    r"^(worktree\.userelativepaths|extensions\.relativeworktrees)$";
const USE_RELATIVE_PATHS_KEY: &[u8] = b"worktree.userelativepaths";
const RELATIVE_WORKTREES_KEY: &[u8] = b"extensions.relativeworktrees";
const GIT_TRUE: &[u8] = b"true";

/// A record name from a tree folder's name as git's `sanitize_refname_component` makes it, so a
/// record's refs are addressable as `worktrees/<name>/…`: a control character, a space, `:`, `?`,
/// `[`, `\`, `^`, `~`, `*` and the `{` of `@{` become `-`; `..` becomes `.`; a leading `.` becomes
/// `-`; a trailing `.lock` is stripped as often as it repeats; a trailing `.` stays.
#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "git refuses a name ending in `.lock` in that case only"
)]
pub(super) fn sanitize_record_name(name: &str) -> String {
    let mut sanitized = String::with_capacity(name.len());
    let mut last = '\0';
    for character in name.chars() {
        match character {
            '.' if last == '.' => {}
            '{' if last == '@' => sanitized.push('-'),
            '\0'..='\u{1f}' | '\u{7f}' | ' ' | ':' | '?' | '[' | '\\' | '^' | '~' | '*' => {
                sanitized.push('-');
            }
            other => sanitized.push(other),
        }
        last = character;
    }
    if name.starts_with('.') {
        sanitized.replace_range(0..1, "-");
    }
    if name.ends_with(".lock") {
        while let Some(stripped) = sanitized.strip_suffix(".lock") {
            sanitized.truncate(stripped.len());
        }
    }
    sanitized
}

/// Why the linking files could not be prepared.
#[derive(Debug, thiserror::Error)]
pub(crate) enum LinkingFilesError {
    /// git's settings could not be read.
    #[error("the repository's worktree linking settings could not be read")]
    Settings(#[source] GitError),
    /// git read a setting in a form these reads do not know.
    #[error("git answered the worktree linking settings in an unexpected form")]
    Unexpected,
    /// The repository could not be made to read relative linking files.
    #[error("the repository could not be set to read relative worktree paths")]
    Raise(#[source] GitError),
    /// A folder could not be resolved.
    #[error("{} could not be resolved", path.display())]
    RealPath {
        /// The folder.
        path: PathBuf,
        /// The failure.
        #[source]
        source: io::Error,
    },
    /// A resolved folder is no text a relative path is written in.
    #[error("{} is no text a relative path can be written from", path.display())]
    PathText {
        /// The folder.
        path: PathBuf,
    },
    /// The blocking task that resolved the folders ended before it finished.
    #[error("resolving the put-back's folders ended before it finished")]
    Interrupted(#[source] JoinError),
}

/// The record a put-back took, and whether it made the folder of records too.
#[derive(Debug)]
pub(super) struct TakenRecord {
    /// The record's folder.
    pub(super) record_folder: PathBuf,
    /// Whether the put-back made `<common folder>/worktrees/` itself.
    pub(super) is_records_folder_made: bool,
}

/// The record and optional separate refs written before releasing the tree name.
#[derive(Clone, Copy)]
pub(super) struct WrittenRecord<'a> {
    pub(super) folder: &'a Path,
    pub(super) refs: Option<&'a Path>,
}

impl WrittenRecord<'_> {
    /// Publish the claimed lock without replacing a concurrent index.
    /// A read-only flush can update the attribute change time, so flush
    /// the selected file before the caller records its final facts.
    /// Blocks and fails on a changed parent or file, or any flush failure.
    pub(super) fn publish_index(
        self,
        record: DirectoryIdentity,
        index: EntryIdentity,
    ) -> io::Result<()> {
        let target = self.folder.join(INDEX_FILE_NAME);
        let held = HeldFolder::open_stored(self.folder, self.folder)?;
        held.require_identity(self.folder, record)?;
        rename_without_replacing(&index_lock_path(&target), &target)?;
        held.flush_regular_file(self.folder, Path::new(INDEX_FILE_NAME), index)
    }

    /// Run a blocking operation with this record's paths and claim owner.
    /// Propagate the worker or operation error.
    pub(super) async fn run<T: Send + 'static>(
        self,
        writer: &PlacementWriter,
        work: impl FnOnce(PlacementWriter, WrittenRecord<'_>) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let writer = writer.clone();
        let refs = self.refs.map(Path::to_owned);
        let folder = self.folder.to_owned();
        joined(
            tokio::task::spawn_blocking(move || {
                work(
                    writer,
                    WrittenRecord {
                        folder: &folder,
                        refs: refs.as_deref(),
                    },
                )
            })
            .await,
        )
    }

    /// Refresh only the staged index, against the unpublished copy. Git
    /// writers using this record must still acquire the occupied index lock.
    pub(super) async fn refresh(
        self,
        tools: PutBackTools<'_>,
        writer: &PlacementWriter,
        kept: &Path,
        path: &Path,
        identity: EntryIdentity,
    ) -> Result<(), FolderCopyError> {
        let staged = writer.clone();
        let tree = path.to_owned();
        joined(tokio::task::spawn_blocking(move || staged.copied(&tree, identity)).await)
            .map_err(FolderCopyError::Verification)?;
        let current = writer
            .verify(self)
            .await
            .map_err(FolderCopyError::Verification)?;
        if current
            .names
            .and_then(|names| names.placement)
            .is_some_and(|state| state.has_index())
        {
            let mut args = Vec::from(INDEX_COPY_GUARDS.map(OsString::from));
            args.extend([
                "--git-dir".into(),
                self.folder.as_os_str().to_owned(),
                "--work-tree".into(),
                path.into(),
                "update-index".into(),
                "-q".into(),
                "--refresh".into(),
            ]);
            let lock = index_lock_path(&self.folder.join(INDEX_FILE_NAME));
            tools
                .git()
                .run(
                    tools.place(),
                    GitCall::read(args).with_environment("GIT_INDEX_FILE", lock),
                )
                .await
                .map_err(FolderCopyError::Refresh)?;
        }
        writer
            .refreshed(self)
            .await
            .map_err(FolderCopyError::Verification)?;
        writer
            .claim()
            .verify_put_back(kept, path, identity)
            .await
            .map_err(FolderCopyError::Verification)
    }
}

/// The name Git uses for a sanitized base at the given counter.
pub(super) fn numbered_record_name(base: &str, number: u64) -> String {
    if number == 0 {
        base.to_owned()
    } else {
        format!("{base}{number}")
    }
}

// The record folder a put-back writes, by git's own naming: the tree folder's name sanitized as
// git sanitizes it, with the first free number after it when another record, or the refs a
// repository keeps apart, already has it; chosen and made under the repository's records hold.
pub(super) async fn take_record_folder(
    common_folder: &Path,
    tree_name: &str,
    payload: Option<&RefStorePayload>,
    reservation: &mut Reservation,
) -> Result<TakenRecord, PutBackFailure> {
    let name = sanitize_record_name(tree_name);
    let records_folder = common_folder.join(LINKED_RECORDS_FOLDER_NAME);
    let record_failure = |path: &Path| {
        let path = path.to_path_buf();
        move |source| PutBackFailure::Record { path, source }
    };
    // Held while the name is chosen and made, so the cleanup's check of a free name and its removal
    // of that name's refs never fall between.
    let _records_hold = hold_records(common_folder)
        .await
        .map_err(record_failure(common_folder))?;
    let is_records_folder_made = match tokio::fs::create_dir(&records_folder).await {
        Ok(()) => true,
        Err(failure) if failure.kind() == io::ErrorKind::AlreadyExists => false,
        Err(failure) => return Err(record_failure(&records_folder)(failure)),
    };
    // Each number is a new name and only finitely many are taken, so the counter ends.
    let mut ordinal = 0_u64;
    loop {
        let candidate = numbered_record_name(&name, ordinal);
        ordinal += 1;
        if let Some(payload) = payload {
            let refs_folder = payload.tree_refs_folder(&candidate);
            if tokio::fs::try_exists(&refs_folder)
                .await
                .map_err(record_failure(&refs_folder))?
            {
                continue;
            }
        }
        let record_folder = records_folder.join(&candidate);
        match reservation.take_record(&record_folder, ordinal - 1).await {
            Ok(()) => {
                return Ok(TakenRecord {
                    record_folder,
                    is_records_folder_made,
                });
            }
            Err(failure) if failure.kind() == io::ErrorKind::AlreadyExists => {}
            Err(failure) => return Err(record_failure(&record_folder)(failure)),
        }
    }
}

// Whether the repository writes a tree's linking files relative to each other, and whether it
// already reads relative ones.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct LinkingSettings {
    is_relative: bool,
    has_relative_extension: bool,
}

// Reads the linking settings in the repository at `canonical_root` with one `git config` call.
pub(super) async fn read_linking_settings(
    git: &GitRunner,
    place: Option<&Place>,
    canonical_root: &Path,
) -> Result<LinkingSettings, LinkingFilesError> {
    let call = GitCall::read(background_read(
        canonical_root,
        &[
            "config",
            "--includes",
            "-z",
            "--type=bool",
            "--get-regexp",
            LINKING_SETTINGS_PATTERN,
        ],
    ));
    let output = match git.run(place, call).await {
        Ok(output) => output.stdout,
        Err(failure) if failure.exit_code() == Some(CONFIG_UNSET_EXIT_CODE) => {
            return Ok(LinkingSettings::default());
        }
        Err(failure) => return Err(LinkingFilesError::Settings(failure)),
    };
    let mut settings = LinkingSettings::default();
    // Each entry is `<key>\n<value>` ended by a NUL; a later value wins.
    for entry in output
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let separator = entry
            .iter()
            .position(|byte| *byte == b'\n')
            .ok_or(LinkingFilesError::Unexpected)?;
        let (key, value) = (&entry[..separator], &entry[separator + 1..]);
        let is_true = value == GIT_TRUE;
        if key == USE_RELATIVE_PATHS_KEY {
            settings.is_relative = is_true;
        } else if key == RELATIVE_WORKTREES_KEY {
            settings.has_relative_extension = is_true;
        }
    }
    Ok(settings)
}

// The linking files of the tree at `target_folder` and its record at `record_folder`, from their
// real paths as git writes them: absolute, or each relative to the other when the repository asks,
// the repository first set to read relative ones where it does not yet.
pub(super) async fn prepare_linking_files(
    tools: PutBackTools<'_>,
    canonical_root: &Path,
    settings: LinkingSettings,
    target_folder: &Path,
    record_folder: &Path,
) -> Result<LinkingFiles, LinkingFilesError> {
    let (tree, record) = (target_folder.to_path_buf(), record_folder.to_path_buf());
    let (tree, record) = tokio::task::spawn_blocking(move || {
        let real = |folder: PathBuf| {
            real_path(&folder).map_err(|source| LinkingFilesError::RealPath {
                path: folder.clone(),
                source,
            })
        };
        Ok::<_, LinkingFilesError>((real(tree)?, real(record)?))
    })
    .await
    .map_err(LinkingFilesError::Interrupted)??;
    if settings.is_relative && !settings.has_relative_extension {
        for (key, value) in [
            ("core.repositoryFormatVersion", "1"),
            ("extensions.relativeWorktrees", "true"),
        ] {
            tools
                .git()
                .run(
                    tools.place(),
                    GitCall::write(in_folder(canonical_root, &["config", key, value])),
                )
                .await
                .map_err(LinkingFilesError::Raise)?;
        }
    }
    let text = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| LinkingFilesError::PathText {
                path: path.to_path_buf(),
            })
    };
    let (tree_text, record_text) = (text(&tree)?, text(&record)?);
    Ok(LinkingFiles::new(
        PathRules::NATIVE,
        &tree_text,
        &record_text,
        settings.is_relative,
    ))
}

// Writes the new record: the kept record's entries but its lock, which is already written, then
// `commondir`, the refs kept apart with git's stubs over the copied ones, `gitdir`, and on a new
// branch its HEAD, once `commondir` names the repository so git can open the record.
pub(super) async fn write_record(
    tools: PutBackTools<'_>,
    writer: PlacementWriter,
    kept_folder: &Path,
    record_folder: &Path,
    linking: &LinkingFiles,
    payload: Option<&RefStorePayload>,
    new_branch: Option<&PutBackBranch>,
) -> Result<Option<PathBuf>, PutBackStepError> {
    let common = copy_kept_record(
        &kept_folder.join(KEPT_RECORD_ENTRY),
        record_folder,
        writer.clone(),
    )
    .await?;
    let refs = if let Some(payload) = payload {
        let claim = writer.clone();
        Some(
            write_back_ref_store(payload, kept_folder, record_folder, move |identity| {
                claim.refs(identity)
            })
            .await
            .map_err(PutBackStepError::SavedState)?,
        )
    } else {
        None
    };
    let written = WrittenRecord {
        folder: record_folder,
        refs: refs.as_deref(),
    };
    writer
        .links(written, linking, common)
        .await
        .map_err(at(record_folder))?;
    if let Some(new_branch) = new_branch {
        point_record_at_branch(tools, record_folder, &new_branch.name).await?;
    }
    writer.seal(written).await.map_err(at(record_folder))?;
    Ok(refs)
}

/// Create a single link file exclusively. Return its creation identity.
/// Blocks and fails on an occupant or any write error.
pub(super) fn write_new_link(path: &Path, contents: &[u8]) -> io::Result<EntryIdentity> {
    let mut file = create_new_file(path, 0o644)?;
    file.write_all(contents)?;
    open_file_identity(&file)
}

// Copy the saved payload before creating the commondir link. Return that link's identity.
async fn copy_kept_record(
    kept_record: &Path,
    record_folder: &Path,
    writer: PlacementWriter,
) -> Result<EntryIdentity, PutBackStepError> {
    let (kept_record, record_folder) = (kept_record.to_path_buf(), record_folder.to_path_buf());
    tokio::task::spawn_blocking(move || {
        let from = CopyRoot::open(&kept_record).map_err(at(&kept_record))?;
        let to = CopyRoot::open(&record_folder).map_err(at(&record_folder))?;
        let index = kept_record.join(INDEX_FILE_NAME);
        if let Some(source) = from.source_if_present(&index).map_err(at(&index))? {
            let lock = index_lock_path(&record_folder.join(INDEX_FILE_NAME));
            let copy = source
                .clone_or_copy(&to, &lock, CopyPolicy::Create, || {
                    writer.require_record(&record_folder)
                })
                .map_err(at(&lock))?;
            let facts = copy.into_readable_facts(&to).map_err(at(&lock))?;
            writer.index(&record_folder, facts).map_err(at(&lock))?;
        }
        for entry in fs::read_dir(&kept_record).map_err(at(&kept_record))? {
            let name = entry.map_err(at(&kept_record))?.file_name();
            if name == RECORD_LOCK_FILE_NAME
                || name == INDEX_FILE_NAME
                || name == RECORD_COMMONDIR_FILE_NAME
                || name == RECORD_GITDIR_FILE_NAME
            {
                continue;
            }
            writer
                .require_record(&record_folder)
                .map_err(at(&record_folder))?;
            copy_tree(
                &kept_record.join(&name),
                &record_folder.join(&name),
                TreeCopyPolicy::IntoEmpty,
                None,
            )
            .map_err(PutBackStepError::RecordCopy)?;
        }
        writer
            .require_record(&record_folder)
            .map_err(at(&record_folder))?;
        let commondir = record_folder.join(RECORD_COMMONDIR_FILE_NAME);
        write_new_link(&commondir, COMMONDIR_TEXT).map_err(at(&commondir))
    })
    .await
    .map_err(PutBackStepError::Interrupted)?
}

// Puts the record's HEAD, or a rebase's branch, on `branch`. HEAD goes through git, which writes
// it wherever the repository keeps refs; a rebase's `head-name` is a file in either ref store.
async fn point_record_at_branch(
    tools: PutBackTools<'_>,
    record_folder: &Path,
    branch: &str,
) -> Result<(), PutBackStepError> {
    let branch_ref = format!("{BRANCH_REF_PREFIX}{branch}");
    match read_rebase_folder(record_folder)
        .await
        .map_err(PutBackStepError::SavedState)?
    {
        None => {
            let arguments: Vec<OsString> = vec![
                "--git-dir".into(),
                record_folder.as_os_str().to_owned(),
                "symbolic-ref".into(),
                "HEAD".into(),
                branch_ref.into(),
            ];
            tools
                .git()
                .run(tools.place(), GitCall::write(arguments))
                .await
                .map_err(PutBackStepError::Head)?;
        }
        Some(rebase_folder) => {
            let head_name = record_folder
                .join(rebase_folder)
                .join(REBASE_HEAD_NAME_FILE_NAME);
            tokio::fs::write(&head_name, format!("{branch_ref}\n"))
                .await
                .map_err(at(&head_name))?;
        }
    }
    Ok(())
}
