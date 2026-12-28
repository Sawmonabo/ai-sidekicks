//! The Windows database owns each intent and its completion. A lost acknowledgment leaves
//! the intent for recovery, since Windows may have committed it just before the disconnect.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::worktree::copy_progress::WorktreeCopy;
use sidekicks_contracts::worktree::lifecycle::RemovedWorktreeId;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_std::error_description::describe_error;
use sidekicks_std::keyed_lock::KeyedLock;
use tokio::sync::{mpsc, oneshot};

use super::Task;
use crate::git::worktree::claims::{Claims, read_claims};
use crate::git::worktree::copy_progress::WorktreeCopiesUnderWay;
use crate::git::worktree::kept_copy::held_work::{HeldWorkSubject, log_landed_late};
use crate::git::worktree::kept_copy::{KeptCopyRowWrites, KeptWorktreeState, RowWriteError};
use crate::git::worktree::put_back::{PutBackBranch, PutBackMark, PutBackMarks};
use crate::git::worktree::removed_store::restore::{KeptCopyPutBackMarks, RecordedPutBack};
use crate::git::worktree::removed_store::rollback::{ReturnRegistration, ReturningTree};
use crate::git::worktree::removed_store::rows::KeptCopyMount;
use crate::git::worktree::removed_store::{PendingKeptCopy, RemovedWorktreeStore};
use crate::git::worktree::tree_records::ownership::TreeRegistration;
use crate::wsl::{Request, Work};

// A disconnected Windows request can release its database hold before the distribution
// finishes a move. Repair on this disk must wait until that work has settled.
static DISCARDS: LazyLock<Arc<KeyedLock<RemovedWorktreeId>>> = LazyLock::new(Arc::default);

/// Finishes an admitted discard, undo or repair even when its response stream closes.
/// Holds the guest open until completion. Fails with the work's error or an interrupted task.
pub(super) fn hold_discard<T: Send + 'static>(
    id: RemovedWorktreeId,
    work: impl Future<Output = io::Result<T>> + Send + 'static,
) -> impl Future<Output = io::Result<T>> + Send {
    // Box the work before capture to keep the stream's future small.
    // The spawned task owns the work while the stream awaits its result.
    let work = Box::pin(work);
    async move {
        let active = wsl::hold_guest_request();
        DISCARDS
            .run_held(
                id,
                async move {
                    let _active = active;
                    work.await
                },
                log_landed_late("settling a worktree discard", HeldWorkSubject::KeptCopy(id)),
            )
            .await
            .map_err(io::Error::other)?
    }
}

#[derive(Serialize, Deserialize)]
enum Frame {
    Query(Query),
    Progress(Option<WorktreeCopy>),
    Finished,
}

#[derive(Serialize, Deserialize)]
enum Query {
    Claims,
    Pending,
    State(KeptWorktreeState),
    Forget,
    Renew(Box<TreeRegistration>),
    Taken(PathBuf),
    Mark(PutBackMark),
    Clear,
    Record(PathBuf, Option<PutBackBranch>, Box<TreeRegistration>),
}

#[derive(Serialize, Deserialize)]
enum Answer {
    Claims(Claims),
    Written,
    Taken(bool),
    Recorded(RecordedPutBack),
}

type Response = Result<Answer, String>;

/// The only row this stream is allowed to change.
pub(crate) enum Row<'a> {
    /// Read current claims without changing a row.
    ReadOnly,
    /// Renew the registration of a checkout returned during rollback.
    Returning(ReturningTree<'a>),
    /// Record or undo a pending discard and renew its registration if needed.
    Keeping(&'a PendingKeptCopy<'a>),
    /// Check names, manage the recovery mark and record the checkout on this mount.
    Restoring(&'a KeptCopyPutBackMarks<'a>, &'a KeptCopyMount),
}

impl Row<'_> {
    async fn answer(
        &self,
        store: &RemovedWorktreeStore,
        place: &WslPlace,
        query: Query,
    ) -> Result<Answer, RowWriteError> {
        match (self, query) {
            (_, Query::Claims) => {
                return Ok(Answer::Claims(
                    read_claims(&store.deps.reads, Some(Place::Wsl(place.clone()))).await?,
                ));
            }
            (Self::Keeping(writes), Query::Pending) => writes.record_pending().await?,
            (Self::Keeping(writes), Query::State(state)) => writes.record_state(&state).await?,
            (Self::Keeping(writes), Query::Forget) => writes.forget_pending().await?,
            (Self::Keeping(writes), Query::Renew(next)) => writes.renew(&next).await?,
            (Self::Returning(writes), Query::Renew(next)) => writes.renew(&next).await?,
            (Self::Restoring(marks, _), Query::Taken(folder)) => {
                return Ok(Answer::Taken(marks.is_claimed(&folder).await?));
            }
            (Self::Restoring(marks, _), Query::Mark(mark)) => marks.write(&mark).await?,
            (Self::Restoring(marks, _), Query::Clear) => marks.clear().await?,
            (Self::Restoring(marks, mount), Query::Record(folder, branch, owner)) => {
                return Ok(Answer::Recorded(
                    store
                        .record_put_back(marks.kept, mount, &folder, branch.as_ref(), *owner)
                        .await?,
                ));
            }
            _ => return Err(unexpected().into()),
        }
        Ok(Answer::Written)
    }
}

