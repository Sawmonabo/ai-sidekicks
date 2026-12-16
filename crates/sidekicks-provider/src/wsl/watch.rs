//! One command watch in an attached distribution. Closing the stream releases its file watches.

use super::{Request, user_home};
use crate::driver::ProviderDescriptor;
use crate::installation::CommandWatch;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_platforms::Spawner;
use sidekicks_platforms::wsl::{self, WslStream};
use std::io;
use std::path::PathBuf;
use tokio::io::AsyncReadExt as _;

/// Waits for one guest command change without starting the distribution or keeping it alive.
pub async fn wait_for_change(
    spawner: &Spawner,
    place: &WslPlace,
    provider: ProviderId,
    command: Option<String>,
    target: Option<PathBuf>,
) -> io::Result<()> {
    let request = Request::Watch {
        provider,
        command,
        target,
    };
    let mut stream = wsl::observe(spawner, place, &request)
        .await?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "The distribution stopped."))?;
    stream.read_reply().await
}

pub(super) async fn observe(
    spawner: &Spawner,
    mut stream: WslStream,
    descriptor: &'static ProviderDescriptor,
    command: Option<String>,
    target: Option<PathBuf>,
) -> io::Result<()> {
    let environment = wsl::guest_environment(spawner)?.snapshot();
    let mut watch = CommandWatch::start(
        descriptor,
        user_home(&environment)?,
        &environment,
        command,
        target,
    )
    .await?;
    tokio::select! {
        change=watch.changed()=>{change?;stream.reply(&()).await},
        closed=stream.read_u8()=>closed.map(|_|()),
    }
}
