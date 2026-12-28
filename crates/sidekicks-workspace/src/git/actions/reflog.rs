//! Authoritative changes reported by Git. Positions include the full selector with Git's raw
//! reflog time. A fetch can move the same ref to the same object as a push.

use std::path::Path;

use sidekicks_contracts::git::local::GitSettledPayload;
use sidekicks_contracts::git::shared::{GitRefName, GitShortObjectId};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;

use super::{ActionError, Plan, Settlement};
use crate::git::process::{GitCall, GitError, GitRunner, background_read, strip_line_end};

/// Maximum reflog entries the watcher requests per page.
pub(crate) const PAGE: usize = 32;

/// The position at which to stop a walk. A ref without a reflog has no position.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Position {
    commit: GitObjectId,
    selector: String,
    change: Change,
}

/// Keep only the actions that constitute receipts. Checkouts, resets and fetches advance
/// the cursor without reporting a new act.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Change {
    /// Git recorded a new commit, including an amend.
    Commit,
    /// A push updated a tracking ref.
    Push,
    /// An entry that advances the cursor without a receipt.
    Other,
}

/// Git selection shared by the watcher and a foreground Ship command.
pub(crate) struct Logs<'a> {
    /// Runner that owns the checkout's Git commands.
    pub(crate) git: &'a GitRunner,
    /// Distribution that owns the checkout, or none for the local machine.
    pub(crate) place: Option<&'a Place>,
    /// Working directory used to select the repository and worktree.
    pub(crate) folder: &'a Path,
}

impl<'a> Logs<'a> {
    pub(super) fn from_plan(plan: &'a Plan) -> Self {
        Self {
            git: &plan.checkout.git,
            place: plan.checkout.place.as_ref(),
            folder: &plan.checkout.root,
        }
    }

    /// Return raw output for a background read or propagate the Git failure.
    pub(crate) async fn read(&self, args: &[&str]) -> Result<Vec<u8>, GitError> {
        Ok(self
            .git
            .run(
                self.place,
                GitCall::read(background_read(self.folder, args)),
            )
            .await?
            .stdout)
    }

    /// Return the newest entry if present. Fail on unreadable or malformed output.
    pub(crate) async fn latest(&self, reference: &str) -> Result<Option<Position>, ActionError> {
        Ok(self.page(reference, 0, 1).await?.pop())
    }

    /// Native Git reads both file and reftable reflogs. A missing log can be an unborn
    /// HEAD, a remote that has never been pushed, or a repository with logging disabled.
    pub(crate) async fn page(
        &self,
        reference: &str,
        skip: usize,
        count: usize,
    ) -> Result<Vec<Position>, ActionError> {
        let result = self
            .read(&[
                "--no-replace-objects",
                "log",
                "--walk-reflogs",
                "--date=raw",
                "--no-patch",
                "--no-notes",
                "--no-show-signature",
                "-z",
                "--format=%H%x00%gD%x00%gs",
                &format!("--max-count={count}"),
                &format!("--skip={skip}"),
                reference,
                "--",
            ])
            .await;
        let bytes = match result {
            Ok(bytes) => bytes,
            Err(error) => {
                if self
                    .read(&["reflog", "exists", reference])
                    .await
                    .is_err_and(|e| e.exit_code() == Some(1))
                {
                    return Ok(Vec::new());
                }
                return Err(error.into());
            }
        };
        let mut fields = bytes.split(|byte| *byte == 0);
        let mut records = Vec::new();
        while let Some(id) = fields.next().filter(|id| !id.is_empty()) {
            let commit = GitObjectId::new(String::from_utf8_lossy(id).into_owned())
                .ok_or(ActionError::Invalid)?;
            let selector =
                String::from_utf8_lossy(fields.next().ok_or(ActionError::Invalid)?).into_owned();
            let action = fields.next().ok_or(ActionError::Invalid)?;
            let change = if action == b"update by push" {
                Change::Push
            } else if action.starts_with(b"commit:") || action.starts_with(b"commit (") {
                Change::Commit
            } else {
                Change::Other
            };
            records.push(Position {
                commit,
                selector,
                change,
            });
        }
        Ok(records)
    }

    /// Read Git's subject and trailer from the exact object that moved HEAD.
    pub(crate) async fn commit(&self, revision: &str) -> Result<Commit, ActionError> {
        let bytes = strip_line_end(
            self.read(&[
                "--no-replace-objects",
                "log",
                "-1",
                "--no-show-signature",
                "--no-notes",
                "--format=%H%x00%h%x00%(trailers:key=Agent-Run,valueonly)%x00%s",
                revision,
                "--",
            ])
            .await?,
        );
        let text = String::from_utf8_lossy(&bytes);
        let mut fields = text.splitn(4, '\0');
        let id = fields
            .next()
            .and_then(|s| GitObjectId::new(s.to_owned()))
            .ok_or(ActionError::Invalid)?;
        let short = fields
            .next()
            .and_then(|s| GitShortObjectId::new(s.to_owned()))
            .ok_or(ActionError::Invalid)?;
        let run = fields.next().and_then(|s| RunId::new(s.trim()).ok());
        let subject = fields.next().ok_or(ActionError::Invalid)?.to_owned();
        Ok(Commit {
            id,
            short,
            run,
            subject,
        })
    }
}

/// A pinned subject and the only actor claim, if the object supplies exactly one run.
pub(crate) struct Commit {
    id: GitObjectId,
    short: GitShortObjectId,
    /// Run named by the commit trailer, subject to verification by the watcher.
    pub(crate) run: Option<RunId>,
    subject: String,
}

impl Commit {
    /// Identify a commit receipt by its full object ID and use the caller's confirmed run.
    pub(crate) fn settled(
        self,
        session: SessionId,
        mount: RepoMountId,
        run_id: Option<RunId>,
    ) -> Settlement {
        let key = self.id.as_str().to_owned();
        Settlement::direct(
            session,
            GitSettledPayload::Committed {
                session_id: session,
                commit_id: self.id,
                short_id: self.short,
                subject: self.subject,
                run_id,
            },
        )
        .identified(mount, &["commit", &key])
    }
}

impl Position {
    /// The action Git recorded for this movement.
    pub(crate) fn change(&self) -> Change {
        self.change
    }

    /// Full object ID at this reflog position.
    pub(crate) fn revision(&self) -> &str {
        self.commit.as_str()
    }

    /// Identify a push receipt by both its selector and the object it reached.
    pub(crate) fn push(
        &self,
        session: SessionId,
        mount: RepoMountId,
        branch: GitRefName,
    ) -> Settlement {
        Settlement::direct(
            session,
            GitSettledPayload::Pushed {
                session_id: session,
                branch,
            },
        )
        .identified(mount, &["push", &self.selector, self.revision()])
    }
}
