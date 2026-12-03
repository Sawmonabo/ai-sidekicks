//! The lifetime of a command channel's follower and the folder it watches.

use std::io::{self, ErrorKind};
use std::sync::Arc;

use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use super::CommandChannel;

/// Owns a running channel follower and closes its folder once the watch has stopped.
pub(crate) struct CommandChannelFollower {
    channel: Arc<CommandChannel>,
    shutdown: Mutex<Shutdown>,
}

struct Shutdown {
    follower: Option<JoinHandle<()>>,
    is_closed: bool,
}

impl CommandChannelFollower {
    /// Takes ownership of the channel's folder shutdown and its follower, if one has started.
    pub(crate) fn new(channel: Arc<CommandChannel>, follower: Option<JoinHandle<()>>) -> Self {
        Self {
            channel,
            shutdown: Mutex::new(Shutdown {
                follower,
                is_closed: false,
            }),
        }
    }

    /// Stops the follower and waits for it to release the directory before removing the channel.
    /// Concurrent closes wait for the same shutdown. Returns unexpected join or removal errors.
    pub(crate) async fn close_channel(&self) -> io::Result<()> {
        let mut shutdown = self.shutdown.lock().await;
        if shutdown.is_closed {
            return Ok(());
        }
        let joined = if let Some(follower) = shutdown.follower.as_mut() {
            follower.abort();
            match follower.await {
                Err(error) if !error.is_cancelled() => Err(io::Error::other(error)),
                Ok(()) | Err(_) => Ok(()),
            }
        } else {
            Ok(())
        };
        shutdown.follower = None;
        let removed = self.channel.close().await;
        shutdown.is_closed = removed.is_ok()
            || removed
                .as_ref()
                .is_err_and(|error| error.kind() == ErrorKind::NotFound);
        match (joined, removed) {
            (Err(follower), Err(folder)) => Err(io::Error::other(format!(
                "the command channel follower failed ({follower}) and its folder could not be \
                 removed ({folder})"
            ))),
            (joined, removed) => joined.and(removed),
        }
    }
}

impl Drop for CommandChannelFollower {
    fn drop(&mut self) {
        if let Some(follower) = self.shutdown.get_mut().follower.take() {
            follower.abort();
        }
    }
}
