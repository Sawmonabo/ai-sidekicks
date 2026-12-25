//! Record the exact pair and each staged Git link before its rename. When
//! the repository moves again before the mount write, the same proof can
//! finish the transfer or reconnect the checkout to its original repository.
//! The host owns the row even when a distribution performs the rename.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::repo::mount::{RepoMountId, RepoMountState};
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_platforms::FileFacts;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::StoredJsonFault;
use sidekicks_store::database::writer::DatabaseWriter;
use tokio::sync::{mpsc, oneshot};

use super::links::{Pair, Transfer};
use super::ownership::{TreeRegistration, changed};
use crate::git::process::GitRunner;
use crate::git::turn_snapshot::capture_steps::joined;
use crate::git::worktree::copies::Task;
use crate::git::worktree::creation::rebuild::PendingRebuild;
use crate::git::worktree::rows::{
    UNRELEASED_RUN_IN_WORKTREE_SQL, available_move_target, made_worktree_state_predicate,
};
use crate::wsl::{Request, Work};

/// Which half of the reciprocal pair is being replaced.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) enum Link {
    /// The Git record's path to the checkout.
    Backlink,
    /// The checkout's path to its Git record.
    Pointer,
}

/// The staged file and exact pair checked before publication. Neither a
/// reused directory nor the link text alone suffice.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct IssuedLink {
    /// A single checkout move reserves its original destination even when
    /// replaying the reciprocal links after the checkout has returned.
    pub(crate) checkout_move: Option<PathBuf>,
    /// The pair holding the original checkout.
    pub(crate) owner: TreeRegistration,
    /// The requested checkout path on its own machine.
    pub(super) tree: PathBuf,
    /// The private Git lock verified for an interrupted add, when required.
    pub(super) lock: Option<String>,
    /// Which endpoint the rename will change.
    pub(super) link: Link,
    /// File staged for the intended destination.
    pub(super) staged: FileFacts,
    /// The intended contents after rename.
    pub(super) target: String,
    /// Both files at staging, before the final name check.
    pub(super) before: Pair,
}

impl IssuedLink {
    /// Converts the stored row without including its contents in a fault.
    pub(crate) fn parse(text: String) -> Result<Self, StoredJsonFault> {
        serde_json::from_str(&text).map_err(StoredJsonFault::from)
    }

    /// The canonical form for conditional writes.
    pub(crate) fn text(&self) -> String {
        serde_json::to_string(self).expect("a Git link contains file facts and text")
    }

    /// A retry must hold the same checkout and Git record as the original
    /// transfer, including the exact private lock of an interrupted add.
    pub(crate) fn belongs_to(
        &self,
        owner: &TreeRegistration,
        old: &Path,
        tree: &Path,
        lock: Option<&str>,
    ) -> bool {
        let endpoint = |path: &Path| {
            path.as_os_str() == old.as_os_str() || path.as_os_str() == tree.as_os_str()
        };
        let same_move = match &self.checkout_move {
            Some(destination) => endpoint(destination) && endpoint(&self.tree),
            None => self.tree.as_os_str() == tree.as_os_str(),
        };
        same_move && self.lock.as_deref() == lock && self.owner.same_moved_tree(owner)
    }

    /// A rename can advance change time. It preserves the file's identity,
    /// bytes, size, modification time, link count and the reciprocal link.
    pub(super) fn staged_matches(&self, file: FileFacts) -> bool {
        self.staged.changed <= file.changed
            && self.staged
                == FileFacts {
                    changed: self.staged.changed,
                    ..file
                }
    }
}

#[derive(Serialize, Deserialize)]
enum Response {
    Staged(Box<IssuedLink>),
    Done(Option<FileFacts>),
}

