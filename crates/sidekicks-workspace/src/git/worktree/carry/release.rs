//! Let Git prepare a locked reference transaction and run its hooks on the
//! repository host. Only an interior reflog splice needs a direct file write.
//! A tip above an older entry becomes an interior pair with a unique receipt.

use std::io;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use gix_ref::file::log::LineRef;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_platforms::{
    ConditionalWrite, HeldFolder, open_file_identity, write_file_atomically_while,
};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::file::bounded_read::{FILE_READ_CEILING, FileSnapshot, read_within_ceiling};
use sidekicks_std::file::real_location::resolve_real_path;
use tokio_util::sync::CancellationToken;

use super::{
    CarriedStash, ambiguous, carry_stash_message, hold_for_carry, names_carry, stash_list,
};
use crate::git::process::prepared::{StashLock, StashUpdate, UpdateFailure};
use crate::git::process::version::GitFeature;
use crate::git::process::{
    GIT_OUTPUT_MAX_BYTES, GitCall, GitError, GitRunner, background_read, read_git_common_folder,
    strip_line_end,
};
use crate::git::turn_snapshot::capture::ObjectFormat;

#[derive(PartialEq)]
enum Edit {
    // Git deletes the only stash and its reflog together.
    Delete,
    // Git restores the previous tip. Nothing has been removed from the log yet.
    Restore(GitObjectId),
    // Skip a middle entry or the carry and the exact restoration beside it.
    Middle(Range<usize>),
    RestoredPair(Range<usize>),
    // Git appended a restoration but stopped before advancing the ref.
    Unpublished(Range<usize>),
}

struct Stack {
    refs: HeldFolder,
    logs: HeldFolder,
    tip: FileSnapshot,
    log: FileSnapshot,
    old: GitObjectId,
    edit: Edit,
}

impl CarriedStash {
    /// Keep the checkout reservation and the transaction owner together when
    /// a caller disappears. Cancellation closes Git's input before teardown.
    pub(in crate::git::worktree) async fn release_here(
        self,
        git: &GitRunner,
    ) -> Result<(), GitError> {
        crate::wsl::require_absolute(&self.target).map_err(GitError::Read)?;
        let common = read_git_common_folder(git, None, &self.target, None).await?;
        let common = resolve_real_path(&common).await.map_err(GitError::Read)?;
        let hold = hold_for_carry(git, None, &common)
            .await
            .map_err(GitError::Read)?;
        let feature = GitFeature::ShowRefFormat;
        let reports_format = git.version(None, feature).await?.has(feature);
        let mut arguments = vec!["rev-parse"];
        if reports_format {
            arguments.push("--show-ref-format");
        }
        arguments.push("--show-object-format=storage");
        let formats = git
            .run(
                None,
                GitCall::read(background_read(&self.target, &arguments)),
            )
            .await?;
        let hash = if reports_format {
            formats
                .stdout
                .strip_prefix(b"files\n")
                .or_else(|| formats.stdout.strip_prefix(b"files\r\n"))
                .ok_or_else(|| {
                    GitError::Read(io::Error::other(
                        "only Git's files backend supports releasing a carry",
                    ))
                })?
        } else {
            &formats.stdout
        };
        let format = ObjectFormat::from_show_object_format(hash)
            .map_err(|error| GitError::Read(io::Error::other(error)))?;
        if self.commit.len() != format.object_id_hex_length() {
            return Err(GitError::Read(ambiguous()));
        }
        let runner = git.clone();
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        git.track_transaction(async move {
            let _hold = hold;
            self.release(&runner, &common, &cancel).await
        })
        .await
    }

