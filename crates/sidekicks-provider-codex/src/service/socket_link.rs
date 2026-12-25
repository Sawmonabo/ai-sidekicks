//! The home's control socket link, which a terminal's plain `codex` connects through: cleared at
//! a start when it blocks a plain `codex`, pointed at a second service's real socket in a planned
//! restart, at that service's again when it comes back from a crash, and at a former daemon's
//! running service when the service holding it is gone, and never left pointing at a stopped
//! service. Codex binds each service's real socket elsewhere and makes the path it was given a link
//! to it; it removes only its own link and only while that link names its own socket, so once the
//! daemon moves the link, the link is the daemon's to keep right. On Windows the path is the
//! socket itself and there is no link.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_platforms::{
    ProcessRecord, read_socket_link, remove_socket_link, replace_socket_link,
    unix_domain_listener_process,
};
pub(crate) use sidekicks_provider::start_lock::is_listening;
use sidekicks_provider::start_lock::{ServiceSocketEntry, check_and_clear_socket};
use tokio_util::sync::CancellationToken;

use crate::lifecycle::CODEX_SERVICE_STARTUP_TIMEOUT;
use crate::service::registry::home_socket_path;
use crate::service::start_lock::{CodexStartLock, take_codex_start_lock};

/// A proposed handoff under Codex's lock. Kept separate from the move so a registry can
/// verify its current service and publish the replacement together with the move.
pub(super) struct SocketLinkMove {
    _held: CodexStartLock,
    home: PathBuf,
    socket: PathBuf,
    source: ServiceSocketEntry,
    destination: ServiceSocketEntry,
}

impl SocketLinkMove {
    /// Checks both names again immediately before the rename. Blocking.
    pub(super) fn apply(self, cancel: &CancellationToken) -> io::Result<()> {
        self.destination.require_unchanged(&self.socket)?;
        self.source.require_unchanged(&self.home)?;
        if cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if self.source.target() != Some(self.socket.as_path()) {
            replace_socket_link(&self.home, &self.socket)?;
        }
        Ok(())
    }
}

/// The socket a link names, or none for an absent link.
pub(crate) async fn link_target(home_link: &Path) -> io::Result<Option<PathBuf>> {
    let path = home_link.to_owned();
    tokio::task::spawn_blocking(move || read_socket_link(&path))
        .await
        .map_err(io::Error::other)?
}

// A dead process is no listener. Other inspection errors cannot establish vacancy.
async fn listener(socket: &Path) -> io::Result<Option<ProcessRecord>> {
    let Some(peer) = unix_domain_listener_process(socket).await? else {
        return Ok(None);
    };
    tokio::task::spawn_blocking(move || peer.record())
        .await
        .map_err(io::Error::other)?
}

/// Moves a link only onto the expected live service, never off another live service except
/// one of the specific processes being replaced or drained. The start lock travels to the
/// filesystem operation so cancellation cannot release it early.
pub(crate) async fn restore_socket_link(
    held: &CodexStartLock,
    home_link: &Path,
    real_socket: &Path,
    target: &ProcessRecord,
    replaced: &[ProcessRecord],
) -> io::Result<bool> {
    let Some(change) = prepare_socket_link(held, home_link, real_socket, target, replaced).await?
    else {
        return Ok(false);
    };
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    tokio::task::spawn_blocking(move || change.apply(&cancel)).await??;
    Ok(true)
}

/// Verifies both listeners before committing a link move. Returns no move when an
/// independent service owns the advertised address.
pub(super) async fn prepare_socket_link(
    held: &CodexStartLock,
    home_link: &Path,
    real_socket: &Path,
    target: &ProcessRecord,
    replaced: &[ProcessRecord],
) -> io::Result<Option<SocketLinkMove>> {
    let source = ServiceSocketEntry::read(home_link).await?;
    let destination = ServiceSocketEntry::read(real_socket).await?;
    if destination.target().is_some() || destination.is_absent() {
        return Err(io::Error::other("the provider's real socket changed"));
    }
    if !source.is_absent() && source.target().is_none() {
        return Ok(None);
    }
    if source.target() != Some(real_socket)
        && let Some(process) = listener(home_link).await?
        && !replaced.contains(&process)
    {
        return Ok(None);
    }
    if listener(real_socket).await?.as_ref() != Some(target) {
        return Err(io::Error::other("the service on the target socket changed"));
    }
    Ok(Some(SocketLinkMove {
        _held: Arc::clone(held),
        home: home_link.to_owned(),
        socket: real_socket.to_owned(),
        source,
        destination,
    }))
}