/// The only row the repair is allowed to update.
pub(crate) struct Publication<'a> {
    /// The service writer that holds the mount and its worktree rows.
    pub(crate) writer: &'a DatabaseWriter,
    /// A single checkout move leaves its repository in place.
    pub(crate) checkout_move: Option<&'a Path>,
    /// The mount containing the checkout.
    pub(crate) mount: RepoMountId,
    /// The existing tree row.
    pub(crate) id: WorktreeId,
    /// The row's recorded root, even when a sibling is under repair.
    pub(crate) folder: &'a Path,
    /// The registration observed before repair.
    pub(crate) registration: &'a TreeRegistration,
    /// The rebuild that owns the staging slot, when present.
    pub(crate) pending: Option<&'a PendingRebuild>,
    /// The last receipt. The guarded mount write compares its exact text.
    pub(crate) prior: &'a mut Option<IssuedLink>,
}

impl Publication<'_> {
    /// Commits the verified registration and releases the move's reservation
    /// together. Fails on any intervening change to the original row.
    pub(crate) async fn settle(
        mut self,
        owner: &TreeRegistration,
        pending: Option<&PendingRebuild>,
    ) -> io::Result<()> {
        if self.prior.is_none() {
            return Err(changed());
        }
        self.write(None, owner, pending).await
    }

    async fn save(&mut self, mut stage: IssuedLink) -> io::Result<()> {
        stage.checkout_move = self.checkout_move.map(Path::to_owned);
        self.write(Some(stage), self.registration, self.pending)
            .await
    }

    async fn write(
        &mut self,
        stage: Option<IssuedLink>,
        owner: &TreeRegistration,
        pending: Option<&PendingRebuild>,
    ) -> io::Result<()> {
        let previous = self.registration.text();
        let next = owner.text();
        let statement = WriteStatement {
            sql: format!(
                "UPDATE worktrees
                    SET pending_link = @next, git_registration = @after,
                        pending_rebuild = @next_pending
                  WHERE id = @worktree_id AND fs_root = @folder AND repo_mount_id = @repo_mount_id
                    AND CASE WHEN {moving_checkout} THEN {available}
                             ELSE NOT EXISTS ({running}) END
                    AND NOT EXISTS (SELECT 1 FROM removed_worktrees
                                     WHERE original_worktree_id = @worktree_id
                                       AND removed_at IS NULL)
                    AND git_registration = @owner AND pending_rebuild IS @pending
                    AND pending_link IS @previous AND {}
                    AND EXISTS (SELECT 1 FROM repo_mounts
                                 WHERE id = @repo_mount_id AND state = '{}')",
                made_worktree_state_predicate("worktrees"),
                <&'static str>::from(RepoMountState::Attached),
                available = available_move_target(),
                moving_checkout = self.checkout_move.is_some(),
                running = UNRELEASED_RUN_IN_WORKTREE_SQL.as_str(),
            )
            .into(),
            bindings: StatementBindings::Named(vec![
                nullable_text_binding("@next", stage.as_ref().map(IssuedLink::text).as_deref()),
                text_binding("@worktree_id", self.id.text().as_str()),
                nullable_text_binding(
                    "@checkout_root",
                    self.checkout_move.map(Path::to_string_lossy).as_deref(),
                ),
                text_binding("@folder", &self.folder.to_string_lossy()),
                text_binding("@repo_mount_id", self.mount.text().as_str()),
                text_binding("@owner", &previous),
                text_binding("@after", &next),
                nullable_text_binding(
                    "@next_pending",
                    pending.map(PendingRebuild::text).as_deref(),
                ),
                nullable_text_binding(
                    "@pending",
                    self.pending.map(PendingRebuild::text).as_deref(),
                ),
                nullable_text_binding(
                    "@previous",
                    self.prior.as_ref().map(IssuedLink::text).as_deref(),
                ),
            ]),
            expected_row_count: Some(1),
        };
        let mut statements = vec![statement];
        if stage.is_none() && self.checkout_move.is_some() && previous != next {
            // Returning after an interrupted move can renew just the .git
            // pointer. Only live runs holding the exact prior proof follow.
            statements.push(WriteStatement {
                sql: "UPDATE run_execution_contexts
                         SET checkout_identity =
                             json_set(checkout_identity, '$.root.linked', json(@after))
                       WHERE coalesce(worktree_id, bound_worktree_id) = @id
                         AND released_at IS NULL
                         AND json_extract(checkout_identity, '$.root.linked') = @before"
                    .into(),
                bindings: StatementBindings::Named(vec![
                    text_binding("@id", self.id.text().as_str()),
                    text_binding("@before", &previous),
                    text_binding("@after", &next),
                ]),
                expected_row_count: None,
            });
        }
        self.writer
            .write(statements)
            .await
            .map_err(io::Error::other)?;
        *self.prior = stage;
        Ok(())
    }

    /// Allows at most one publication per endpoint. Each needs a separate
    /// acknowledgement from the host before its rename.
    pub(super) async fn exchange(
        &mut self,
        git: &GitRunner,
        place: &WslPlace,
        transfer: Transfer,
    ) -> io::Result<Option<FileFacts>> {
        let prior = self.prior.clone().map(Box::new);
        let task = Task::Relink(Box::new(transfer.clone()), prior);
        let mut stream = wsl::open(git.spawner(), place, &Request(Work::Copies(task))).await?;
        let mut published = false;
        loop {
            match stream.read_reply().await? {
                Response::Done(result) => {
                    return IssuedLink::check_result(self.prior.as_ref(), published, result);
                }
                Response::Staged(stage) => {
                    stage.check_request(&transfer, self.prior.as_ref(), published)?;
                    self.save(*stage).await?;
                    stream.reply(&()).await?;
                    published = true;
                }
            }
        }
    }
}

