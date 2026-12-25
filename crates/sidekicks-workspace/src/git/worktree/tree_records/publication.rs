//! A repository move can replace a checkout's last durable identity on disks
//! with no directory birth time or generation. Record the staged pointer on
//! the original row before rename, including when Windows owns the database
//! and Git runs in a distribution. Keep that proof until the mount write.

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
use tokio::sync::oneshot;

use super::links::Pair;
use super::ownership::{TreeRegistration, changed};
use crate::git::process::GitRunner;
use crate::git::turn_snapshot::capture_steps::joined;
use crate::git::worktree::copies::Task;
use crate::git::worktree::creation::rebuild::PendingRebuild;
use crate::git::worktree::rows::made_worktree_state_predicate;
use crate::wsl::{Request, Work};

/// The staged pointer and the exact reciprocal link that was checked before
/// its publication. Neither a reused directory nor the link text alone suffice.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct IssuedPointer {
    /// The pair holding the original checkout.
    pub(super) owner: TreeRegistration,
    tree: PathBuf,
    /// File staged for the intended destination.
    pub(super) staged: FileFacts,
    /// The checkout pointer's intended contents after rename.
    pub(super) target: String,
    /// Old checkout pointer and the verified backlink at staging.
    pub(super) before: Pair,
}

impl IssuedPointer {
    /// Converts the stored row without including its contents in a fault.
    pub(crate) fn parse(text: String) -> Result<Self, StoredJsonFault> {
        serde_json::from_str(&text).map_err(StoredJsonFault::from)
    }

    /// The canonical form for conditional writes.
    pub(crate) fn text(&self) -> String {
        serde_json::to_string(self).expect("a Git link contains file facts and text")
    }

    /// The checkout to which the pointer would be published.
    pub(crate) fn tree(&self) -> &Path {
        &self.tree
    }

    /// Replayed writes can only belong to the checkout and record that
    /// the first transfer verified, including an add interrupted under lock.
    pub(super) fn belongs_to(&self, owner: &TreeRegistration) -> bool {
        self.owner.same_moved_tree(owner)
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
    Staged(Box<IssuedPointer>),
    Done(Option<FileFacts>),
}

/// The only row the repair is allowed to update.
pub(crate) struct Publication<'a> {
    /// The service writer that holds the mount and its worktree rows.
    pub(crate) writer: &'a DatabaseWriter,
    /// The mount being moved.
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
    pub(crate) prior: &'a mut Option<IssuedPointer>,
}

impl Publication<'_> {
    /// A return to the healthy original mount can cancel a write only if
    /// the earlier, unmodified pointer still belongs to the recorded pair.
    /// Fails on a lost registration, stale mount or changed claim.
    pub(crate) async fn cancel(mut self, found: &TreeRegistration) -> io::Result<()> {
        if self
            .prior
            .as_ref()
            .is_none_or(|issued| issued.owner != *found)
        {
            return Err(changed());
        }
        self.save(None).await
    }

    async fn save(&mut self, stage: Option<IssuedPointer>) -> io::Result<()> {
        let statement = WriteStatement {
            sql: format!(
                "UPDATE worktrees SET pending_link = @next
                  WHERE id = @id AND fs_root = @folder AND repo_mount_id = @mount
                    AND git_registration = @owner AND pending_rebuild IS @pending
                    AND pending_link IS @previous AND {}
                    AND EXISTS (SELECT 1 FROM repo_mounts
                                 WHERE id = @mount AND state = '{}')",
                made_worktree_state_predicate("worktrees"),
                <&'static str>::from(RepoMountState::Attached),
            )
            .into(),
            bindings: StatementBindings::Named(vec![
                nullable_text_binding("@next", stage.as_ref().map(IssuedPointer::text).as_deref()),
                text_binding("@id", self.id.text().as_str()),
                text_binding("@folder", &self.folder.to_string_lossy()),
                text_binding("@mount", self.mount.text().as_str()),
                text_binding("@owner", &self.registration.text()),
                nullable_text_binding(
                    "@pending",
                    self.pending.map(PendingRebuild::text).as_deref(),
                ),
                nullable_text_binding(
                    "@previous",
                    self.prior.as_ref().map(IssuedPointer::text).as_deref(),
                ),
            ]),
            expected_row_count: Some(1),
        };
        self.writer
            .write(vec![statement])
            .await
            .map_err(io::Error::other)?;
        *self.prior = stage;
        Ok(())
    }

    /// Processes at most one guest request, refusing any additional write.
    /// A disconnect before the acknowledgement cannot publish a pointer.
    pub(super) async fn exchange(
        &mut self,
        git: &GitRunner,
        place: &WslPlace,
        task: Task,
    ) -> io::Result<Option<FileFacts>> {
        let mut stream = wsl::open(git.spawner(), place, &Request(Work::Copies(task))).await?;
        match stream.read_reply().await? {
            Response::Done(result) => return Ok(result),
            Response::Staged(stage) => {
                self.save(Some(*stage)).await?;
                stream.reply(&()).await?;
            }
        }
        match stream.read_reply().await? {
            Response::Done(result) => Ok(result),
            Response::Staged(_) => Err(changed()),
        }
    }
}

/// The disk owner can request one publication. Only the host can authorize it.
pub(crate) enum Permit<'a, 'b> {
    /// One native disk and database.
    Local(&'a mut Publication<'b>),
    /// Guest disk, host database.
    Guest(&'a mut WslStream, Option<Box<IssuedPointer>>),
}

impl Permit<'_, '_> {
    /// The preceding attempt's durable proof, if it stopped before updating the mount.
    pub(super) fn prior(&self) -> Option<&IssuedPointer> {
        match self {
            Self::Local(row) => row.prior.as_ref(),
            Self::Guest(_, prior) => prior.as_deref(),
        }
    }

    async fn record(self, stage: IssuedPointer) -> io::Result<()> {
        match self {
            Self::Local(row) => row.save(Some(stage)).await,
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

/// A single synchronous rendezvous between a staged file and its owner.
pub(super) struct Staged(oneshot::Sender<(IssuedPointer, oneshot::Sender<()>)>);

impl Staged {
    /// Waits on the blocking thread while the staged file is still open.
    /// Fails closed on cancellation or a lost acknowledgement.
    pub(super) fn authorize(
        self,
        owner: &TreeRegistration,
        tree: &Path,
        staged: FileFacts,
        target: &str,
        before: &Pair,
    ) -> io::Result<()> {
        let (reply, response) = oneshot::channel();
        let issued = IssuedPointer {
            owner: owner.clone(),
            tree: tree.to_owned(),
            staged,
            target: target.to_owned(),
            before: before.clone(),
        };
        self.0.send((issued, reply)).map_err(|_| changed())?;
        response.blocking_recv().map_err(io::Error::other)
    }
}

/// Runs the checked rename on a blocking thread. A failed or unnecessary
/// write closes the channel and leaves the prior claim in place.
pub(super) async fn publish(
    permit: Option<Permit<'_, '_>>,
    work: impl FnOnce(Option<Staged>) -> io::Result<Option<FileFacts>> + Send + 'static,
) -> io::Result<Option<FileFacts>> {
    let Some(permit) = permit else {
        return joined(tokio::task::spawn_blocking(move || work(None)).await);
    };
    let (send, receive) = oneshot::channel();
    let writing = tokio::task::spawn_blocking(move || work(Some(Staged(send))));
    if let Ok((stage, reply)) = receive.await {
        permit.record(stage).await?;
        reply.send(()).map_err(|_| changed())?;
    }
    joined(writing.await)
}
