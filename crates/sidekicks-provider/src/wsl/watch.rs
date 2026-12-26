//! One command watch in an attached distribution. Closing the stream releases its file watches.

use std::io;
use std::path::PathBuf;

use futures::future::BoxFuture;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_platforms::Spawner;
use sidekicks_platforms::wsl::{self, WslStream};
use tokio::io::AsyncReadExt as _;

use super::{Request, user_home};
use crate::driver::ProviderDescriptor;
use crate::installation::CommandWatch;

/// Arms one watch without starting the distribution or keeping it alive. The returned
/// future owns the stream and completes on the first file or login change.
pub async fn watch_command(
    spawner: &Spawner,
    place: &WslPlace,
    provider: ProviderId,
    command: Option<String>,
    watch_paths: Vec<PathBuf>,
) -> io::Result<BoxFuture<'static, io::Result<()>>> {
    let request = Request::Watch {
        provider,
        command,
        watch_paths,
    };
    let mut stream = wsl::observe(spawner, place, &request)
        .await?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "The distribution stopped."))?;
    tokio::time::timeout(wsl::CALL_DEADLINE, stream.read_reply::<()>())
        .await
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))??;
    Ok(Box::pin(async move { stream.read_reply().await }))
}

pub(super) async fn observe(
    spawner: &Spawner,
    mut stream: WslStream,
    descriptor: &'static ProviderDescriptor,
    command: Option<String>,
    watch_paths: Vec<PathBuf>,
) -> io::Result<()> {
    let mut login = wsl::guest_environment(spawner)?.clone();
    let environment = login.snapshot_and_mark();
    let mut watch = CommandWatch::start(
        descriptor,
        user_home(&environment)?,
        &environment,
        command,
        watch_paths,
    )
    .await?;
    // The caller compares against the last reading only after both watches are armed.
    stream.reply(&()).await?;
    tokio::select! {
        change = watch.changed() => change?,
        true = login.changed() => (),
        closed = stream.read_u8() => return closed.map(|_| ()),
    }
    stream.reply(&()).await
}
