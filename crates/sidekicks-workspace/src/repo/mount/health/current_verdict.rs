//! A mount root's health as the re-probe knows it now for one session on the mount, which a send
//! to that session reads: the mount's last pass, else what the session last heard, else `healthy`,
//! as the re-probe itself assumes. A verdict that is not `healthy` is probed once more first, so a
//! folder that came back since the last pass is never refused on the old verdict; the send waits
//! for that pass at most the bounded read's ceiling, and the pass runs on past it.

use std::error::Error;
use std::pin::Pin;
use std::sync::Arc;

use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::bounded_wait::wait_within;
use sidekicks_std::file::bounded_read::FILE_READ_CEILING;
use sidekicks_store::database::connection::read_pool::ReadLength;

pub(crate) use super::verdict::RootVerdict;
use super::verdict::{MountVerdict, read_logged_verdicts};
use super::{MountHealthReadError, RepoMountHealthReprobe};

impl RepoMountHealthReprobe {
    /// The root health of `repo_mount_id` as `session_id` reads it now: the mount's last pass's,
    /// else the verdict the session last heard, read from its log where the re-probe keeps none,
    /// `healthy` where nothing was said. A verdict that is not `healthy` is read again after one
    /// pass of the mount, or after the pass already running, waited for at most
    /// `FILE_READ_CEILING`; a pass still running then goes on in the background, and a probe that
    /// runs out of time leaves the kept verdict. Fails where the session's log cannot be read.
    pub(crate) async fn current_root_verdict(
        self: &Arc<Self>,
        repo_mount_id: RepoMountId,
        session_id: SessionId,
    ) -> Result<RootVerdict, MountHealthReadError> {
        let kept = self.kept_root_verdict(repo_mount_id, session_id).await?;
        if kept == RootVerdict::Healthy {
            return Ok(kept);
        }
        // Its own task, so a send that stops waiting leaves the pass to finish; the stop ends it.
        let reprobe = Arc::clone(self);
        let mut pass = tokio::spawn(async move {
            // A pass that could not tell a session, or read its rows, still leaves the verdict it
            // read or the one before it, which the send goes by; the failure is the service log's.
            if let Err(failure) = reprobe.reprobe_mount(repo_mount_id).await {
                tracing::warn!(
                    error = &*failure as &(dyn Error + 'static),
                    %repo_mount_id,
                    "a send's re-probe of its mount did not finish"
                );
            }
        });
        if let Some(Err(ended)) =
            wait_within(Pin::new(&mut pass), FILE_READ_CEILING, Some(&self.stop)).await
        {
            tracing::warn!(
                error = &ended as &(dyn Error + 'static),
                %repo_mount_id,
                "a send's re-probe of its mount ended before it finished"
            );
        }
        self.kept_root_verdict(repo_mount_id, session_id).await
    }

    // The verdict the re-probe keeps for the mount, else the one the session heard, read from its
    // log where none is kept.
    async fn kept_root_verdict(
        &self,
        repo_mount_id: RepoMountId,
        session_id: SessionId,
    ) -> Result<RootVerdict, MountHealthReadError> {
        let kept = self.lock_mounts().get(&repo_mount_id).and_then(|memory| {
            memory
                .health
                .as_ref()
                .map(RootVerdict::of)
                .or_else(|| memory.heard.get(&session_id).map(MountVerdict::root))
        });
        if let Some(root) = kept {
            return Ok(root);
        }
        let logged = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_logged_verdicts(connection, repo_mount_id, &[session_id])
            })
            .await?;
        Ok(logged
            .first()
            .map_or(RootVerdict::Healthy, |(_, heard)| heard.root()))
    }
}
