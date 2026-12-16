//! Dial a service socket on the disk where the provider publishes its alias.

use notify::{RecursiveMode, Watcher as _};
use sidekicks_platforms::wsl::WslStream;
use sidekicks_platforms::{
    UnixDomainStream, connect_unix_domain_socket, create_private_folder, found_no_listener,
};
use std::io;
use std::path::Path;
use tokio::io::AsyncReadExt as _;
use tokio::sync::watch;

/// Watches the socket and its alias before dialing so the first listen cannot be missed.
pub(super) async fn dial_when_listening(
    socket: &Path,
    stream: &mut WslStream,
) -> io::Result<UnixDomainStream> {
    let folder = socket
        .parent()
        .ok_or(io::ErrorKind::InvalidInput)?
        .to_owned();
    let (changes, mut changed) = watch::channel(Ok(()));
    let mut watcher = tokio::task::spawn_blocking(move || {
        create_private_folder(&folder)?;
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                changes.send_modify(|change| {
                    if let Err(error) = event {
                        *change = Err(error.to_string());
                    }
                });
            })
            .map_err(io::Error::other)?;
        watcher
            .watch(&folder, RecursiveMode::NonRecursive)
            .map_err(io::Error::other)?;
        Ok::<_, io::Error>(watcher)
    })
    .await??;
    let mut target: Option<std::path::PathBuf> = None;
    loop {
        if let Err(error) = &*changed.borrow_and_update() {
            return Err(io::Error::other(error.clone()));
        }
        let path = match tokio::fs::read_link(socket).await {
            Ok(alias) => socket
                .parent()
                .expect("socket folder was watched")
                .join(alias),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::NotFound
                ) =>
            {
                socket.to_owned()
            }
            Err(error) => return Err(error),
        };
        if path != socket && target.as_deref() != path.parent() {
            if let Some(folder) = target.take() {
                watcher.unwatch(&folder).map_err(io::Error::other)?;
            }
            let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
            watcher
                .watch(folder, RecursiveMode::NonRecursive)
                .map_err(io::Error::other)?;
            target = Some(folder.to_owned());
        }
        match connect_unix_domain_socket(&path).await {
            Ok(connection) => return Ok(connection),
            Err(error) if found_no_listener(&error) || error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        tokio::select! {
            result = changed.changed() => result.map_err(io::Error::other)?,
            _ = stream.read_u8() => return Err(io::ErrorKind::ConnectionAborted.into()),
        }
    }
}

/// Holds the guest's own lock across launch. A bare check never changes anything on disk.
pub(super) async fn inspect(
    socket: &Path,
    lock: Option<(std::path::PathBuf, std::time::Duration)>,
    mut stream: WslStream,
) -> io::Result<()> {
    let held = if let Some((path, deadline)) = lock {
        Some(crate::start_lock::take_start_lock(&path, deadline).await?)
    } else {
        None
    };
    let listening = match connect_unix_domain_socket(socket).await {
        Ok(_) => true,
        Err(error) if found_no_listener(&error) || error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    if held.is_some() && !listening && sidekicks_platforms::read_socket_link(socket)?.is_some() {
        sidekicks_platforms::remove_socket_link(socket)?;
    }
    stream.reply(&listening).await?;
    if held.is_some() {
        let mut end = [0];
        stream.read(&mut end).await?;
    }
    Ok(())
}
