//! The daemon's record of the provider processes it starts as its own children, which the next
//! start's sweep ends when a daemon dies without reaping them, and the start of a child recorded
//! in it: the intent made durable before the start with the nonce in the child's environment, the
//! child once it runs, and its end once its reap sees it. A lasting service, which outlives the
//! daemon by design, keeps its own record and never starts through it.

use std::error::Error;
use std::io;
use std::sync::Arc;

use futures::future::BoxFuture;
use process_wrap::tokio::ChildWrapper;
use secrecy::{ExposeSecret as _, SecretString};
use sidekicks_platforms::{SecretPipe, Spawner, end_processes, wrap_leading_child_command};
use tokio::process::Command;

pub mod nonce_search;

/// The environment variable that carries a recorded child's nonce, by which the sweep recognizes
/// the child and every process it started.
pub const SPAWN_NONCE_ENVIRONMENT_NAME: &str = "SIDEKICKS_SPAWN_NONCE";

/// The daemon's durable record of its own children. The daemon's start opens it, sweeping what a
/// former run left, before any driver is built, and hands it to every driver at build.
pub trait DaemonChildRecords: Send + Sync {
    /// Durably records that a child is about to start, and answers the nonce its environment
    /// carries under [`SPAWN_NONCE_ENVIRONMENT_NAME`]. Fails when the nonce cannot be drawn or the
    /// record written, and then the child must not start.
    fn prepare_spawn(&self) -> BoxFuture<'_, Result<String, Box<dyn Error + Send + Sync>>>;

    /// Records the started child `process_id` under `nonce`. Fails when it cannot be recorded, and
    /// the caller then ends the child, so no child runs unrecorded.
    fn complete_spawn<'call>(
        &'call self,
        nonce: &'call str,
        process_id: u32,
    ) -> BoxFuture<'call, Result<(), Box<dyn Error + Send + Sync>>>;

    /// Forgets the child recorded under `nonce` once it has ended. A failed write is logged, and
    /// the next start's sweep finds the child gone.
    fn retire<'call>(&'call self, nonce: &'call str) -> BoxFuture<'call, ()>;
}

/// A child of the daemon started through [`spawn_recorded_child`]: the child, leading a process
/// group of its own, and its entry in the records, which its reap retires.
pub struct RecordedChild {
    /// The child.
    pub child: Box<dyn ChildWrapper>,
    /// Its entry in the daemon's child records.
    pub record: ChildRecord,
}

/// One child's entry in the daemon's child records.
pub struct ChildRecord {
    records: Arc<dyn DaemonChildRecords>,
    nonce: String,
}

/// A secret a child is handed on a pipe it inherits, which no variable and no argument carries.
pub struct ChildSecret {
    /// The system's pipe the secret is handed on.
    pub pipe: SecretPipe,
    /// The variable naming the pipe's descriptor in the child's environment.
    pub variable: &'static str,
    /// The secret.
    pub secret: SecretString,
}

/// Child records that record nothing, for the tests whose drivers start no child a sweep follows.
#[cfg(any(test, feature = "test-support"))]
pub struct UnrecordedChildren;

/// Starts `command` on `spawner`'s thread as a child of the daemon leading a process group of its
/// own, so the sweep's kill and its end of survivors reach what the child started, while the
/// daemon's own stop reaches the child alone, with `secret` handed on its pipe where given;
/// recorded in `records` across the start. The final `prepare` sees the nonce and may reject
/// the launch before spawn. Fails with the record's error, the pipe's, the spawn's
/// or the spawner's; a child that could not be recorded is killed and reaped first.
pub async fn spawn_recorded_child(
    spawner: &Spawner,
    records: &Arc<dyn DaemonChildRecords>,
    mut command: Command,
    secret: Option<ChildSecret>,
    prepare: impl FnOnce(&mut Command, &str) -> io::Result<()> + Send,
) -> io::Result<RecordedChild> {
    let nonce = records.prepare_spawn().await.map_err(io::Error::other)?;
    let record = ChildRecord {
        records: Arc::clone(records),
        nonce,
    };
    // Set last, so no variable the command already carries replaces it.
    command.env(SPAWN_NONCE_ENVIRONMENT_NAME, &record.nonce);
    if let Err(error) = prepare(&mut command, &record.nonce) {
        record.retire().await;
        return Err(error);
    }
    let daemon_pid = std::process::id();
    let spawned = spawner
        .run(move || {
            let spawn = |command| wrap_leading_child_command(command, daemon_pid).spawn();
            match secret {
                // The one place the secret is read out, on the thread that starts its child.
                Some(secret) => secret.pipe.spawn_with_secret(
                    command,
                    secret.variable,
                    secret.secret.expose_secret().as_bytes(),
                    spawn,
                ),
                None => spawn(command),
            }
        })
        .await
        .and_then(|spawned| spawned);
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            record.retire().await;
            return Err(error);
        }
    };
    let recorded = match child.id() {
        Some(process_id) => records
            .complete_spawn(&record.nonce, process_id)
            .await
            .map_err(io::Error::other),
        None => Err(io::Error::other("the child started with no process id")),
    };
    match recorded {
        Ok(()) => Ok(RecordedChild { child, record }),
        Err(error) => {
            end_unrecorded_child(&mut *child, record).await;
            Err(error)
        }
    }
}

impl ChildRecord {
    /// Ends jobs that left the launcher's process tree. Wait for this before retiring a
    /// protected terminal so a failed sweep still leaves its record for recovery.
    pub(crate) async fn end_detached_jobs(&self) -> io::Result<()> {
        // Check once more after the kills for a child forked during the first pass.
        for _ in 0..2 {
            let ids = nonce_search::carriers(self.nonce.clone()).await?;
            if ids.is_empty() {
                return Ok(());
            }
            let nonce = self.nonce.clone();
            end_processes(ids, move |id| nonce_search::pin_carrier(id, &nonce)).await?;
        }
        if nonce_search::is_carried(self.nonce.clone()).await? {
            return Err(io::Error::other(
                "a protected terminal left a running process",
            ));
        }
        Ok(())
    }

    /// Forgets the child, once its reap saw it end.
    pub async fn retire(self) {
        self.records.retire(&self.nonce).await;
    }
}

// Kills a child that could not be recorded, reaps it and forgets its intent; one whose kill or
// reap fails keeps its intent for the next start's sweep.
async fn end_unrecorded_child(child: &mut dyn ChildWrapper, record: ChildRecord) {
    let ended = match child.start_kill() {
        Ok(()) => child.wait().await.map(drop),
        Err(error) => Err(error),
    };
    match ended {
        Ok(()) => record.retire().await,
        Err(error) => tracing::warn!(
            error = &error as &(dyn Error + 'static),
            "a child that could not be recorded could not be killed and reaped, so its intent \
             stays for the next start's sweep"
        ),
    }
}

#[cfg(any(test, feature = "test-support"))]
impl DaemonChildRecords for UnrecordedChildren {
    fn prepare_spawn(&self) -> BoxFuture<'_, Result<String, Box<dyn Error + Send + Sync>>> {
        Box::pin(async { Ok("unrecorded".to_owned()) })
    }

    fn complete_spawn<'call>(
        &'call self,
        _nonce: &'call str,
        _process_id: u32,
    ) -> BoxFuture<'call, Result<(), Box<dyn Error + Send + Sync>>> {
        Box::pin(async { Ok(()) })
    }

    fn retire<'call>(&'call self, _nonce: &'call str) -> BoxFuture<'call, ()> {
        Box::pin(async {})
    }
}
