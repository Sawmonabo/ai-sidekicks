//! What removing a tree would lose, read from git in the tree: its uncommitted entries, its
//! ignored entries, local submodule data and commits no remote-tracking branch reaches.

use std::collections::HashSet;
use std::io;
use std::num::ParseIntError;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::worktree::lifecycle::WorktreeRemovalRisks;
use sidekicks_platforms::{
    HeldFolder, RegularFileOpen, open_regular_file, path_from_program_output,
};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader, duplex};

use crate::git::diff::compare_index_entries;
use crate::git::index_objects::{
    flagged_entries, flagged_entry, frozen_object_read, read_stage_entry,
};
use crate::git::process::{
    GIT_OUTPUT_MAX_BYTES, GitCall, GitError, GitRead, GitRunner, background_read,
};
use crate::git::turn_snapshot::capture::split_nul_terminated_listing_bytes;
use crate::git::turn_snapshot::capture_steps::UNRESOLVED_NAME_EXIT_CODE;
use crate::git::worktree::copies::{self, Task};
use crate::git::worktree::kept_copy::is_watch_entry;
use crate::git::worktree::put_back::placement::Payload;
use crate::git::worktree::reads::{
    RECORD_COMMONDIR_FILE_NAME, RECORD_GITDIR_FILE_NAME, commit_count, malformed,
    read_current_branch, read_linked_tree_record,
};
use crate::git::worktree::tree_records::INDEX_FILE_NAME;
use crate::git::worktree::uncommitted::{Change, IgnoredFiles, changes};
use crate::git::{GITLINK_MODE, is_checkout_path};
use crate::wsl::distribution_place;

const STATUS: &[&str] = &IgnoredFiles::Listed.status();
// Bound both the scratch index input and its separate set of skipped names.
const INDEX_BATCH_BYTES: usize = 8 * ARTIFACT_CHUNK_MAX_BYTES;

/// Only the live checkout may use Git's built-in file watch.
#[derive(Serialize, Deserialize)]
pub(crate) enum RiskRead {
    /// Count every risk for the switcher and removal confirmation.
    Live,
    /// Stop once the sweep knows to keep the tree.
    Retired,
}

/// Only the counts and submodule flag leave the machine holding the index.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct FileRisks {
    uncommitted: usize,
    ignored: usize,
    has_submodule_data: bool,
}

#[derive(Default)]
struct IndexChecks {
    entries: Vec<u8>,
    skipped: HashSet<Vec<u8>>,
    gitlinks: Vec<PathBuf>,
    bytes: usize,
}

