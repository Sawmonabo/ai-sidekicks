//! Consume Git receipts in the task that already owns the checkout watch. A new
//! watch takes a baseline. Only subsequent movements can create session rows.

use std::error::Error;
use std::path::Path;

use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::branch_write_back::standing_guards;
use super::{WatchTarget, WatcherShared};
use crate::git::actions::ActionError;
use crate::git::actions::reflog::{Change, Logs, PAGE, Position};
use crate::git::process::hosting::preferred_remote;
use crate::git::turn_snapshot::source::CheckoutSource;
use crate::git::worktree::reads::{UpstreamDistanceRead, read_current_branch, read_ref_heads};

type Failure = Box<dyn Error + Send + Sync>;

/// The session service resolves a trailer to a run on this exact checkout.
/// The watcher rechecks the original on disk before publishing.
pub type CommitOwner = fn(
    &rusqlite::Connection,
    RunId,
    &WatchTarget,
) -> Result<Option<(SessionId, CheckoutSource)>, Failure>;

#[derive(Default)]
pub(super) struct Outcomes {
    head: Option<Cursor>,
    tracking: Vec<Cursor>,
}

struct Cursor {
    reference: String,
    last: Option<Position>,
}

struct Observer<'a> {
    shared: &'a WatcherShared,
    key: &'a Path,
    target: &'a WatchTarget,
    owner: CommitOwner,
    logs: Logs<'a>,
}

