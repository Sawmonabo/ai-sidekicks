//! One run of a child program to its end, bounded in time and in output, leading a process tree of
//! its own that ends whole when the run fails.

use std::error::Error;
use std::io;
use std::time::Duration;

use futures::future::BoxFuture;
use sidekicks_platforms::{
    ChildTree, ChildTreeOutput, ChildTreeOutputError, Spawner, is_native_spawn_refusal,
};
use tokio::io::AsyncWrite;
use tokio::process::Command;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// Why a child did not run to its end within its bounds.
#[derive(Debug, thiserror::Error)]
pub enum ChildRunError {
    /// The child could not be built or started.
    #[error("the program could not be started")]
    Start(#[source] io::Error),
    /// Its input could not be written, its output could not be read, or one stream passed its
    /// bound.
    #[error("the program's output could not be read")]
    Output(#[source] ChildTreeOutputError),
    /// It did not exit within its deadline.
    #[error("the program did not exit within its deadline")]
    TimedOut,
}

// Both read paths can outlive their requester while queued or preparing
// the command. Do the last check immediately before the native spawn.
fn check_start(cancel: &CancellationToken, until: Instant) -> io::Result<()> {
    if cancel.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    if Instant::now() >= until {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(())
}

/// Runs the command `build` makes to its end and answers what it printed and how it exited,
/// whatever the exit status, which the caller reads. `build` runs on the spawner thread, which
/// starts the child leading a tree of its own with the standard streams `build` set; `input`, when
/// given, is written to its standard input. Queueing, launch and exit share `deadline`, each output
/// stream held to `output_bound` bytes. On any failure the answer comes at once and the whole tree
/// is ended after: on a task `tree_ends` tracks, so a shutdown can wait for it, or by its drop,
/// which ends it on a blocking thread, when `None`. So no process holds the caller past the
/// deadline.
pub async fn run_child_to_end(
    spawner: &Spawner,
    build: impl FnOnce() -> io::Result<Command> + Send + 'static,
    input: Option<Vec<u8>>,
    deadline: Duration,
    output_bound: usize,
    tree_ends: Option<&TaskTracker>,
) -> Result<ChildTreeOutput, ChildRunError> {
    let until = Instant::now() + deadline;
    let cancel = CancellationToken::new();
    let _withdraw = cancel.clone().drop_guard();
    // A native spawn may still be in progress when the caller leaves. Register
    // before enqueueing and keep that task through handoff to the teardown task.
    let spawner = spawner.clone();
    let cleanup = tree_ends.cloned();
    let owner = async move {
        let queued = cancel.clone();
        let mut child = spawner
            .run(move || {
                check_start(&queued, until)?;
                ChildTree::start_with(build()?, std::process::id(), |native| {
                    check_start(&queued, until)?;
                    native.spawn()
                })
            })
            .await
            .map_err(ChildRunError::Start)?
            .map_err(|error| {
                if error.kind() == io::ErrorKind::TimedOut && Instant::now() >= until {
                    ChildRunError::TimedOut
                } else {
                    ChildRunError::Start(error)
                }
            })?;
        let waited = Box::pin(child.wait_with_output(input, output_bound));
        let failure = match cancel.run_until_cancelled(waited).await {
            Some(Ok(output)) => return Ok(output),
            Some(Err(error)) => ChildRunError::Output(error),
            None => ChildRunError::TimedOut,
        };
        if let Some(tracker) = cleanup {
            end_failed_tree(&tracker, child);
        }
        Err(failure)
    };
    if let Some(tracker) = tree_ends {
        timeout_at(until, tracker.spawn(owner))
            .await
            .map_err(|_| ChildRunError::TimedOut)?
            .map_err(|error| ChildRunError::Start(io::Error::other(error)))?
    } else {
        timeout_at(until, owner)
            .await
            .map_err(|_| ChildRunError::TimedOut)?
    }
}

/// Ends `child`'s whole tree, a run of which failed, on a task `tree_ends` tracks; a failure to end
/// it is logged.
pub fn end_failed_tree(tree_ends: &TaskTracker, mut child: ChildTree) {
    tree_ends.spawn(async move {
        if let Err(error) = child.end_tree().await {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the processes of a program run that failed could not be ended"
            );
        }
    });
}

/// A prepared child command and the bytes to write to its piped standard input, if any.
pub struct ChildCommand {
    /// The command with its standard streams configured.
    pub command: Command,
    /// The input to exchange while reading the bounded output.
    pub input: Option<Vec<u8>>,
}

/// The last ownership check for a child with private resources.
pub enum ChildCheck {
    /// Check synchronously when the native command is about to start.
    AtSpawn(Box<dyn FnOnce() -> io::Result<()> + Send>),
    /// Start a bounded asynchronous check after queueing. Pending disk reads
    /// yield the spawner thread to other launches.
    AfterQueue(BoxFuture<'static, io::Result<()>>),
}

type StdoutWriter<T> = dyn Fn(&mut T) -> &mut (dyn AsyncWrite + Unpin + Send) + Send;
type StdoutDrain<T> = dyn FnMut(&mut T, Option<&[u8]>) -> Result<(), ChildTreeOutputError> + Send;

/// How to read a private child's output while retaining its resources through teardown.
pub enum ChildRead<T> {
    /// Keep both streams within this many bytes each.
    Buffered(usize),
    /// Write standard output to a resource retained until the tree stops.
    Written {
        /// The most bytes to retain from standard error or in the exit drain.
        bound: usize,
        /// Select the writer in the private resource.
        writer: Box<StdoutWriter<T>>,
    },
    /// Consume standard output through the leader's exit.
    Streamed {
        /// The most bytes to retain from standard error or in the exit drain.
        bound: usize,
        /// Receive each chunk and a final `None` after draining the pipe at exit.
        drain: Box<StdoutDrain<T>>,
    },
}

/// Run a bounded read whose private resources must survive cancellation. Check them
/// after queueing, immediately before spawn. Return the resource after ending the whole
/// tree, including survivors of a successful read. An unconfirmed start or teardown
/// hands the resource to `unconfirmed` instead of its usual cleanup.
/// A caller that times out leaves the same owner to finish teardown.
pub async fn run_child_to_reap<R: Send + 'static>(
    spawner: &Spawner,
    ChildCommand { command, input }: ChildCommand,
    check: ChildCheck,
    deadline: Duration,
    output: ChildRead<R>,
    resource: R,
    unconfirmed: impl FnOnce(R) + Send + 'static,
) -> io::Result<(ChildTreeOutput, R)> {
    let spawner = spawner.clone();
    let cancel = CancellationToken::new();
    let _withdraw = cancel.clone().drop_guard();
    let queued = cancel.clone();
    let until = Instant::now() + deadline;
    let owner = tokio::spawn(async move {
        let (verify, at_spawn) = match check {
            ChildCheck::AtSpawn(check) => (None, Some(check)),
            ChildCheck::AfterQueue(verify) => (Some(verify), None),
        };
        let (mut tree, mut cleanup) = spawner
            .run_checked(verify, move || {
                ChildCleanup::start(command, resource, unconfirmed, || {
                    if let Some(check) = at_spawn {
                        check()?;
                    }
                    check_start(&queued, until)
                })
            })
            .await??;
        let output = cancel
            .run_until_cancelled(async {
                match output {
                    ChildRead::Buffered(bound) => tree.read_output_until_exit(input, bound).await,
                    ChildRead::Written { bound, writer } => {
                        let (resource, _) = cleanup.0.as_mut().expect("the tree owns its resource");
                        let stderr = tree
                            .write_output_until_exit(input, bound, writer(resource))
                            .await?;
                        Ok((Vec::new(), stderr))
                    }
                    ChildRead::Streamed { bound, mut drain } => {
                        let (resource, _) = cleanup.0.as_mut().expect("the tree owns its resource");
                        let stderr = tree
                            .stream_output_until_exit(input, bound, |chunk| {
                                drain(resource, Some(chunk))
                            })
                            .await?;
                        drain(resource, None)?;
                        Ok((Vec::new(), stderr))
                    }
                }
            })
            .await;
        let status = tree.end_tree_with_status().await.inspect_err(|error| {
            tracing::warn!(
                error = error as &(dyn Error + 'static),
                "the processes using a private folder could not be ended"
            );
        })?;
        let resource = cleanup.release();
        let (stdout, stderr) = output
            .ok_or(io::ErrorKind::Interrupted)?
            .map_err(io::Error::other)?;
        Ok::<_, io::Error>((
            ChildTreeOutput {
                status,
                stdout,
                stderr,
            },
            resource,
        ))
    });
    timeout_at(until, owner)
        .await
        .map_err(|_| io::ErrorKind::TimedOut)??
}

/// A private resource held until the child's whole tree has ended. A dropped
/// handoff or a lost worker cannot confirm that the resource is safe to remove.
pub struct ChildCleanup<R, F: FnOnce(R)>(Option<(R, F)>);

impl<R, F: FnOnce(R)> ChildCleanup<R, F> {
    /// Run the last check immediately before spawn. Only a definitive refusal
    /// can drop the resource normally before the caller confirms teardown.
    pub fn start(
        command: Command,
        resource: R,
        unconfirmed: F,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<(ChildTree, Self)> {
        let mut cleanup = Self(None);
        let tree = ChildTree::start_with(command, std::process::id(), |native| {
            check()?;
            cleanup.0 = Some((resource, unconfirmed));
            native.spawn().inspect_err(|error| {
                if is_native_spawn_refusal(error) {
                    drop(cleanup.0.take());
                }
            })
        })?;
        Ok((tree, cleanup))
    }

    /// Recover the resource after confirming the whole tree has ended.
    pub fn release(mut self) -> R {
        self.0.take().expect("the started tree owns its resource").0
    }
}

impl<R, F: FnOnce(R)> Drop for ChildCleanup<R, F> {
    fn drop(&mut self) {
        if let Some((resource, unconfirmed)) = self.0.take() {
            unconfirmed(resource);
        }
    }
}
