//! The disk asks the request owner to check hosting after stopping Git's watcher,
//! then to reserve retirement. The disk rechecks the checkout after approval.
//! Only a terminal reply settles a guest write. A caller timeout leaves its
//! reservations in force.

use std::path::PathBuf;
use std::time::Duration;

use futures::future::BoxFuture;
use sidekicks_contracts::place::WslPlace;
use sidekicks_platforms::wsl::{self, WslStream};
use tokio::sync::{mpsc, oneshot};

use super::{FolderProcessHold, GitRunner, Task, WorktreeCleanupError, changed};
use crate::git::process::GIT_COMMAND_TIMEOUT;
use crate::wsl::{Request, Work};

const BOUND: Duration = GIT_COMMAND_TIMEOUT.saturating_add(wsl::CALL_DEADLINE);

type Check<'a> = BoxFuture<'a, Result<(), WorktreeCleanupError>>;

/// Both checks are run in order on the machine that owns the session.
pub(in crate::git::worktree) enum Approval<'a> {
    /// The request owner holds the checkout and process reservations.
    Host {
        review: Check<'a>,
        commit: Check<'a>,
    },
    /// A guest performing disk checks on the same request.
    Guest(&'a mut WslStream),
}

impl Approval<'_> {
    pub(super) async fn review(&mut self) -> Result<(), WorktreeCleanupError> {
        match self {
            Self::Host { review, .. } => review.await,
            Self::Guest(stream) => ask_host(stream).await,
        }
    }

    pub(super) async fn commit(self) -> Result<(), WorktreeCleanupError> {
        match self {
            Self::Host { commit, .. } => commit.await,
            Self::Guest(stream) => ask_host(stream).await,
        }
    }

    pub(super) async fn remove_in_guest(
        self,
        git: &GitRunner,
        distribution: &WslPlace,
        owner: PathBuf,
        task: Task,
        holds: Vec<FolderProcessHold>,
    ) -> Result<u64, WorktreeCleanupError> {
        let Self::Host { review, commit } = self else {
            return Err(changed());
        };
        let spawner = git.spawner().clone();
        let place = distribution.clone();
        let (send, mut checks) = mpsc::channel::<oneshot::Sender<bool>>(1);
        // The write receipt owns both the folder and host record holds beyond
        // caller cancellation, including a reset in the middle of a file call.
        let mut write = tokio::spawn(async move {
            let _holds = holds;
            wsl::write_with_checks::<u64, _, _>(
                &spawner,
                &place,
                &owner,
                &Request(Work::Copies(task)),
                (&(), None),
                wsl::WritePolicy::Retire(BOUND),
                move |()| {
                    let send = send.clone();
                    async move {
                        let (answer, allowed) = oneshot::channel();
                        send.send(answer).await.is_ok() && allowed.await.unwrap_or(false)
                    }
                },
            )
            .await
        });
        let result = tokio::time::timeout(BOUND, async {
            for check in [review, commit] {
                let Some(mut answer) = checks.recv().await else {
                    break;
                };
                let result = tokio::select! {
                    () = answer.closed() => break,
                    result = check => result,
                };
                let delivered = answer.send(result.is_ok()).is_ok();
                result?;
                if !delivered {
                    break;
                }
            }
            drop(checks);
            (&mut write)
                .await
                .map_err(|error| WorktreeCleanupError::Removal(error.into()))?
                .map_err(WorktreeCleanupError::Removal)
        })
        .await;
        result.map_err(|error| WorktreeCleanupError::Removal(error.into()))?
    }
}

async fn ask_host(stream: &mut WslStream) -> Result<(), WorktreeCleanupError> {
    let allowed = tokio::time::timeout(BOUND, async {
        stream.reply(&wsl::WriteStep::<(), u64>::Check(())).await?;
        stream.read_reply::<bool>().await
    })
    .await
    .map_err(|error| WorktreeCleanupError::Removal(error.into()))?
    .map_err(WorktreeCleanupError::Removal)?;
    allowed.then_some(()).ok_or_else(changed)
}
