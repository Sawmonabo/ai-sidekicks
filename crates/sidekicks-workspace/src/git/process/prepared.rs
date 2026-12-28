//! One local stash reference transaction. Git owns the lock and runs the
//! repository's reference hooks. EOF before commit aborts a prepared update.

use std::io;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_platforms::{ChildTree, read_bounded_to_end, read_stderr_left_at_exit};
use sidekicks_std::child_run::end_failed_tree;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::{
    GIT_OUTPUT_MAX_BYTES, GitCall, GitError, GitRunner, SHUTDOWN_STOP_GRACE, exited_failure,
    in_folder,
};

/// Only restoring a previous tip can append a record. Use the same Git
/// committer and raw date the caller measured for that entry.
pub(in crate::git) enum StashUpdate<'a> {
    /// Delete the sole entry.
    Delete,
    /// Lock the unchanged tip for a conditional reflog edit.
    Hold,
    /// Advance to the previous tip with a recovery receipt.
    Restore {
        /// The tip that preceded the carried work.
        previous: &'a GitObjectId,
        /// Git's committer name on the repository host.
        name: String,
        /// The address Git selected with the name.
        email: String,
        /// Git's raw timestamp and time zone for this update.
        date: String,
    },
}

/// Only a failing Git exit after sending commit can have appended a reflog
/// entry before failing to advance the loose reference.
#[derive(Debug)]
pub(in crate::git) enum UpdateFailure {
    /// No confirmed commit failure. This includes a veto during preparation.
    Refused(GitError),
    /// Git received the commit request and reported failure.
    Commit(GitError),
}

impl From<GitError> for UpdateFailure {
    fn from(error: GitError) -> Self {
        Self::Refused(error)
    }
}

struct PreparedChild {
    input: ChildStdin,
    child: ChildTree,
}

/// The process holding refs/stash.lock. A synchronous publication pins the
/// child and its input even if the async runtime shuts down during rename.
#[derive(Clone)]
pub(in crate::git) struct StashLock(Arc<Mutex<Option<PreparedChild>>>);

impl StashLock {
    /// Admit a publication only while the transaction still owns the child.
    pub(in crate::git) fn try_hold(&self) -> Option<impl Drop + Send + use<>> {
        let guard = Arc::clone(&self.0).try_lock_owned().ok()?;
        guard.is_some().then_some(guard)
    }
}

impl GitRunner {
    /// Keep a restoration readable under both limits. The verified listing
    /// contains only the new object id, subject and two NULs per raw record.
    pub(in crate::git) fn stash_log_limit(&self) -> usize {
        GIT_OUTPUT_MAX_BYTES.min(self.limits.output_bytes)
    }

    /// Track the lifetime of a prepared write including the owning reservation.
    /// Dropping its caller must allow Git to abort before shutdown ends the tree.
    pub(in crate::git) async fn track_transaction(
        &self,
        transaction: impl Future<Output = Result<(), GitError>> + Send + 'static,
    ) -> Result<(), GitError> {
        // Timeout detaches the tracked owner. Its caller cancels admission,
        // but a kernel write already in progress retains the prepared lock.
        let timeout = self.limits.timeout;
        tokio::time::timeout(timeout, self.tree_ends.spawn(transaction))
            .await
            .map_err(|_elapsed| GitError::TimedOut { timeout })?
            .map_err(|error| GitError::Read(io::Error::other(error)))?
    }

