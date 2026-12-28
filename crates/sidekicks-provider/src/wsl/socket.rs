//! Dial a service socket on the disk where the provider publishes its alias.

use std::io;
use std::path::Path;

use sidekicks_platforms::Spawner;
use sidekicks_platforms::wsl::{self, WslStream};

use super::home::HeldLaunchFolders;
use crate::start_lock::{is_listening, take_start_lock};

/// Holds the guest's own lock across launch. A bare check never changes anything on disk.
pub(super) async fn inspect(
    spawner: &Spawner,
    socket: &Path,
    lock: Option<(std::path::PathBuf, std::time::Duration)>,
    mut stream: WslStream,
    folders: HeldLaunchFolders,
) -> io::Result<()> {
    let inspect = async {
        let Some((path, bound)) = lock else {
            return Ok::<_, io::Error>((is_listening(socket).await?, None));
        };
        tokio::time::timeout(bound, async {
            let held = take_start_lock(&path, bound).await?;
            let listening = is_listening(socket).await?;
            Ok((listening, Some(held)))
        })
        .await?
    };
    let (listening, held) = tokio::select! {
        biased;
        ended = super::wait_for_end(&mut stream) => return ended,
        checked = inspect => checked?,
    };
    stream.reply(&listening).await?;
    if !listening && let Some(held) = held {
        // Local terminal clients can keep the child busy after the host's last dial closes.
        let _serving = wsl::hold_guest_request();
        // Only this stream can use the socket reservation to launch the child.
        return super::process::serve(
            spawner,
            stream,
            Some(folders),
            Some((socket.to_owned(), held)),
            None,
            false,
        )
        .await;
    }
    Ok(())
}