/// Serves the guest's database operations until it has completed the filesystem work.
pub(crate) async fn exchange<T: DeserializeOwned>(
    store: &RemovedWorktreeStore,
    distribution: &WslPlace,
    task: Task,
    row: Row<'_>,
) -> io::Result<T> {
    let mut stream = wsl::open(
        store.deps.git.spawner(),
        distribution,
        &Request(Work::Copies(task)),
    )
    .await?;
    let mut report = None;
    loop {
        match stream.read_reply().await? {
            Frame::Query(query) => {
                let result = row
                    .answer(store, distribution, query)
                    .await
                    .map_err(|error| describe_error(error.as_ref()));
                stream.reply(&result).await?;
            }
            Frame::Progress(copy) => store.deps.copies.report_progress(&mut report, copy),
            Frame::Finished => {
                return stream
                    .read_reply::<Result<T, String>>()
                    .await?
                    .map_err(io::Error::other);
            }
        }
    }
}

/// One distribution operation's access to the Windows records.
#[derive(Clone)]
pub(crate) struct Desktop(mpsc::Sender<(Query, oneshot::Sender<Response>)>);

/// Serializes concurrent row requests and relays only the newest progress reading.
pub(super) async fn serve<
    T: Serialize,
    F: AsyncFnOnce(Desktop, WorktreeCopiesUnderWay) -> io::Result<T>,
>(
    mut stream: WslStream,
    operation: F,
) -> io::Result<()> {
    let (sender, mut requests) = mpsc::channel(1);
    let copies = WorktreeCopiesUnderWay::default();
    let mut progress = copies.follow(None);
    let work = operation(Desktop(sender), copies);
    tokio::pin!(work);
    loop {
        tokio::select! {
            Some((query,reply)) = requests.recv() => {
                stream.reply(&Frame::Query(query)).await?;
                reply.send(stream.read_reply().await?).map_err(|undelivered| match undelivered {
                    Ok(_) => unexpected(),
                    Err(failure) => io::Error::new(io::ErrorKind::InvalidData, failure),
                })?;
            }
            Some(mut reading) = progress.next() => {
                stream.reply(&Frame::Progress(reading.copies.pop())).await?;
            }
            result = &mut work => {
                let answer = result.map_err(|error| describe_error(&error));
                stream.reply(&Frame::Finished).await?;
                return stream.reply(&answer).await;
            }
        }
    }
}

fn unexpected() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "unexpected worktree record message",
    )
}

impl Desktop {
    async fn call(&self, query: Query) -> io::Result<Response> {
        let (send, receive) = oneshot::channel();
        self.0
            .send((query, send))
            .await
            .map_err(|error| io::Error::new(io::ErrorKind::BrokenPipe, error))?;
        receive.await.map_err(io::Error::other)
    }

    async fn ask(&self, query: Query) -> io::Result<Answer> {
        self.call(query).await?.map_err(io::Error::other)
    }

    async fn write_row<E: From<io::Error>>(&self, query: Query) -> Result<(), E> {
        match self.ask(query).await? {
            Answer::Written => Ok(()),
            Answer::Claims(_) | Answer::Taken(_) | Answer::Recorded(_) => Err(unexpected().into()),
        }
    }

    /// A fresh, consistent view of the distribution's worktree and branch claims.
    pub(crate) async fn claims(&self) -> io::Result<Claims> {
        match self.ask(Query::Claims).await? {
            Answer::Claims(claims) => Ok(claims),
            Answer::Written | Answer::Taken(_) | Answer::Recorded(_) => Err(unexpected()),
        }
    }

    /// Only a definite write refusal permits undo. A broken stream keeps the recovery mark.
    pub(super) async fn record(
        &self,
        folder: &Path,
        branch: Option<PutBackBranch>,
        owner: TreeRegistration,
    ) -> io::Result<Result<RecordedPutBack, String>> {
        match self
            .call(Query::Record(folder.into(), branch, Box::new(owner)))
            .await?
        {
            Ok(Answer::Recorded(recorded)) => Ok(Ok(recorded)),
            Ok(Answer::Claims(_) | Answer::Written | Answer::Taken(_)) => Err(unexpected()),
            Err(failure) => Ok(Err(failure)),
        }
    }
}

impl ReturnRegistration for Desktop {
    async fn renew(&self, next: &TreeRegistration) -> io::Result<()> {
        self.write_row(Query::Renew(Box::new(next.clone()))).await
    }
}

impl KeptCopyRowWrites for Desktop {
    async fn record_pending(&self) -> Result<(), RowWriteError> {
        self.write_row(Query::Pending).await
    }

    async fn record_state(&self, state: &KeptWorktreeState) -> Result<(), RowWriteError> {
        self.write_row(Query::State(state.clone())).await
    }

    async fn forget_pending(&self) -> Result<(), RowWriteError> {
        self.write_row(Query::Forget).await
    }
}

impl PutBackMarks for Desktop {
    async fn is_folder_taken(&self, folder: &Path) -> Result<bool, RowWriteError> {
        match self.ask(Query::Taken(folder.into())).await? {
            Answer::Taken(claimed) => Ok(claimed || tokio::fs::try_exists(folder).await?),
            Answer::Claims(_) | Answer::Written | Answer::Recorded(_) => Err(unexpected().into()),
        }
    }

    async fn write(&self, mark: &PutBackMark) -> Result<(), RowWriteError> {
        self.write_row(Query::Mark(mark.clone())).await
    }

    async fn clear(&self) -> Result<(), RowWriteError> {
        self.write_row(Query::Clear).await
    }
}
