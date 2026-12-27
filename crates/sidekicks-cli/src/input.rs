//! Terminal input can outlive a prompt when a browser answers first or the person presses Ctrl-C.

use std::io::{self, BufRead as _, Read as _, StdinLock};
use std::thread;

use anyhow::Context as _;
use tokio::sync::oneshot;

/// Read one bounded answer. Allow room for CRLF so a longer answer still
/// exceeds the caller's limit when the line ends beyond the read.
pub(crate) async fn read_line(max_bytes: u64) -> anyhow::Result<Option<String>> {
    read_stdin(move |input| input.take(max_bytes + 2).lines().next().transpose()).await
}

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
