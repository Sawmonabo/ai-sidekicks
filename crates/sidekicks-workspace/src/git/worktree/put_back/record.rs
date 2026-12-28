//! Git's record of a tree put back: its name by git's own rule and counter, the linking files
//! between the tree and its record as git writes them, and the record's files written from the
//! kept one.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::place::Place;
use sidekicks_platforms::{
    DirectoryIdentity, EntryIdentity, FileFacts, HeldFolder, PathRules, create_new_file,
    file_facts_of, open_file_identity, real_path, rename_without_replacing,
};
use sidekicks_std::file::clone_or_copy::{CopyPolicy, CopyRoot};
use sidekicks_std::file::tree_copy::{TreeCopyPolicy, copy_tree};
use tokio::task::JoinError;

use super::placement::{Placement, PlacementWriter};
use super::unmarked_names::Reservation;
use super::{PutBackBranch, PutBackFailure, PutBackStepError, PutBackTools, TakenName, at};
use crate::git::process::{GitCall, GitError, GitRunner, strip_line_end};
use crate::git::turn_snapshot::capture::INDEX_COPY_GUARDS;
use crate::git::turn_snapshot::capture_steps::{index_lock_path, joined};
use crate::git::worktree::flush::FolderWrites;
use crate::git::worktree::kept_copy::KEPT_RECORD_ENTRY;
use crate::git::worktree::kept_copy::folder_move::FolderCopyError;
use crate::git::worktree::kept_copy::saved_state::record::{
    Copies, LooseHead, RecordFile, Stages, Stubs,
};
use crate::git::worktree::kept_copy::saved_state::settings::{Config, in_repository};
use crate::git::worktree::kept_copy::saved_state::{
    RefStore, RefStorePayload, write_back_ref_store,
};
use crate::git::worktree::naming::read_taken_branch_line;
use crate::git::worktree::reads::{
    BRANCH_REF_PREFIX, LINKED_RECORDS_FOLDER_NAME, RECORD_COMMONDIR_FILE_NAME,
    RECORD_GITDIR_FILE_NAME, RECORD_LOCK_FILE_NAME,
};
use crate::git::worktree::tree_records::ownership::REPOSITORY_CONFIG;
use crate::git::worktree::tree_records::{INDEX_FILE_NAME, hold_records};

pub(super) use crate::git::worktree::tree_records::links::LinkingFiles;