impl Outcomes {
    pub(super) async fn check(&mut self, shared: &WatcherShared, key: &Path, target: &WatchTarget) {
        let Some(&owner) = shared.commit_owner.get() else {
            return;
        };
        if target.vcs_type != VcsType::Git {
            return;
        }
        let git = shared.deps.git.clone().running_guests_only();
        let logs = Logs {
            git: &git,
            place: target.place.as_ref(),
            folder: &target.folder,
        };
        let observer = Observer {
            shared,
            key,
            target,
            owner,
            logs,
        };
        if let Err(error) = self.commits(&observer).await {
            tracing::warn!(
                error = &*error as &(dyn Error + 'static),
                "could not read Git commits for a watched folder"
            );
        }
        if let Err(error) = self.pushes(&observer).await {
            tracing::warn!(
                error = &*error as &(dyn Error + 'static),
                "could not read pushes for a watched folder"
            );
        }
    }

    async fn commits(&mut self, observer: &Observer<'_>) -> Result<(), Failure> {
        let logs = &observer.logs;
        if let Some(cursor) = &mut self.head {
            cursor.advance(observer, None).await?;
        } else {
            self.head = Some(Cursor::baseline(logs, "HEAD".into()).await?);
        }
        Ok(())
    }

    async fn pushes(&mut self, observer: &Observer<'_>) -> Result<(), Failure> {
        let logs = &observer.logs;
        let Some(head) = read_current_branch(logs.git, logs.place, logs.folder).await? else {
            self.tracking.clear();
            return Ok(());
        };
        // Cover Ship's preferred push destination even before the first push sets an
        // upstream. Git may track a different remote or a differently named branch.
        let local = format!("refs/heads/{head}");
        let current = [local.as_str()];
        let (refs, remotes) = tokio::try_join!(
            read_ref_heads(
                logs.git,
                logs.place,
                logs.folder,
                &current,
                UpstreamDistanceRead::Skipped
            ),
            logs.read(&["remote"]),
        )?;
        let mut destinations = Vec::new();
        if let Some(remote) = preferred_remote(&String::from_utf8_lossy(&remotes)) {
            destinations.push(format!("refs/remotes/{remote}/{head}"));
        }
        if let Some(upstream) = refs.get(&local).and_then(|row| row.upstream.as_ref())
            && upstream.starts_with("refs/remotes/")
            && !destinations.contains(upstream)
        {
            destinations.push(upstream.clone());
        }
        self.tracking
            .retain(|cursor| destinations.contains(&cursor.reference));
        let branch = GitRefName::new(head)?;
        for reference in destinations {
            if let Some(cursor) = self
                .tracking
                .iter_mut()
                .find(|cursor| cursor.reference == reference)
            {
                cursor.advance(observer, Some(&branch)).await?;
            } else {
                self.tracking.push(Cursor::baseline(logs, reference).await?);
            }
        }
        Ok(())
    }
}

impl Cursor {
    async fn baseline(logs: &Logs<'_>, reference: String) -> Result<Self, ActionError> {
        let last = logs.latest(&reference).await?;
        Ok(Self { reference, last })
    }

    // Git walks newest first. Count up to the last receipt, then consume oldest
    // first, keeping at most one page plus the anchors. Never skip a burst just
    // because it exceeded a page. A moving log retries from the last durable row.
    async fn advance(
        &mut self,
        observer: &Observer<'_>,
        branch: Option<&GitRefName>,
    ) -> Result<(), Failure> {
        let logs = &observer.logs;
        let mut page = logs.page(&self.reference, 0, PAGE).await?;
        let Some(tip) = page.first().cloned() else {
            self.last = None;
            return Ok(());
        };
        let mut skip = 0;
        let mut result = Ok(());
        loop {
            if let Some(stop) = page
                .iter()
                .position(|entry| Some(entry) == self.last.as_ref())
            {
                page.truncate(stop);
                break;
            }
            if page.len() < PAGE {
                if self.last.is_some() {
                    // The old log was removed or expired. Historical entries no
                    // longer have a provable boundary, so establish a new baseline.
                    self.last = Some(tip);
                    return Ok(());
                }
                break;
            }
            skip += PAGE;
            page = logs.page(&self.reference, skip, PAGE).await?;
        }
        loop {
            if (skip > 0 || page.first() != Some(&tip))
                && !page.is_empty()
                && logs.latest(&self.reference).await?.as_ref() != Some(&tip)
            {
                return Err(ActionError::Unavailable.into());
            }
            for update in page.into_iter().rev() {
                // A transient failure on one row must not hide later acts. Keep
                // the cursor before it so publication can retry against the log.
                if let Err(error) = observer.record(&update, branch).await {
                    result = Err(error);
                } else if result.is_ok() {
                    self.last = Some(update);
                }
            }
            if skip == 0 {
                return result;
            }
            skip -= PAGE;
            page = logs.page(&self.reference, skip, PAGE).await?;
            if page.len() != PAGE || (skip == 0 && page.first() != Some(&tip)) {
                return Err(ActionError::Unavailable.into());
            }
        }
    }
}

impl Observer<'_> {
    async fn record(&self, update: &Position, branch: Option<&GitRefName>) -> Result<(), Failure> {
        let mount = self.target.repo_mount_id;
        let deps = &self.shared.deps;
        let commit = match (branch, update.change()) {
            (None, Change::Commit) => {
                let commit = self.logs.commit(update.revision()).await?;
                let Some(run) = commit.run else {
                    return Ok(());
                };
                let target = self.target.clone();
                let owner = self.owner;
                let Some((session, source)) = deps
                    .reads
                    .read(ReadLength::Short, move |reader| owner(reader, run, &target))
                    .await?
                else {
                    return Ok(());
                };
                source.verify_bound(self.logs.git, self.logs.place).await?;
                Some((session, commit, run))
            }
            (Some(_), Change::Push) => None,
            _ => return Ok(()),
        };
        let occupancy = deps
            .occupancy
            .read(self.logs.git, self.logs.place, &mount)
            .await?;
        let Some(standing) = occupancy.standing_by_folder.get(self.key) else {
            return Ok(());
        };
        let (session, outcome) = if let Some((id, commit, run)) = commit {
            let Some(session) = standing.iter().find(|entry| entry.session_id == id) else {
                return Ok(());
            };
            (session, commit.settled(id, mount, Some(run)))
        } else {
            // A push names no maker. Resolve only the session occupying the folder,
            // leaving an ambiguous shared checkout to explicit Ship receipts.
            let Some(session) = (match standing.as_slice() {
                [only] => Some(only),
                _ => occupancy
                    .running_by_folder
                    .get(self.key)
                    .and_then(|id| standing.iter().find(|entry| entry.session_id == *id)),
            }) else {
                return Ok(());
            };
            let branch = branch.ok_or(ActionError::Invalid)?;
            (
                session,
                update.push(session.session_id, mount, branch.clone()),
            )
        };
        let Some(guards) = standing_guards(self.shared, self.logs.git, self.target, session).await
        else {
            return Err(ActionError::Unavailable.into());
        };
        outcome.publish(&deps.events.appender, guards).await?;
        Ok(())
    }
}
