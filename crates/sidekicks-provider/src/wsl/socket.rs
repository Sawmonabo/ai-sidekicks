//! Dial a service socket on the disk where the provider publishes its alias.

use std::io;
use std::path::Path;

use sidekicks_platforms::wsl::WslStream;
use sidekicks_platforms::{connect_unix_domain_socket, found_no_listener};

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
        Err(error) if found_no_listener(&error) => false,
        Err(error) => return Err(error),
    };
    if held.is_some() && !listening && sidekicks_platforms::read_socket_link(socket)?.is_some() {
        sidekicks_platforms::remove_socket_link(socket)?;
    }
    stream.reply(&listening).await?;
    if held.is_some() {
        super::wait_for_end(&mut stream).await?;
    }
    Ok(())
}