    async fn release(
        &self,
        git: &GitRunner,
        common: &Path,
        cancel: &CancellationToken,
    ) -> Result<(), GitError> {
        let receipt = format!(
            "restore stash after {} {} {}",
            self.release,
            self.commit,
            carry_stash_message(&self.worktree_id, &self.registration)
        );
        // At most one interrupted append, one actual tip restoration and one
        // splice. Never retry a refused transaction or repeat a tip change.
        let mut restored = false;
        for step in 0..3 {
            let stash = self.clone();
            let marker = receipt.clone();
            let stack =
                read_within_ceiling(common, move |common| Stack::read(common, &stash, &marker))
                    .await
                    .map_err(GitError::Read)?;
            let stack = Arc::new(stack);
            let finished = match &stack.edit {
                Edit::Delete | Edit::Middle(_) if !restored => true,
                Edit::Restore(_) if !restored => {
                    restored = true;
                    false
                }
                Edit::RestoredPair(_) => true,
                Edit::Unpublished(_) if step == 0 => false,
                Edit::Delete | Edit::Restore(_) | Edit::Middle(_) | Edit::Unpublished(_) => {
                    return Err(GitError::Read(changed()));
                }
            };
            match self.apply_edit(git, common, &receipt, &stack, cancel).await {
                Ok(()) => {}
                Err(UpdateFailure::Commit(error)) if matches!(stack.edit, Edit::Restore(_)) => {
                    let repair = self
                        .repair_append(git, common, &receipt, stack, cancel)
                        .await;
                    return Err(match repair {
                        Ok(()) => error,
                        Err(failure) => GitError::Read(io::Error::other(CleanupFailures::new(
                            error,
                            vec![failure],
                            "restoring the previous stash",
                        ))),
                    });
                }
                Err(UpdateFailure::Commit(error) | UpdateFailure::Refused(error)) => {
                    return Err(error);
                }
            }
            if matches!(stack.edit, Edit::Delete) {
                // Git can warn on reflog unlink without failing the deletion.
                // Never remove a new push that arrived after Git unlocked.
                drop(stack);
                let stash = self.clone();
                return read_within_ceiling(common, move |common| {
                    stash.registration.require_pair(&stash.target, common)?;
                    verify_deleted(common)
                })
                .await
                .map_err(GitError::Read);
            }
            if finished {
                return Ok(());
            }
        }
        Err(GitError::Read(changed()))
    }

    async fn apply_edit(
        &self,
        git: &GitRunner,
        common: &Path,
        receipt: &str,
        stack: &Arc<Stack>,
        cancel: &CancellationToken,
    ) -> Result<(), UpdateFailure> {
        let next = match &stack.edit {
            Edit::Delete => StashUpdate::Delete,
            Edit::Restore(previous) => {
                stack
                    .prepare_restore(git, &self.target, previous, receipt)
                    .await?
            }
            Edit::Middle(_) | Edit::RestoredPair(_) | Edit::Unpublished(_) => StashUpdate::Hold,
        };
        git.update_stash_ref(
            &self.target,
            &stack.old,
            next,
            receipt,
            cancel,
            |publication| {
                self.check_locked(
                    git,
                    common,
                    Arc::clone(stack),
                    receipt,
                    publication,
                    cancel.child_token(),
                )
            },
        )
        .await
    }

    // Git may have appended C → P before a failed C → P ref change.
    // Undo that exact append only. Never replay the original update.
    async fn repair_append(
        &self,
        git: &GitRunner,
        common: &Path,
        receipt: &str,
        before: Arc<Stack>,
        cancel: &CancellationToken,
    ) -> Result<(), GitError> {
        let stash = self.clone();
        let marker = receipt.to_owned();
        let appended = read_within_ceiling(common, move |common| {
            let current = Stack::read(common, &stash, &marker)?;
            if !before.tip.still_matches(&current.tip)? {
                return Err(changed());
            }
            if before.log.still_matches(&current.log)? {
                return Ok(None);
            }
            let Edit::Unpublished(range) = &current.edit else {
                return Err(changed());
            };
            if open_file_identity(before.log.file())? != open_file_identity(current.log.file())?
                || &current.log.bytes[..range.start] != before.log.bytes.as_slice()
            {
                return Err(changed());
            }
            Ok(Some(Arc::new(current)))
        })
        .await
        .map_err(GitError::Read)?;
        if let Some(stack) = appended {
            self.apply_edit(git, common, receipt, &stack, cancel)
                .await
                .map_err(|failure| match failure {
                    UpdateFailure::Refused(error) | UpdateFailure::Commit(error) => error,
                })?;
        }
        Ok(())
    }

