//! Match this account's listening TCP sockets to the processes holding their descriptors.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io;

use nix::unistd::getuid;
use procfs_core::net::{TcpNetEntries, TcpState};
use procfs_core::{ExplicitSystemInfo, FromReadSI as _};

use super::is_gone;
use crate::{ListeningSocket, list_user_process_ids};

/// Reads both protocol families and joins socket inodes to this user's open descriptors.
/// Skips processes that exit or hide their files during the read.
pub fn read_listening_sockets() -> io::Result<Vec<ListeningSocket>> {
    listeners_for(None)
}

/// Recheck just the selected listener's process before carrying a guest connection.
pub(crate) fn listeners_for(process: Option<u32>) -> io::Result<Vec<ListeningSocket>> {
    let mut listeners = HashMap::new();
    let user = getuid().as_raw();
    // TCP tables require only the byte order of the machine that wrote them.
    let system = ExplicitSystemInfo {
        is_little_endian: cfg!(target_endian = "little"),
        ticks_per_second: 0,
        boot_time_secs: 0,
        page_size: 0,
    };
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let file = match File::open(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound && path.ends_with('6') => {
                continue;
            }
            result => result?,
        };
        for row in TcpNetEntries::from_read(file, &system)
            .map_err(io::Error::other)?
            .0
        {
            if row.state == TcpState::Listen && row.uid == user && row.inode != 0 {
                listeners.insert(format!("socket:[{}]", row.inode), row.local_address);
            }
        }
    }
    let mut sockets = Vec::new();
    if listeners.is_empty() {
        return Ok(sockets);
    }
    let processes = match process {
        Some(id) => vec![id],
        None => list_user_process_ids()?,
    };
    for process_id in processes {
        let entries = match fs::read_dir(format!("/proc/{process_id}/fd")) {
            Err(error) if unavailable(&error) => continue,
            result => result?,
        };
        for entry in entries {
            let link = match entry.and_then(|entry| fs::read_link(entry.path())) {
                Err(error) if unavailable(&error) => continue,
                result => result?,
            };
            if let Some(address) = link.to_str().and_then(|target| listeners.get(target)) {
                sockets.push(ListeningSocket {
                    address: *address,
                    process_id,
                });
            }
        }
    }
    Ok(sockets)
}

fn unavailable(error: &io::Error) -> bool {
    is_gone(error) || error.kind() == io::ErrorKind::PermissionDenied
}
