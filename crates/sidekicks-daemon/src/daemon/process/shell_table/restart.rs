//! Handoff between an explicitly requested restart and the next service.
//! The gateway admits no callers during either side of the handoff.

use std::io::{self, BufWriter};
use std::sync::Arc;
use std::time::Duration;

use sidekicks_platforms::{DaemonRunFolder, RunFile};
use sidekicks_shell::table::ShellTable;
use tokio::io::BufReader;
use tokio::time::{Instant, timeout_at};

/// Attach the gateway's table to the drain and reclaim each idle tab before a
/// first list or automatic open. A bad history cannot prevent service startup.
pub(in crate::daemon::process) async fn attach(
    drain: &mut Option<Arc<ShellTable>>,
    shells: Arc<ShellTable>,
    run: &DaemonRunFolder,
) -> Arc<ShellTable> {
    let run = run.clone();
    let restore = async {
        let saved = tokio::task::spawn_blocking(move || run.take_terminal_history()).await??;
        if let Some(file) = saved {
            let file = tokio::fs::File::from_std(file);
            shells.restore_tabs(BufReader::new(file)).await?;
        }
        io::Result::Ok(())
    };
    if let Err(error) = restore.await {
        // Do not log rejected record contents, paths or shell text.
        tracing::warn!(kind = ?error.kind(), "terminal history could not be restored");
    }
    *drain = Some(Arc::clone(&shells));
    shells
}

/// Leave at least half the remaining stop bound for the PTY drain and later
/// steps. A delayed blocking writer also checks the deadline before rename.
pub(in crate::daemon::process) async fn save(
    shells: Arc<ShellTable>,
    run: &DaemonRunFolder,
    remaining: Duration,
) -> io::Result<()> {
    let deadline = Instant::now() + remaining / 2;
    let save = async {
        let reading = shells.prepare_restart().await;
        if reading.blocker_count() > 0 {
            tracing::info!(
                count = reading.blocker_count(),
                "terminals without an idle prompt will not restart"
            );
        }
        if !reading.has_tabs() {
            return Ok(());
        }
        let run = run.clone();
        tokio::task::spawn_blocking(move || {
            let publication = RunFile::TerminalHistory
                .write_while(
                    &run,
                    |file| reading.write(BufWriter::new(file)),
                    || {
                        if Instant::now() >= deadline {
                            return Err(io::ErrorKind::TimedOut.into());
                        }
                        if !reading.is_current() {
                            return Err(io::ErrorKind::Interrupted.into());
                        }
                        Ok(true)
                    },
                )
                .map_err(io::Error::other)?;
            if let Some(publication) = publication {
                publication.finish(&run)?;
            }
            Ok(())
        })
        .await?
    };
    timeout_at(deadline, save)
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
}
