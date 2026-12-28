//! The distribution owns its shell pids. Only terminal ids are returned to the daemon for close.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, Weak};

use sidekicks_contracts::terminal::TerminalId;
use sidekicks_provider::driver::child_records::nonce_search::is_carried;
use sidekicks_std::mutex_lock::lock;
use sidekicks_terminal::{TerminalHandle, Terminals};
use sidekicks_workspace::git::worktree::removal::FolderAction;

use super::folder::{ShellRoot, end_processes_inside};

static SHELLS: LazyLock<Mutex<HashMap<TerminalId, Shell>>> = LazyLock::new(Mutex::default);

struct Shell {
    terminals: Weak<Terminals>,
    handle: TerminalHandle,
    nonce: String,
}

/// Registers a shell before acknowledging its open so a folder hold cannot miss it.
pub(crate) fn register(
    id: TerminalId,
    terminals: &Arc<Terminals>,
    handle: TerminalHandle,
    nonce: String,
) {
    lock(&SHELLS).insert(
        id,
        Shell {
            terminals: Arc::downgrade(terminals),
            handle,
            nonce,
        },
    );
}

/// Keeps only the nonce of a shell that left detached processes behind.
pub(crate) async fn retire(id: &TerminalId, nonce: String) -> io::Result<()> {
    if !is_carried(nonce).await? {
        lock(&SHELLS).remove(id);
    }
    Ok(())
}

/// The guest's live terminal roots, whose descendants run on the person's behalf.
pub fn terminal_process_ids() -> HashSet<u32> {
    lock(&SHELLS)
        .values()
        .filter_map(|shell| shell.terminals.upgrade()?.person_process_id(shell.handle))
        .collect()
}

/// Resolves only the named shells, through the live terminal handles in this distribution.
pub fn shell_process_ids(ids: &[TerminalId]) -> Vec<u32> {
    let shells = lock(&SHELLS);
    ids.iter()
        .filter_map(|id| {
            let shell = shells.get(id)?;
            shell.terminals.upgrade()?.process_id(shell.handle)
        })
        .collect()
}

/// `RequireIdle` refuses a busy or uncertain folder without signaling processes.
/// `Close` ends matching descendants and returns the live shells for the host to close.
pub(crate) async fn close_folder(
    folder: &Path,
    action: FolderAction,
) -> io::Result<HashSet<TerminalId>> {
    let mut roots = Vec::new();
    let mut ended = HashSet::new();
    let mut nonces = HashSet::new();
    for (id, shell) in lock(&SHELLS).iter() {
        if let Some(terminals) = shell.terminals.upgrade()
            && terminals.process_id(shell.handle).is_some()
        {
            roots.push(ShellRoot {
                id: id.clone(),
                terminals,
                handle: shell.handle,
                told_folder: None,
            });
        } else {
            ended.insert(id.clone());
        }
        nonces.insert(shell.nonce.clone());
    }
    if nonces.is_empty() {
        return Ok(HashSet::new());
    }
    let result = end_processes_inside(roots, nonces, folder, action)
        .await
        .map_err(io::Error::other)?;
    lock(&SHELLS)
        .retain(|id, shell| !ended.contains(id) || result.carried_nonces.contains(&shell.nonce));
    Ok(result.roots_inside)
}