/// Why a tree's risks could not be read.
#[derive(Debug, thiserror::Error)]
pub enum RemovalRiskReadError {
    /// The checkout could not be selected on its own disk.
    #[error("the worktree contents could not be verified")]
    Checkout(#[source] io::Error),
    /// A git read failed.
    #[error("reading what removing the tree would lose failed")]
    Git(#[from] GitError),
    /// `rev-list --count` printed no count.
    #[error("git printed {printed:?} where a count of unpushed commits belongs")]
    UnpushedCommitCount {
        /// What it printed, trimmed.
        printed: String,
        /// Why it is no count.
        #[source]
        source: ParseIntError,
    },
}

/// Check for local submodule data and count changes, ignored entries, unpushed commits and
/// occupants without rewriting the live index. A wholly ignored folder counts once.
/// Fail if any read cannot verify the tree.
pub(crate) async fn read_removal_risks(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
    occupying_session_ids: Vec<SessionId>,
) -> Result<WorktreeRemovalRisks, RemovalRiskReadError> {
    let files = file_risks(git, place, folder, RiskRead::Live).await?;
    Ok(WorktreeRemovalRisks {
        uncommitted_file_count: SafeInt::from_usize(files.uncommitted),
        ignored_file_count: SafeInt::from_usize(files.ignored),
        has_submodule_data: files.has_submodule_data,
        unpushed_commit_count: read_unpushed_commit_count(git, place, folder, None).await?,
        occupying_session_ids,
    })
}

/// Snapshot the failed setup on its owning filesystem. A record holding
/// submodule data cannot be cleared by a checkout digest. Fail on a read error.
pub(super) async fn setup_digest(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
) -> Result<Option<String>, RemovalRiskReadError> {
    if let Some(distribution) = distribution_place(place) {
        return copies::request(git, distribution, Task::SetupDigest(folder.into()))
            .await
            .map_err(RemovalRiskReadError::Checkout);
    }
    let Some(record) = read_linked_tree_record(git, None, folder)
        .await
        .map_err(|error| RemovalRiskReadError::Checkout(io::Error::other(error)))?
    else {
        return Ok(None);
    };
    if read_within_ceiling(&record, has_modules)
        .await
        .map_err(RemovalRiskReadError::Checkout)?
    {
        return Ok(None);
    }
    let path = folder.to_path_buf();
    let (checkout, private) = sidekicks_std::file::run_on_blocking_thread(move || {
        Ok((
            Payload::checkout(&path)?.digest(),
            Payload::cleanup_record(&record, true)?.digest(),
        ))
    })
    .await
    .map_err(|error| RemovalRiskReadError::Checkout(error.into()))?;
    selected_digest(git, place, folder, checkout, private).await
}

/// Bind the checkout and private record to Git's staged names, flags, modes, stages and
/// object IDs, including split indexes and conflict resolution history.
/// Stream large indexes. A failed Git read never authorizes deletion. Return
/// no digest when the linked record has its own submodule stores.
pub(super) async fn selected_digest(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
    checkout: [u8; 32],
    private: [u8; 32],
) -> Result<Option<String>, RemovalRiskReadError> {
    if linked_modules(git, folder, RiskRead::Retired).await? {
        return Ok(None);
    }
    let unpushed = read_unpushed_commit_count(git, place, folder, None).await?;
    let head = git
        .run(
            place,
            GitCall::read(background_read(folder, &["rev-parse", "--verify", "HEAD"])),
        )
        .await?;
    let mut digest = Sha256::new();
    digest.update(checkout);
    digest.update(private);
    digest.update(unpushed.get().to_le_bytes());
    digest.update(head.stdout);
    if let Some(branch) = read_current_branch(git, place, folder).await? {
        digest.update(branch);
    }
    digest.update([0]);
    for args in [
        STATUS,
        &["ls-files", "--stage", "--resolve-undo", "-v", "-z"],
    ] {
        let mut entries = Sha256::new();
        git.run_by_entry(
            place,
            GitCall::read(background_read(folder, args)),
            0,
            |entry| {
                entries.update(entry);
                entries.update([0]);
            },
        )
        .await?;
        digest.update(entries.finalize());
    }
    Ok(Some(base16ct::lower::encode_string(&digest.finalize())))
}

/// Repeat the check on the blocking thread that owns the deletion.
/// The file watcher has its own stop and empty-directory check.
pub(in crate::git) fn record_in_use(record: &Path) -> io::Result<bool> {
    let root = HeldFolder::open_stored(record, record)?;
    for name in root.entry_names()? {
        let name = name?;
        let path = record.join(&name);
        match name.to_str() {
            Some(
                "HEAD"
                | "ORIG_HEAD"
                | "COMMIT_EDITMSG"
                | INDEX_FILE_NAME
                | RECORD_COMMONDIR_FILE_NAME
                | RECORD_GITDIR_FILE_NAME,
            ) if std::fs::symlink_metadata(&path)?.is_file() => {}
            Some("logs" | "refs") => {
                let child = HeldFolder::open_stored(record, &path)?;
                for entry in child.entry_names()? {
                    let entry = entry?;
                    if name != "logs"
                        || entry != "HEAD"
                        || !std::fs::symlink_metadata(path.join(entry))?.is_file()
                    {
                        return Ok(true);
                    }
                }
            }
            _ if is_watch_entry(record, &name)? => {}
            _ => return Ok(true),
        }
    }
    Ok(false)
}

/// A retired tree must stay clean even after the file watch has stopped.
/// Fail on an unreadable index or history, without restarting the watch.
pub(super) async fn has_new_work(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
) -> Result<bool, RemovalRiskReadError> {
    let files = file_risks(git, place, folder, RiskRead::Retired).await?;
    Ok(files.uncommitted > 0
        || files.ignored > 0
        || files.has_submodule_data
        || read_unpushed_commit_count(git, place, folder, None)
            .await?
            .get()
            > 0)
}

/// Whether a plain removal would discard work or move a session.
pub(crate) fn has_something_to_lose(risks: &WorktreeRemovalRisks) -> bool {
    risks.uncommitted_file_count.get() > 0
        || risks.ignored_file_count.get() > 0
        || risks.has_submodule_data
        || risks.unpushed_commit_count.get() > 0
        || !risks.occupying_session_ids.is_empty()
}

async fn file_risks(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
    read: RiskRead,
) -> Result<FileRisks, RemovalRiskReadError> {
    if let Some(distribution) = distribution_place(place) {
        return copies::request(git, distribution, Task::FileRisks(folder.into(), read))
            .await
            .map_err(RemovalRiskReadError::Checkout);
    }
    Ok(local_file_risks(git, folder, read).await?)
}

/// Read status and verify paths Git can omit on the disk that owns the checkout.
/// Fail on an incomplete listing or comparison.
pub(super) async fn local_file_risks(
    git: &GitRunner,
    folder: &Path,
    read: RiskRead,
) -> Result<FileRisks, GitError> {
    let call = match read {
        RiskRead::Live => GitCall::live_index_read(folder, STATUS),
        RiskRead::Retired => GitCall::read(background_read(folder, STATUS)),
    };
    let status = git.run(None, call).await?;
    let mut files = FileRisks::default();
    let mut counted = HashSet::new();
    changes(&status.stdout, |path, original, change| {
        if !original {
            match change {
                Change::Ignored => files.ignored += 1,
                Change::Untracked => files.uncommitted += 1,
                Change::Tracked { .. } | Change::Unmerged => {
                    files.uncommitted += 1;
                    counted.insert(path);
                }
            }
        }
        Ok(())
    })?;
    if matches!(read, RiskRead::Retired) && (files.uncommitted > 0 || files.ignored > 0) {
        return Ok(files);
    }
    files.has_submodule_data = linked_modules(git, folder, read).await?;
    let call = flagged_entries(folder);
    // Pause the listing while comparing each batch. A sparse checkout can have more
    // skipped names than fit in a single Git input, but ordinary entries need no storage.
    let (stream, sink) = duplex(ARTIFACT_CHUNK_MAX_BYTES);
    let listing = async {
        let (output, _) = git
            .run_checked_read(
                call,
                (),
                async { Ok(()) },
                drop,
                sink,
                GitRead::Write(|sink| sink),
            )
            .await?;
        if !output.stderr.is_empty() {
            return Err(GitError::Read(io::Error::other(output.stderr)));
        }
        Ok(())
    };
    let compare = async {
        let mut input = BufReader::new(stream);
        let mut checks = IndexChecks::default();
        let mut field = Vec::new();
        loop {
            field.clear();
            let length = (&mut input)
                .take((GIT_OUTPUT_MAX_BYTES + 1) as u64)
                .read_until(0, &mut field)
                .await
                .map_err(GitError::Read)?;
            if length == 0 {
                checks.apply(git, folder, &mut files).await?;
                return Ok(files);
            }
            if field.pop() != Some(0) {
                return Err(malformed("git printed an incomplete index entry"));
            }
            if checks.bytes + length > INDEX_BATCH_BYTES {
                std::mem::take(&mut checks)
                    .apply(git, folder, &mut files)
                    .await?;
            }
            checks.include(&field, &counted, files.has_submodule_data)?;
        }
    };
    let ((), files) = tokio::try_join!(listing, compare)?;
    Ok(files)
}

// Run on the owning disk. A deinitialized submodule can leave its only local
// commits in this record. The main checkout's shared stores survive removal.
async fn linked_modules(git: &GitRunner, folder: &Path, read: RiskRead) -> Result<bool, GitError> {
    let record = read_linked_tree_record(git, None, folder)
        .await
        .map_err(|error| GitError::Read(io::Error::other(error)))?;
    match record {
        Some(record) => read_within_ceiling(&record, has_modules)
            .await
            .map_err(GitError::Read),
        None if matches!(read, RiskRead::Retired) => {
            Err(malformed("the retired worktree has no linked record"))
        }
        None => Ok(false),
    }
}

/// Only a linked record's own submodule stores are removed with that tree.
/// Blocks and fails on any unreadable entry.
pub(super) fn has_modules(record: &Path) -> io::Result<bool> {
    populated(record, Path::new("modules"))
}

// Git can leave an empty directory or no entry for an uninitialized gitlink.
// Keep any replacement file or link as well, without following it.
fn populated(root: &Path, relative: &Path) -> io::Result<bool> {
    if let Some(folder) = HeldFolder::open_beneath(root, relative)? {
        return Ok(folder.entry_names()?.next().transpose()?.is_some());
    }
    Ok(!matches!(
        open_regular_file(root, relative)?,
        RegularFileOpen::Gone
    ))
}

impl IndexChecks {
    // Lowercase denotes assume-unchanged, S denotes skip-worktree, s denotes both.
    fn include(
        &mut self,
        field: &[u8],
        counted: &HashSet<&[u8]>,
        has_submodule_data: bool,
    ) -> Result<(), GitError> {
        let flagged =
            flagged_entry(field).ok_or_else(|| malformed("git printed an unknown index flag"))?;
        let entry = flagged.entry;
        if !flagged.assumed && !flagged.skipped && !entry.starts_with(GITLINK_MODE.as_bytes()) {
            return Ok(());
        }
        let staged = read_stage_entry(entry).ok_or_else(|| malformed("invalid git index entry"))?;
        // A clean parent index says nothing about ignored files or local objects
        // inside a submodule, regardless of its flags or Git's ignore settings.
        if staged.mode == GITLINK_MODE {
            if !has_submodule_data {
                let path =
                    path_from_program_output(staged.path.to_vec()).map_err(GitError::PathText)?;
                if !is_checkout_path(&path) {
                    return Err(malformed("invalid gitlink path"));
                }
                self.bytes += field.len() + 1;
                self.gitlinks.push(path);
            }
            return Ok(());
        }
        if counted.contains(staged.path) {
            return Ok(());
        }
        if flagged.skipped {
            self.skipped.insert(staged.path.to_vec());
        }
        self.entries.extend_from_slice(entry);
        self.entries.push(0);
        self.bytes += field.len() + 1;
        Ok(())
    }

    async fn apply(
        mut self,
        git: &GitRunner,
        folder: &Path,
        files: &mut FileRisks,
    ) -> Result<(), GitError> {
        if !self.gitlinks.is_empty() {
            let links = std::mem::take(&mut self.gitlinks);
            files.has_submodule_data = read_within_ceiling(folder, move |root| {
                for path in links {
                    if populated(root, &path)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            })
            .await
            .map_err(GitError::Read)?;
        }
        self.changes(git, folder, |_, _| {
            files.uncommitted += 1;
            Ok(())
        })
        .await
    }

    async fn changes(
        self,
        git: &GitRunner,
        folder: &Path,
        mut visit: impl FnMut(&[u8], bool) -> Result<(), GitError>,
    ) -> Result<(), GitError> {
        if self.entries.is_empty() {
            return Ok(());
        }
        let changes = compare_index_entries(git, folder, self.entries).await?;
        let mut fields = split_nul_terminated_listing_bytes(&changes);
        while let Some(change) = fields.next() {
            let path = fields
                .next()
                .ok_or_else(|| malformed("git omitted a changed path"))?;
            if change != b"D" || !self.skipped.contains(path) {
                visit(path, change == b"D")?;
            }
        }
        Ok(())
    }
}

/// Compare entries suppressed by index flags against working bytes, skipping expected
/// sparse absences. A failed comparison cannot authorize a transfer.
pub(in crate::git) async fn hidden_changes(
    git: &GitRunner,
    folder: &Path,
    listing: &[u8],
    mut visit: impl FnMut(&[u8], bool) -> Result<(), GitError>,
) -> Result<(), GitError> {
    let mut checks = IndexChecks::default();
    let counted = HashSet::new();
    for field in split_nul_terminated_listing_bytes(listing) {
        if checks.bytes + field.len() + 1 > INDEX_BATCH_BYTES {
            std::mem::take(&mut checks)
                .changes(git, folder, &mut visit)
                .await?;
        }
        checks.include(field, &counted, true)?;
    }
    checks.changes(git, folder, visit).await
}

/// The commits the selected tip reaches that no remote-tracking branch does.
/// An unborn HEAD holds no commits. A pinned commit must still be available.
pub(in crate::git) async fn read_unpushed_commit_count(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
    tip: Option<&GitObjectId>,
) -> Result<SafeInt<0>, RemovalRiskReadError> {
    let args = [
        "rev-list",
        "--count",
        tip.map_or("HEAD", GitObjectId::as_str),
        "--not",
        "--remotes",
    ];
    let count_call = if tip.is_some() {
        GitCall::read(frozen_object_read(folder, &args)).with_environment("GIT_ALLOW_PROTOCOL", "")
    } else {
        GitCall::read(background_read(folder, &args))
    };
    let unpushed = match git.run(place, count_call).await {
        Ok(unpushed) => unpushed,
        Err(failure) if tip.is_some() => return Err(failure.into()),
        Err(failure) => {
            // Asked only after the count failed, so a tree with commits pays no second call.
            let head_call = GitCall::read(background_read(
                folder,
                &["rev-parse", "--verify", "-q", "HEAD"],
            ));
            return match git.run(place, head_call).await {
                Err(unresolved) if unresolved.exit_code() == Some(UNRESOLVED_NAME_EXIT_CODE) => {
                    Ok(commit_count(0))
                }
                Ok(_) | Err(_) => Err(failure.into()),
            };
        }
    };
    let printed = String::from_utf8_lossy(&unpushed.stdout).trim().to_owned();
    let count = printed
        .parse()
        .map_err(|source| RemovalRiskReadError::UnpushedCommitCount {
            printed: printed.clone(),
            source,
        })?;
    Ok(commit_count(count))
}
