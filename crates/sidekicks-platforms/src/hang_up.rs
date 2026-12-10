//! The wait for this process's hang-up: SIGHUP on macOS and Linux, through tokio's signal driver.
//! Windows sends a process no hang-up, so there the wait never ends.

use std::io;

/// This process's hang-up, listened for from [`listen_for_hang_up`] until the listener drops.
#[derive(Debug)]
pub struct HangUpListener {
    #[cfg(unix)]
    signal: tokio::signal::unix::Signal,
}

impl HangUpListener {
    /// Waits for the next hang-up; on a system that sends none, never answers.
    pub async fn recv(&mut self) {
        #[cfg(unix)]
        if self.signal.recv().await.is_some() {
            return;
        }
        std::future::pending::<()>().await;
    }
}

/// Starts listening for this process's hang-up, from inside a tokio runtime, so a hang-up no
/// longer ends the process by itself. Fails when the handler cannot be installed.
pub fn listen_for_hang_up() -> io::Result<HangUpListener> {
    Ok(HangUpListener {
        #[cfg(unix)]
        signal: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?,
    })
}