// What a record's `commondir` holds: the repository's git common folder, two folders up.
pub(super) const COMMONDIR_TEXT: &[u8] = b"../..\n";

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
    /// Git's local config file could not be selected.
    #[error("the repository's local config file could not be selected")]
    Config(#[source] io::Error),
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

/// Common Git directory selected before the first configuration read.
#[derive(Clone, Debug)]
pub(super) struct Repository {
    pub(super) common: PathBuf,
    pub(super) root: Arc<CopyRoot>,
    config: Option<FileFacts>,
}

impl Repository {
    /// Hold the repository's actual root and config before choosing stores.
    /// Reject a redirected common folder or config.
    pub(super) async fn open(common: &Path, expected: Option<&BranchStore>) -> io::Result<Self> {
        let expected = expected.map(|store| (store.common, store.anchor));
        let common = common.to_owned();
        joined(
            tokio::task::spawn_blocking(move || {
                let root = Arc::new(CopyRoot::open(&common)?);
                if let Some((identity, _)) = expected {
                    root.folder(&common)?.require_identity(&common, identity)?;
                }
                let config = Self::config(&root, &common)?.map(|(_, facts)| facts);
                if let Some((identity, anchor)) = expected
                    && identity.is_ambiguous()
                    && (anchor.is_none() || anchor != config)
                {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Ok(Self {
                    common,
                    root,
                    config,
                })
            })
            .await,
        )
    }

    fn config(root: &CopyRoot, common: &Path) -> io::Result<Option<(fs::File, FileFacts)>> {
        root.folder(common)?
            .open_isolated_file(common, Path::new(REPOSITORY_CONFIG))
    }

    /// Recheck a held repository and its selected configuration on this disk.
    pub(super) fn require(&self, replacement: Option<FileFacts>) -> io::Result<()> {
        if Self::config(&self.root, &self.common)?.map(|(_, facts)| facts)
            != replacement.or(self.config)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    /// Recheck the original directory and the most recent Git config.
    pub(super) async fn check(&self, replacement: Option<FileFacts>) -> io::Result<()> {
        let selected = self.clone();
        joined(tokio::task::spawn_blocking(move || selected.require(replacement)).await)
    }

    // Git owns its lock and rename. Its successful return is the first
    // point where this process can hold the new config. Before renewing an
    // ambiguous directory's anchor, read back the exact local value while
    // keeping that file open and verify both the file and original parent.
    async fn after_config_write(
        &self,
        tools: PutBackTools<'_>,
        writer: &PlacementWriter,
        key: &str,
        value: &str,
        previous: Option<FileFacts>,
        renew: bool,
    ) -> Result<FileFacts, LinkingFilesError> {
        let repository = self.clone();
        let (file, facts) = joined(
            tokio::task::spawn_blocking(move || {
                Self::config(&repository.root, &repository.common)?
                    .ok_or_else(|| io::ErrorKind::NotFound.into())
            })
            .await,
        )
        .map_err(LinkingFilesError::Config)?;
        if renew {
            let actual = Config::Format(&self.common)
                .read(tools.git(), tools.place(), key, false)
                .await
                .map_err(LinkingFilesError::Settings)?;
            if actual.as_deref() != Some(value.as_bytes()) {
                return Err(LinkingFilesError::Unexpected);
            }
            let repository = self.clone();
            let writer = writer.clone();
            joined(
                tokio::task::spawn_blocking(move || {
                    if file_facts_of(&file)? != facts {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    repository.require(Some(facts))?;
                    writer.renew_config(previous.or(repository.config), facts)
                })
                .await,
            )
            .map_err(LinkingFilesError::Config)?;
        }
        Ok(facts)
    }
}

/// The common directory and selected ref backend before branch creation.
/// These survive deletion of the individual worktree record.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct BranchStore {
    pub(super) common: DirectoryIdentity,
    pub(super) external: Option<DirectoryIdentity>,
    pub(super) reftable: bool,
    // On disks without a directory generation use Git's independent
    // config anchor. A changed anchor requires explicit recovery.
    pub(super) anchor: Option<FileFacts>,
}

/// The record and original parents of entries this put-back writes.
#[derive(Debug)]
pub(super) struct TakenRecord {
    /// The record's folder.
    pub(super) record_folder: PathBuf,
    pub(super) repository: Repository,
    pub(super) branch_store: BranchStore,
    /// Keep the same roots for publication and flush.
    pub(super) parents: Arc<FolderWrites>,
}

impl TakenRecord {
    /// Check all selected parents before branch creation or after the final comparison.
    /// Fail if a store, config or checkout ancestor changed meanwhile.
    pub(super) async fn check(
        &self,
        config: Option<FileFacts>,
        objects: FolderWrites,
    ) -> io::Result<()> {
        let parents = Arc::clone(&self.parents);
        let repository = self.repository.clone();
        joined(
            tokio::task::spawn_blocking(move || {
                objects.check()?;
                parents.check()?;
                repository.require(config)
            })
            .await,
        )
    }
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
            .is_some_and(Placement::has_index)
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

// Try the original record, then Git's numbered checkout names under the records hold.
// Neither the record nor its separate refs may already be occupied.
pub(super) async fn take_record_folder(
    repository: Repository,
    target_folder: &Path,
    original_record: &Path,
    refs: &RefStore,
    reservation: &mut Reservation,
) -> Result<TakenRecord, PutBackFailure> {
    let common_folder = repository.common.as_path();
    let tree_name = target_folder
        .file_name()
        .expect("a tree's folder ends in its name");
    let name = sanitize_record_name(&tree_name.to_string_lossy());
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
    let common = common_folder.to_owned();
    let root = Arc::clone(&repository.root);
    let kept = reservation.kept.clone();
    let target = target_folder
        .parent()
        .expect("a target has a name")
        .to_owned();
    let payload = refs.payload.as_ref();
    let separate = payload.map(|payload| payload.folder.clone());
    let reftable = refs.reftable;
    let config = repository.config;
    let (parents, records, branch_store) = joined(
        tokio::task::spawn_blocking(move || {
            let mut parents = FolderWrites::default();
            for path in [kept, target] {
                let root = Arc::new(CopyRoot::open(&path)?);
                parents.ensure(&root, &path)?;
            }
            parents.ensure(&root, &common)?;
            let records = common.join(LINKED_RECORDS_FOLDER_NAME);
            parents.ensure(&root, &records)?;
            let records = Arc::new(parents.selected(&records)?);
            let external = if let Some(store) = separate {
                let root = FolderWrites::existing_root(&store)?;
                parents.ensure(&root, &store)?;
                parents.ensure(&root, &store.join(LINKED_RECORDS_FOLDER_NAME))?;
                Some(parents.identity(&store)?)
            } else {
                None
            };
            let common = parents.identity(&common)?;
            let anchor = if common.is_ambiguous() { config } else { None };
            Ok((
                Arc::new(parents),
                records,
                BranchStore {
                    common,
                    external,
                    reftable,
                    anchor,
                },
            ))
        })
        .await,
    )
    .map_err(record_failure(&records_folder))?;
    // Each number is a new name and only finitely many are taken, so the counter ends.
    let preferred = reservation.preferred_record(original_record, &records_folder);
    let mut first = preferred;
    let mut ordinal = 0_u64;
    loop {
        let (candidate, number) = if let Some(original) = first.take() {
            (original.to_owned(), None)
        } else {
            let candidate = numbered_record_name(&name, ordinal);
            ordinal += 1;
            if preferred == Some(candidate.as_str()) {
                continue;
            }
            (candidate, Some(ordinal - 1))
        };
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
        match reservation
            .take_record(Arc::clone(&records), &record_folder, number)
            .await
        {
            Ok(()) => {
                return Ok(TakenRecord {
                    record_folder,
                    repository,
                    branch_store,
                    parents,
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

// The preference follows includes, but only the common config can enable
// the corresponding repository format extension.
pub(super) async fn read_linking_settings(
    git: &GitRunner,
    place: Option<&Place>,
    canonical_root: &Path,
    common: &Path,
) -> Result<LinkingSettings, LinkingFilesError> {
    let (preference, extension) = tokio::join!(
        Config::Effective {
            tree: canonical_root,
            record: common
        }
        .read(git, place, "worktree.useRelativePaths", true),
        Config::Format(common).read(git, place, "extensions.relativeWorktrees", true),
    );
    let enabled = |result: Result<Option<Vec<u8>>, GitError>| match result
        .map_err(LinkingFilesError::Settings)?
        .as_deref()
    {
        Some(b"true") => Ok(true),
        None | Some(b"false") => Ok(false),
        _ => Err(LinkingFilesError::Unexpected),
    };
    Ok(LinkingSettings {
        is_relative: enabled(preference)?,
        has_relative_extension: enabled(extension)?,
    })
}

// Makes `branch` at its commit in the repository; git's taken line is `NameTaken`.
pub(super) async fn make_branch(
    tools: PutBackTools<'_>,
    taken: &TakenRecord,
    branch: &PutBackBranch,
) -> Result<(), PutBackFailure> {
    taken
        .check(None, FolderWrites::default())
        .await
        .map_err(PutBackFailure::TargetFolder)?;
    let made = tools
        .git()
        .run(
            tools.place(),
            GitCall::write(in_repository(
                &taken.repository.common,
                &["branch", &branch.name, branch.commit.as_str()],
            )),
        )
        .await;
    match made {
        Ok(_) => Ok(()),
        Err(GitError::Exited { stderr, .. }) if read_taken_branch_line(&stderr).is_some() => {
            Err(PutBackFailure::NameTaken(TakenName::Branch))
        }
        Err(failure) => Err(PutBackFailure::Branch(failure)),
    }
}

/// Confirm the exact branch, even while HEAD is detached for a rebase.
/// The selected branch commit in that case comes from the saved orig-head.
pub(super) async fn verify_branch(
    tools: PutBackTools<'_>,
    common: &Path,
    branch: &PutBackBranch,
) -> Result<(), GitError> {
    let name = format!("{BRANCH_REF_PREFIX}{}", branch.name);
    let output = tools
        .git()
        .run(
            tools.place(),
            GitCall::read(in_repository(
                common,
                &[
                    "for-each-ref",
                    "--format=%(refname)%00%(objectname)%00%(symref)",
                    &name,
                ],
            )),
        )
        .await?;
    // A pattern also matches descendants. Exactly one full name and
    // an empty symbolic target must accompany the chosen object ID.
    let expected = format!("{name}\0{}\0", branch.commit.as_str());
    if strip_line_end(output.stdout) != expected.as_bytes() {
        return Err(GitError::Read(io::Error::other(
            "the restored branch moved or became symbolic",
        )));
    }
    Ok(())
}

// The linking files of the tree at `target_folder` and its record at `record_folder`, from their
// real paths as git writes them: absolute, or each relative to the other when the repository asks,
// the repository first set to read relative ones where it does not yet.
pub(super) async fn prepare_linking_files(
    tools: PutBackTools<'_>,
    settings: LinkingSettings,
    target_folder: &Path,
    taken: &TakenRecord,
    writer: &PlacementWriter,
) -> Result<(LinkingFiles, Option<FileFacts>), LinkingFilesError> {
    let (tree, record) = (target_folder.to_path_buf(), taken.record_folder.clone());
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
    let mut config = None;
    if settings.is_relative && !settings.has_relative_extension {
        // Git replaces its config via a lock file. Check the original
        // parent and retain the file facts after each replacement.
        for (key, value) in [
            ("core.repositoryFormatVersion", "1"),
            ("extensions.relativeWorktrees", "true"),
        ] {
            taken
                .repository
                .check(config)
                .await
                .map_err(LinkingFilesError::Config)?;
            let mut args = Config::Format(&taken.repository.common).arguments();
            args.extend([key, value].map(OsString::from));
            tools
                .git()
                .run(tools.place(), GitCall::write(args))
                .await
                .map_err(LinkingFilesError::Raise)?;
            config = Some(
                taken
                    .repository
                    .after_config_write(
                        tools,
                        writer,
                        key,
                        value,
                        config,
                        taken.branch_store.common.is_ambiguous(),
                    )
                    .await?,
            );
        }
    }
    taken
        .repository
        .check(config)
        .await
        .map_err(LinkingFilesError::Config)?;
    let text = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| LinkingFilesError::PathText {
                path: path.to_path_buf(),
            })
    };
    let (tree_text, record_text) = (text(&tree)?, text(&record)?);
    Ok((
        LinkingFiles::new(
            PathRules::NATIVE,
            &tree_text,
            &record_text,
            settings.is_relative,
        ),
        config,
    ))
}

// Writes the new record: the kept record's entries but its lock, which is already written, then
// `commondir`, the refs kept apart with git's stubs over the copied ones, `gitdir`, and on a new
// branch its HEAD, once `commondir` names the repository so git can open the record.
pub(super) async fn write_record(
    tools: PutBackTools<'_>,
    writer: PlacementWriter,
    kept_folder: &Path,
    record: &TakenRecord,
    linking: &LinkingFiles,
    payload: Option<&RefStorePayload>,
    new_branch: Option<&PutBackBranch>,
) -> Result<Option<PathBuf>, PutBackStepError> {
    let record_folder = &record.record_folder;
    let CopiedRecord {
        common,
        originals,
        stubs,
        rebase,
    } = copy_kept_record(
        &kept_folder.join(KEPT_RECORD_ENTRY),
        record_folder,
        writer.clone(),
        payload.is_some(),
        new_branch.is_some(),
    )
    .await?;
    let refs = if let Some(payload) = payload {
        let claim = writer.clone();
        Some(
            write_back_ref_store(
                payload,
                kept_folder,
                record_folder,
                Arc::clone(&record.parents),
                stubs.expect("a separate store uses record stubs"),
                move |entry| claim.record(&entry),
            )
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
    let head = if let Some(new_branch) = new_branch {
        point_record_at_branch(tools, record, &new_branch.name, rebase, writer.clone()).await?
    } else {
        None
    };
    writer
        .seal(written, originals, head)
        .await
        .map_err(at(record_folder))?;
    Ok(refs)
}

/// Create a single link file exclusively. Return its creation identity.
/// Blocks and fails on an occupant or any write error.
pub(super) fn write_new_link(path: &Path, contents: &[u8]) -> io::Result<EntryIdentity> {
    let mut file = create_new_file(path, 0o644)?;
    file.write_all(contents)?;
    open_file_identity(&file)
}

struct CopiedRecord {
    common: EntryIdentity,
    originals: Stages,
    stubs: Option<Stubs>,
    rebase: Option<RecordFile>,
}

// Select any files we must change before linking the record to its repository.
async fn copy_kept_record(
    kept_record: &Path,
    record_folder: &Path,
    writer: PlacementWriter,
    separate: bool,
    new_branch: bool,
) -> Result<CopiedRecord, PutBackStepError> {
    let (kept_record, record_folder) = (kept_record.to_path_buf(), record_folder.to_path_buf());
    tokio::task::spawn_blocking(move || {
        let from = CopyRoot::open(&kept_record).map_err(at(&kept_record))?;
        let to = Arc::new(CopyRoot::open(&record_folder).map_err(at(&record_folder))?);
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
        let claim = |entry| writer.record(&entry);
        let copies = Copies::new(&record_folder, &claim);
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
                Some(&copies),
            )
            .map_err(PutBackStepError::RecordCopy)?;
            copies.check().map_err(at(&record_folder))?;
        }
        writer
            .require_record(&record_folder)
            .map_err(at(&record_folder))?;
        let stubs = separate
            .then(|| {
                Stubs::select(&kept_record, &record_folder, &to, &copies, |entry| {
                    writer.record(&entry)
                })
            })
            .transpose()
            .map_err(at(&record_folder))?;
        let rebase = if new_branch {
            RecordFile::rebase(&kept_record, &record_folder, &to, &copies)
                .map_err(at(&record_folder))?
        } else {
            None
        };
        writer
            .require_record(&record_folder)
            .map_err(at(&record_folder))?;
        let commondir = record_folder.join(RECORD_COMMONDIR_FILE_NAME);
        let common = write_new_link(&commondir, COMMONDIR_TEXT).map_err(at(&commondir))?;
        Ok(CopiedRecord {
            common,
            originals: copies.finish(),
            stubs,
            rebase,
        })
    })
    .await
    .map_err(PutBackStepError::Interrupted)?
}

// Puts the record's HEAD, or a rebase's branch, on `branch`. HEAD goes through git, which writes
// it wherever the repository keeps refs; a rebase's `head-name` is a file in either ref store.
async fn point_record_at_branch(
    tools: PutBackTools<'_>,
    record: &TakenRecord,
    branch: &str,
    rebase: Option<RecordFile>,
    writer: PlacementWriter,
) -> Result<Option<LooseHead>, PutBackStepError> {
    let record_folder = record.record_folder.as_path();
    let branch_ref = format!("{BRANCH_REF_PREFIX}{branch}");
    match rebase {
        None => {
            let arguments = in_repository(record_folder, &["symbolic-ref", "HEAD", &branch_ref]);
            tools
                .git()
                .run(tools.place(), GitCall::write(arguments))
                .await
                .map_err(PutBackStepError::Head)?;
            let loose = if !record.branch_store.reftable && record.branch_store.external.is_none() {
                let folder = record_folder.to_owned();
                let expected = branch_ref.clone();
                Some(
                    joined(
                        tokio::task::spawn_blocking(move || {
                            writer.require_record(&folder)?;
                            LooseHead::read(&folder, &expected)
                        })
                        .await,
                    )
                    .map_err(at(record_folder))?,
                )
            } else {
                None
            };
            // The backend may have written a loose ref or a table. Confirm
            // HEAD through Git before accepting that payload as this record.
            let head = tools
                .git()
                .run(
                    tools.place(),
                    GitCall::read(in_repository(
                        record_folder,
                        &["symbolic-ref", "--no-recurse", "HEAD"],
                    )),
                )
                .await
                .map_err(PutBackStepError::Head)?;
            if strip_line_end(head.stdout) != branch_ref.as_bytes() {
                return Err(at(record_folder)(io::ErrorKind::InvalidData.into()));
            }
            Ok(loose)
        }
        Some(file) => {
            joined(
                tokio::task::spawn_blocking(move || {
                    file.publish(format!("{branch_ref}\n").as_bytes(), |entry| {
                        writer.record(&entry)
                    })
                })
                .await,
            )
            .map_err(at(record_folder))?;
            Ok(None)
        }
    }
}