    async fn check_locked(
        &self,
        git: &GitRunner,
        common: &Path,
        stack: Arc<Stack>,
        receipt: &str,
        publication: StashLock,
        cancel: CancellationToken,
    ) -> Result<(), GitError> {
        let lock = read_within_ceiling(common, move |common| {
            let lock =
                FileSnapshot::read_isolated(&stack.refs, &common.join("refs/stash.lock"), 65)?
                    .ok_or_else(changed)?;
            // Only a nontrivial update stages an object in Git's lock file.
            let expected = match &stack.edit {
                Edit::Restore(next) => {
                    lock.bytes.strip_suffix(b"\n") == Some(next.as_str().as_bytes())
                }
                Edit::Delete | Edit::Middle(_) | Edit::RestoredPair(_) | Edit::Unpublished(_) => {
                    lock.bytes.is_empty()
                }
            };
            if !expected {
                return Err(changed());
            }
            Ok((stack, lock))
        })
        .await
        .map_err(GitError::Read)?;
        let listing = stash_list(git, None, &self.target).await?;
        let stash = self.clone();
        let receipt = receipt.to_owned();
        // An expired bounded read may still be unwinding in the filesystem.
        // Cancel its right to publish before the transaction can release Git's lock.
        let _stop = cancel.clone().drop_guard();
        let deadline = Instant::now() + FILE_READ_CEILING;
        read_within_ceiling(common, move |common| {
            let (stack, lock) = lock;
            let ready = || !cancel.is_cancelled() && Instant::now() < deadline;
            let current = || -> io::Result<bool> {
                stash.registration.require_pair(&stash.target, common)?;
                Ok(ready()
                    && stack
                        .tip
                        .matches_isolated(&stack.refs, &common.join("refs/stash"))?
                    && stack
                        .log
                        .matches_isolated(&stack.logs, &common.join("logs/refs/stash"))?
                    && lock.matches_isolated(&stack.refs, &common.join("refs/stash.lock"))?)
            };
            if !current()?
                || stash.edit(&stack.old, &stack.log.bytes, &receipt, Some(&listing))? != stack.edit
            {
                return Err(changed());
            }
            if matches!(stack.edit, Edit::Restore(_))
                && !stack.logs.can_replace_preserving_access(stack.log.file())?
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let range = match &stack.edit {
                Edit::Middle(range) | Edit::RestoredPair(range) | Edit::Unpublished(range) => {
                    range.clone()
                }
                Edit::Delete | Edit::Restore(_) => {
                    return if current()? { Ok(()) } else { Err(changed()) };
                }
            };
            let updated = splice(&stack.log.bytes, range, stash.commit.len());
            let path = common.join("logs/refs/stash");
            let mut publishing = None;
            write_file_atomically_while(
                &path,
                &updated,
                &stack.logs,
                ConditionalWrite::ReplacePreservingAccess(stack.log.file()),
                current,
                |_| {
                    publishing = publication.try_hold();
                    publishing.is_some() && ready()
                },
            )
            .map_err(io::Error::other)?
            .ok_or_else(changed)?;
            drop(publishing);
            stack.logs.flush(&common.join("logs/refs"))
        })
        .await
        .map_err(GitError::Read)
    }