/// The disk owner can request one publication. Only the host can authorize it.
pub(crate) enum Permit<'a, 'b> {
    /// The pending rebuild already identifies this sibling and its unchanged
    /// checkout pointer. Only a backlink can be repaired under this claim.
    Rebuilding,
    /// One native disk and database.
    Local(&'a mut Publication<'b>),
    /// Guest disk, host database.
    Guest(&'a mut WslStream, Option<Box<IssuedLink>>),
}

impl Permit<'_, '_> {
    /// The preceding attempt's durable proof, if it stopped before updating the mount.
    pub(super) fn prior(&self) -> Option<&IssuedLink> {
        match self {
            Self::Rebuilding => None,
            Self::Local(row) => row.prior.as_ref(),
            Self::Guest(_, prior) => prior.as_deref(),
        }
    }

    async fn record(&mut self, stage: IssuedLink) -> io::Result<()> {
        match self {
            Self::Rebuilding => match stage.link {
                Link::Backlink => Ok(()),
                Link::Pointer => Err(changed()),
            },
            Self::Local(row) => row.save(stage).await,
            Self::Guest(stream, _) => {
                stream.reply(&Response::Staged(Box::new(stage))).await?;
                stream.read_reply().await
            }
        }
    }

    /// Send the last guest frame only after all link checks have completed.
    pub(crate) async fn finished(
        stream: &mut WslStream,
        result: Option<FileFacts>,
    ) -> io::Result<()> {
        stream.reply(&Response::Done(result)).await
    }
}

/// The blocking writer waits for one authorization at a time.
pub(super) struct Staged(mpsc::Sender<(IssuedLink, oneshot::Sender<()>)>);

impl Staged {
    /// Waits on the blocking thread while the staged file is still open.
    /// Fails closed on cancellation or a lost acknowledgement.
    pub(super) fn authorize(&self, issued: IssuedLink) -> io::Result<()> {
        let (reply, response) = oneshot::channel();
        self.0
            .blocking_send((issued, reply))
            .map_err(|_| changed())?;
        response.blocking_recv().map_err(io::Error::other)
    }
}

/// Runs the checked rename on a blocking thread. A failed or unnecessary
/// write closes the channel and leaves the prior claim in place.
pub(super) async fn publish(
    mut permit: Permit<'_, '_>,
    work: impl FnOnce(Staged) -> io::Result<Option<FileFacts>> + Send + 'static,
) -> io::Result<Option<FileFacts>> {
    let (send, mut receive) = mpsc::channel(1);
    let writing = tokio::task::spawn_blocking(move || work(Staged(send)));
    while let Some((stage, reply)) = receive.recv().await {
        permit.record(stage).await?;
        reply.send(()).map_err(|_| changed())?;
    }
    joined(writing.await)
}
