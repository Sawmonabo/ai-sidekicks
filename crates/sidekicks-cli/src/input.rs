//! Terminal input can outlive a prompt when a browser answers first or the person presses Ctrl-C.

use std::io::{self, StdinLock};
use std::thread;

use anyhow::Context as _;
use tokio::sync::oneshot;

/// Reads one answer on a separate thread so runtime shutdown never waits for the keyboard.
/// Fails if the reader cannot start, stops early or fails to read.
pub(crate) async fn read_stdin<T: Send + 'static>(
    read: impl FnOnce(StdinLock<'static>) -> io::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let (sender, answer) = oneshot::channel();
    thread::Builder::new()
        .name("terminal input".to_owned())
        .spawn(move || sender.send(read(io::stdin().lock())))?;
    Ok(answer
        .await
        .context("the terminal reader stopped before answering")??)
}