    // Read oldest first. Check the entire chain against Git's own newest-first
    // listing under lock so a malformed entry Git skipped cannot supply evidence.
    fn edit(
        &self,
        tip: &GitObjectId,
        log: &[u8],
        receipt: &str,
        mut listing: Option<&[u8]>,
    ) -> io::Result<Edit> {
        let message = carry_stash_message(&self.worktree_id, &self.registration);
        let width = self.commit.len();
        if tip.as_str().len() != width || !log.ends_with(b"\n") || log.contains(&0) {
            return Err(changed());
        }
        let null = vec![b'0'; width];
        let mut previous = null.as_slice();
        let mut selected = None;
        let mut restoration = None;
        let mut start = 0;
        for raw in log.split_inclusive(|&byte| byte == b'\n') {
            let line = LineRef::from_bytes(raw).map_err(io::Error::other)?;
            check_time(&line)?;
            if line.previous_oid != previous
                || line.new_oid.len() != width
                || line.new_oid().is_null()
            {
                return Err(changed());
            }
            if let Some(entries) = listing {
                listing = Some(
                    entries
                        .strip_suffix(b"\0")
                        .and_then(|entries| entries.strip_suffix::<[u8]>(line.message))
                        .and_then(|entries| entries.strip_suffix(b"\0"))
                        .and_then(|entries| entries.strip_suffix::<[u8]>(line.new_oid))
                        .ok_or_else(changed)?,
                );
            }
            let end = start + raw.len();
            let marked = names_carry(line.message, &message);
            let same_commit = line.new_oid == self.commit.as_bytes();
            if marked || same_commit {
                if selected.is_some() || !marked || !same_commit {
                    return Err(ambiguous());
                }
                selected = Some(start..end);
            }
            if line.message == receipt.as_bytes() {
                if restoration.is_some() {
                    return Err(ambiguous());
                }
                restoration = Some(start..end);
            }
            previous = line.new_oid;
            start = end;
        }
        if listing.is_some_and(|entries| !entries.is_empty()) {
            return Err(changed());
        }
        let carry = selected.ok_or_else(ambiguous)?;
        let predecessor = &log[carry.start..carry.start + width];
        let tip = tip.as_str().as_bytes();
        if let Some(release) = restoration {
            if carry.start == 0
                || carry.end != release.start
                || &log[release.start + width + 1..=release.start + 2 * width] != predecessor
            {
                return Err(ambiguous());
            }
            if release.end == log.len() && tip == self.commit.as_bytes() {
                return Ok(Edit::Unpublished(release));
            }
            if previous != tip {
                return Err(changed());
            }
            return Ok(Edit::RestoredPair(carry.start..release.end));
        }
        if previous != tip {
            return Err(changed());
        }
        if carry.end < log.len() {
            Ok(Edit::Middle(carry))
        } else if carry.start == 0 {
            Ok(Edit::Delete)
        } else {
            Ok(Edit::Restore(object_id(predecessor)?))
        }
    }
}

impl Stack {
    fn read(common: &Path, stash: &CarriedStash, receipt: &str) -> io::Result<Self> {
        stash.registration.require_pair(&stash.target, common)?;
        let refs = HeldFolder::open_beneath(common, Path::new("refs"))?.ok_or_else(changed)?;
        let logs = HeldFolder::open_beneath(common, Path::new("logs/refs"))?.ok_or_else(changed)?;
        let tip = FileSnapshot::read_isolated(&refs, &common.join("refs/stash"), 65)?
            .ok_or_else(changed)?;
        let log = FileSnapshot::read_isolated(
            &logs,
            &common.join("logs/refs/stash"),
            GIT_OUTPUT_MAX_BYTES,
        )?
        .ok_or_else(changed)?;
        if tip.permissions.readonly() || log.permissions.readonly() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let old = object_id(tip.bytes.strip_suffix(b"\n").ok_or_else(changed)?)?;
        let edit = stash.edit(&old, &log.bytes, receipt, None)?;
        Ok(Self {
            refs,
            logs,
            tip,
            log,
            old,
            edit,
        })
    }