    /// Prepare a local compare-and-swap, then run the check with Git still holding
    /// refs/stash.lock. A refusal, cancellation or missing acknowledgment fails
    /// the call. The owner must keep polling through abort and child teardown.
    pub(in crate::git) async fn update_stash_ref<Check: Future<Output = Result<(), GitError>>>(
        &self,
        folder: &Path,
        old: &GitObjectId,
        update: StashUpdate<'_>,
        message: &str,
        cancel: &CancellationToken,
        check: impl FnOnce(StashLock) -> Check,
    ) -> Result<(), UpdateFailure> {
        let mut call = GitCall::write(in_folder(
            folder,
            &["update-ref", "--no-deref", "-m", message, "--stdin"],
        ));
        let new = match update {
            StashUpdate::Delete => None,
            StashUpdate::Hold => Some(old),
            StashUpdate::Restore {
                previous,
                name,
                email,
                date,
            } => {
                call = call
                    .with_environment("GIT_COMMITTER_NAME", name)
                    .with_environment("GIT_COMMITTER_EMAIL", email)
                    .with_environment("GIT_COMMITTER_DATE", date);
                Some(previous)
            }
        };
        let request = match new {
            Some(new) => format!("update refs/stash {} {}", new.as_str(), old.as_str()),
            None => format!("delete refs/stash {}", old.as_str()),
        };
        let executable = self.local_executable().await?;
        let prepared = self.prepare(&executable, call).await?;
        let timeout = self.limits.timeout;
        let mut child = tokio::time::timeout(
            timeout,
            self.start_git(
                &executable,
                prepared.arguments,
                prepared.environment,
                vec![cancel.clone()],
                true,
                Stdio::piped(),
            ),
        )
        .await
        .map_err(|_elapsed| GitError::TimedOut { timeout })??;
        let input = child.take_stdin().expect("update-ref has piped input");
        let mut output = child.take_stdout().expect("update-ref has piped output");
        let mut error = child.take_stderr().expect("git has piped standard error");
        let mut diagnostic = Vec::new();
        let bound = self.limits.output_bytes;
        let publication = StashLock(Arc::new(Mutex::new(Some(PreparedChild { input, child }))));
        let mut sent_commit = false;
        let result = {
            let exchange = async {
                let leader = {
                    let mut held = publication.0.lock().await;
                    let owner = held
                        .as_mut()
                        .expect("the transaction owns Git until teardown");
                    owner
                        .input
                        .write_all(format!("start\n{request}\nprepare\n").as_bytes())
                        .await
                        .map_err(GitError::Read)?;
                    owner
                        .child
                        .pin_leader()
                        .map_err(GitError::Read)?
                        .ok_or_else(|| {
                            GitError::Read(io::Error::other("Git exited before preparation"))
                        })?
                };
                acknowledge(&mut output, b"start: ok").await?;
                acknowledge(&mut output, b"prepare: ok").await?;
                tokio::select! {
                    biased;
                    ended = leader.wait_for_end() => {
                        ended.map_err(GitError::Read)?;
                        return Err(GitError::Read(io::Error::other("Git exited during preparation")));
                    }
                    checked = check(publication.clone()) => checked?,
                }
                let mut held = publication.0.lock().await;
                let owner = held
                    .as_mut()
                    .expect("the prepared transaction still owns Git");
                if cancel.is_cancelled() {
                    return Err(GitError::Read(io::ErrorKind::Interrupted.into()));
                }
                owner
                    .input
                    .write_all(b"commit\n")
                    .await
                    .map_err(GitError::Read)?;
                sent_commit = true;
                acknowledge(&mut output, b"commit: ok").await
            };
            let drain = async {
                read_bounded_to_end(Some(&mut error), &mut diagnostic, bound).await?;
                // A closed error pipe alone says nothing about the transaction.
                std::future::pending::<Result<(), GitError>>().await
            };
            tokio::select! {
                biased;
                () = cancel.cancelled() => Err(GitError::Read(io::ErrorKind::Interrupted.into())),
                () = tokio::time::sleep(timeout) => Err(GitError::TimedOut { timeout }),
                read = drain => read,
                result = exchange => result,
            }
        };
        // Dropping the check cancels any late staging. If the final rename already
        // won admission, leave Git holding the reference through publication.
        let PreparedChild { mut child, input } = publication
            .0
            .lock()
            .await
            .take()
            .expect("only the transaction owner takes Git");
        // Closing stdin asks Git to release its own locks even if a hook refused the
        // update. Never wait for a pipe held open by a process a hook left behind.
        drop(input);
        drop(output);
        let finish = async {
            tokio::select! {
                ended = child.wait_for_exit() => {
                    ended.map_err(GitError::Read)?;
                    read_stderr_left_at_exit(&mut error, &mut diagnostic, bound).await?;
                }
                read = read_bounded_to_end(Some(&mut error), &mut diagnostic, bound) => {
                    read?;
                    child.wait_for_exit().await.map_err(GitError::Read)?;
                }
            }
            if result.is_err() {
                // Keep the exited leader pinned until its hook descendants are gone.
                child.end_tree_with_status().await.map_err(GitError::Read)
            } else {
                child.wait().await.map_err(GitError::Read)
            }
        };
        let status = match tokio::time::timeout(SHUTDOWN_STOP_GRACE, finish).await {
            Ok(Ok(status)) => status,
            failed => {
                end_failed_tree(&self.tree_ends, child);
                return Err(match failed {
                    Ok(Err(error)) => error,
                    _ => GitError::TimedOut {
                        timeout: SHUTDOWN_STOP_GRACE,
                    },
                }
                .into());
            }
        };
        if !status.success() {
            let failure = exited_failure(
                status,
                Vec::new(),
                String::from_utf8_lossy(&diagnostic).into_owned(),
            );
            return Err(if sent_commit {
                UpdateFailure::Commit(failure)
            } else {
                UpdateFailure::Refused(failure)
            });
        }
        result.map_err(UpdateFailure::Refused)
    }
}

async fn acknowledge(output: &mut ChildStdout, expected: &[u8]) -> Result<(), GitError> {
    let mut reply = vec![0; expected.len()];
    output
        .read_exact(&mut reply)
        .await
        .map_err(GitError::Read)?;
    let mut end = output.read_u8().await.map_err(GitError::Read)?;
    if end == b'\r' {
        end = output.read_u8().await.map_err(GitError::Read)?;
    }
    if reply != expected || end != b'\n' {
        return Err(GitError::Read(io::Error::other(
            "unexpected update-ref reply",
        )));
    }
    Ok(())
}
