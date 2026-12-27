//! The daemon's spawner thread: the one long-lived thread every child is started from, so a child
//! never outlives the thread that forked it and a Linux parent-death signal fires only with the
//! daemon.

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::thread;

use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};

use crate::sandbox_programs::SandboxProgram;

/// How many jobs wait for the spawner thread before a caller waits for room.
const JOB_CAPACITY: usize = 64;

/// Only this thread runs the synchronous start, even after an asynchronous check.
type Start = Box<dyn FnOnce() + Send>;

enum Job {
    Ready(Start),
    Check(BoxFuture<'static, Start>),
}

/// A handle to the daemon's spawner thread, made once at start and cloned to every crate that
/// starts a child; the thread has the runtime entered, so `tokio::process` spawns there.
#[derive(Clone)]
pub struct Spawner {
    jobs: mpsc::Sender<Job>,
    /// Verified fallback folders, published before the daemon begins serving.
    pub(crate) sandbox_programs: Arc<OnceLock<Vec<(SandboxProgram, PathBuf)>>>,
    /// WSL connections shared by all callers of this spawner.
    pub(crate) distributions: Arc<crate::wsl::Registry>,
}

impl Spawner {
    /// Starts the spawner thread with `runtime` entered on it. Fails when the thread cannot be
    /// made.
    pub fn new(runtime: Handle) -> io::Result<Self> {
        let (jobs, mut receiver) = mpsc::channel::<Job>(JOB_CAPACITY);
        thread::Builder::new()
            .name("spawner".to_owned())
            .spawn(move || {
                let _runtime = runtime.enter();
                let mut checks = FuturesUnordered::new();
                loop {
                    // Ordinary jobs stay in channel order. Only withdrawn or pending
                    // checks can yield their turn while another process starts.
                    let job = if checks.is_empty() {
                        receiver.blocking_recv()
                    } else {
                        runtime.block_on(async {
                            tokio::select! {
                                biased;
                                start = checks.next() => start.map(Job::Ready),
                                next = receiver.recv(), if checks.len() < JOB_CAPACITY => next,
                            }
                        })
                    };
                    match job {
                        Some(Job::Ready(start)) => start(),
                        Some(Job::Check(check)) => checks.push(check),
                        None => break,
                    }
                }
            })?;
        Ok(Self {
            jobs,
            sandbox_programs: Arc::default(),
            distributions: Arc::default(),
        })
    }

    /// Runs `job` on the spawner thread and answers what it returned. Fails when the thread has
    /// ended.
    pub async fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> io::Result<T> {
        let (answer, answered) = oneshot::channel();
        let job = Job::Ready(Box::new(move || {
            if answer.send(job()).is_err() {
                tracing::debug!("a spawner job's caller stopped waiting for its answer");
            }
        }));
        self.enqueue(job, answered).await
    }

    /// Starts verification only after the queue wait. A failed check, a withdrawn
    /// caller during verification or a closed spawner prevents the job from running.
    pub async fn run_checked<T: Send + 'static>(
        &self,
        verify: Option<BoxFuture<'static, io::Result<()>>>,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> io::Result<T> {
        let Some(verify) = verify else {
            return self.run(job).await;
        };
        let (mut answer, answered) = oneshot::channel();
        let job = Job::Check(Box::pin(async move {
            let permission = tokio::select! {
                biased;
                () = answer.closed() => Err(io::ErrorKind::Interrupted.into()),
                result = verify => result,
            };
            Box::new(move || {
                if !answer.is_closed() && answer.send(permission.map(|()| job())).is_err() {
                    tracing::debug!("a spawner job's caller stopped waiting for its answer");
                }
            }) as Start
        }));
        self.enqueue(job, answered).await?
    }

    async fn enqueue<T>(&self, job: Job, answered: oneshot::Receiver<T>) -> io::Result<T> {
        self.jobs
            .send(job)
            .await
            .map_err(|_closed| spawner_ended())?;
        answered.await.map_err(|_dropped| spawner_ended())
    }
}

fn spawner_ended() -> io::Error {
    io::Error::other("the spawner thread has ended")
}