    // Git writes both ids, its committer with date, a tab, the receipt and a newline.
    // Validate the prospective record with the recovery parser and pin the measured
    // identity for this update. The locked check rejects any change to the old log.
    async fn prepare_restore<'a>(
        &self,
        git: &GitRunner,
        folder: &Path,
        previous: &'a GitObjectId,
        receipt: &str,
    ) -> Result<StashUpdate<'a>, GitError> {
        let output = git
            .run(
                None,
                GitCall::read(background_read(folder, &["var", "GIT_COMMITTER_IDENT"])),
            )
            .await?;
        let identity = strip_line_end(output.stdout);
        if identity
            .iter()
            .any(|&byte| matches!(byte, 0 | b'\n' | b'\r' | b'\t'))
        {
            return Err(GitError::Read(changed()));
        }
        let prefix = format!("{} {} ", self.old.as_str(), previous.as_str());
        let suffix = format!("\t{receipt}\n");
        let remaining = git.stash_log_limit().saturating_sub(self.log.bytes.len());
        if prefix.len() + identity.len() + suffix.len() > remaining {
            return Err(GitError::Read(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "the stash history has no room for a recovery entry within the read limit",
            )));
        }
        let record = [prefix.as_bytes(), identity.as_slice(), suffix.as_bytes()].concat();
        let line = LineRef::from_bytes(&record)
            .map_err(|error| GitError::Read(io::Error::other(error)))?;
        check_time(&line).map_err(GitError::Read)?;
        if line.message != receipt.as_bytes() || line.signature.name.is_empty() {
            return Err(GitError::Read(changed()));
        }
        let text = |bytes: &[u8]| {
            std::str::from_utf8(bytes)
                .map(str::to_owned)
                .map_err(|error| GitError::Read(io::Error::other(error)))
        };
        Ok(StashUpdate::Restore {
            previous,
            name: text(line.signature.name)?,
            email: text(line.signature.email)?,
            date: format!("@{}", line.signature.time),
        })
    }
}

// A subsequent push can recreate either path before this read. Keep the
// diagnostic receipt on any uncertainty, without writing to the new stack.
fn verify_deleted(common: &Path) -> io::Result<()> {
    for directory in ["refs", "logs/refs"] {
        if let Some(parent) = HeldFolder::open_beneath(common, Path::new(directory))?
            && parent
                .open_isolated_file(&common.join(directory), Path::new("stash"))?
                .is_some()
        {
            return Err(changed());
        }
    }
    Ok(())
}

fn changed() -> io::Error {
    io::Error::other("the stash, its history or its lock changed")
}

fn object_id(bytes: &[u8]) -> io::Result<GitObjectId> {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| GitObjectId::new(text.to_owned()))
        .ok_or_else(changed)
}

// Git ignores zero dates and signatures without a signed, four-digit offset.
fn check_time(line: &LineRef<'_>) -> io::Result<()> {
    let (timestamp, offset) = line.signature.time.split_once(' ').ok_or_else(changed)?;
    if !timestamp.as_bytes().iter().all(u8::is_ascii_digit)
        || timestamp
            .parse::<u64>()
            .ok()
            .is_none_or(|seconds| seconds == 0)
        || offset.len() != 5
        || !matches!(offset.as_bytes()[0], b'+' | b'-')
        || !offset.as_bytes()[1..].iter().all(u8::is_ascii_digit)
    {
        return Err(changed());
    }
    line.signature.time().map_err(io::Error::other)?;
    Ok(())
}

// Preserve every other record byte for byte except the following entry's
// predecessor, exactly as a reflog deletion with --rewrite does.
fn splice(log: &[u8], range: Range<usize>, width: usize) -> Vec<u8> {
    let mut updated = Vec::with_capacity(log.len() - range.len());
    updated.extend_from_slice(&log[..range.start]);
    if range.end < log.len() {
        updated.extend_from_slice(&log[range.start..range.start + width]);
        updated.extend_from_slice(&log[range.end + width..]);
    }
    updated
}