/// Clears the link of an ended service only while it still names its vacant socket.
pub(crate) async fn clear_ended_socket_link(home: &Path, socket: &Path) -> io::Result<()> {
    if link_target(home).await?.as_deref() != Some(socket) {
        return Ok(());
    }
    let folder = home
        .parent()
        .and_then(Path::parent)
        .filter(|folder| home_socket_path(folder) == home)
        .ok_or(io::ErrorKind::InvalidInput)?;
    let held = take_codex_start_lock(folder, CODEX_SERVICE_STARTUP_TIMEOUT).await?;
    check_and_clear_socket(home, &held, Some(socket)).await?;
    Ok(())
}

/// Frees the home socket while a service is draining on a separate socket. A listener that
/// took its place keeps the link.
pub(crate) async fn clear_draining_socket_link(
    held: &CodexStartLock,
    home: &Path,
    socket: &Path,
    draining: &ProcessRecord,
) -> io::Result<()> {
    let source = ServiceSocketEntry::read(home).await?;
    if source.target() != Some(socket)
        || listener(home)
            .await?
            .is_some_and(|process| process != *draining)
    {
        return Ok(());
    }
    let home = home.to_owned();
    let hold = Arc::clone(held);
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        let _hold = hold;
        source.require_unchanged(&home)?;
        if cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        remove_socket_link(&home)?;
        Ok(())
    })
    .await
    .map_err(io::Error::other)?
}

#[cfg(test)]
mod tests {
    use sidekicks_platforms::{
        CAN_BIND_A_SOCKET_LISTENER, CAN_LINK_A_SOCKET, ProcessRecord, bind_socket_listener,
        pin_running_process, read_socket_link, replace_socket_link, short_socket_folder,
    };

    use super::restore_socket_link;
    use crate::lifecycle::CODEX_SERVICE_STARTUP_TIMEOUT;
    use crate::service::start_lock::take_codex_start_lock;

    // Fails when the link is moved off a live listener of another identity, which takes a later
    // Codex's socket from it, as a compare by process id alone does; when the identity check is
    // dropped, which leaves the link on the listener of a service found ended; or when a link
    // whose listener is gone is left.
    #[tokio::test]
    async fn the_link_moves_only_off_an_ended_service_or_a_socket_no_one_listens_on() {
        if !CAN_LINK_A_SOCKET || !CAN_BIND_A_SOCKET_LISTENER {
            return;
        }
        let folder = short_socket_folder().expect("a scratch folder");
        let home_link = folder.path().join("home.sock");
        let held_socket = folder.path().join("held.sock");
        let real_socket = folder.path().join("real.sock");
        let lock = take_codex_start_lock(folder.path(), CODEX_SERVICE_STARTUP_TIMEOUT)
            .await
            .expect("the start lock is held");
        let _target = bind_socket_listener(&real_socket).expect("the replacement binds");
        let listener = bind_socket_listener(&held_socket).expect("the listener binds");
        replace_socket_link(&home_link, &held_socket).expect("the link names the held socket");
        let own = pin_running_process(std::process::id())
            .expect("this process reads")
            .expect("this process runs")
            .record()
            .expect("this process's record reads")
            .expect("this process has a record");
        // The same id under another start: another process, which a compare by id alone takes.
        let other: ProcessRecord = serde_json::from_value(serde_json::json!({
            "id": own.id(),
            "start": own.start().wrapping_add(1),
            "boot": "another boot",
        }))
        .expect("another record reads");

        let kept = restore_socket_link(&lock, &home_link, &real_socket, &own, &[other])
            .await
            .expect("a held link reads");
        let kept_target = read_socket_link(&home_link).expect("the link reads");
        let moved_off_ended = restore_socket_link(
            &lock,
            &home_link,
            &real_socket,
            &own,
            std::slice::from_ref(&own),
        )
        .await
        .expect("a link held by an ended service reads");
        let moved_off_ended_target = read_socket_link(&home_link).expect("the link reads");
        replace_socket_link(&home_link, &held_socket).expect("the link names the held socket");
        drop(listener);
        let moved_off_nothing = restore_socket_link(&lock, &home_link, &real_socket, &own, &[])
            .await
            .expect("a link no one listens on reads");
        let moved_off_nothing_target = read_socket_link(&home_link).expect("the link reads");

        assert!(!kept, "the link was moved off a live listener");
        assert_eq!(kept_target, Some(held_socket.clone()));
        assert!(moved_off_ended, "the link was left on an ended service");
        assert_eq!(moved_off_ended_target, Some(real_socket.clone()));
        assert!(
            moved_off_nothing,
            "the link was left on a socket no one listens on"
        );
        assert_eq!(moved_off_nothing_target, Some(real_socket));
    }
}
