//! The close of what the shells run in a folder about to be moved or deleted. Each process a shell
//! started is judged by its own working folder: a shell working inside is ended with its tree, and
//! under a shell outside each process working inside is ended with every process under it, while
//! the shell lives. A shell whose program the `shell` mode starts as its child, keeping its own
//! folder, is judged by its last reported location or, before then, its starting folder.
//! A sandboxed shell is bound to the folder it opened in. A detached process is found by the
//! shell's job or its launch nonce and judged the same way. An ended shell's nonce is kept while
//! any process carries it.
//! The close holds back the opens of the sessions working in the folder until its hold
//! drops, so no shell starts there before the move lands.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use futures::future::BoxFuture;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::terminal::TerminalId;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::{
    DOES_SHELL_MODE_KEEP_ITS_FOLDER, PinnedProcess, ProcessChildren, ProcessTable,
    ShellLaunchFailure, end_processes, pin_running_process,
};
use sidekicks_provider::driver::child_records::nonce_search::{
    find_processes_carrying_nonces, pin_carrier,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_terminal::{TerminalHandle, Terminals};
use sidekicks_workspace::folder::canonical_path::{
    canonical_folder_path, folder_key_with_spawner, live_folder_key_with_spawner,
};
use sidekicks_workspace::git::worktree::removal::{
    FolderAction, FolderProcessHold, FolderProcessOwner,
};
use sidekicks_workspace::trust_envelope::is_contained_within;
use tokio::sync::watch;
use tokio::task::JoinError;

use super::{CloseFailures, CloseReason};
use crate::record::ShellRecord;
use crate::table::{FolderHold, ShellTable, TableShared};

/// Holds back the opens of the sessions working in a folder whose shells were closed, those begun
/// after the close, until it drops: once the folder's move has landed.
pub(crate) struct FolderShellsClosed {
    table: Weak<TableShared>,
    sequence: u64,
    // Dropped after the hold leaves the table, which wakes each open it held back.
    _released: watch::Sender<()>,
}

/// Why what the shells run in a folder was not all ended.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FolderShellsCloseError {
    /// The folder could not be resolved.
    #[error("the folder could not be resolved")]
    Folder(#[source] io::Error),
    /// The read of the shells' processes ended before it finished.
    #[error("the read of the shells' processes ended before it finished")]
    Interrupted(#[source] JoinError),
    /// A process working in the folder, with those under it, could not be ended, so the shells
    /// working inside were left open.
    #[error("a process working in the folder could not be ended")]
    ProcessesNotEnded(#[source] io::Error),
    /// A shell working in the folder could not be ended.
    #[error(transparent)]
    NotEnded(#[from] CloseFailures),
}

/// The shells left for the caller to close and the nonces carried by their descendants.
pub(super) struct FolderKillOutcome {
    pub(super) roots_inside: HashSet<TerminalId>,
    pub(super) carried_nonces: HashSet<String>,
}

/// The live handle that vouches for a shell's process and its reported folder when needed.
pub(super) struct ShellRoot {
    pub(super) id: TerminalId,
    pub(super) terminals: Arc<Terminals>,
    pub(super) handle: TerminalHandle,
    pub(super) told_folder: Option<PathBuf>,
}

struct TreeProcess {
    process: PinnedProcess,
    parent: Option<u32>,
    working_folder: Option<PathBuf>,
}

struct ProcessTree {
    shell: Option<TerminalId>,
    processes: Vec<TreeProcess>,
}

impl ShellTable {
    /// Ends what the shells, whoever holds them, run in `folder` or inside it, each process judged
    /// by its own working folder: a shell working inside is closed and its tree ended, and under a
    /// shell outside each process working inside is ended with every process under it, the shell
    /// living. The opens of the sessions working in the folder begun from here on wait until the
    /// answered hold drops, and those already under way are waited for first. Answers once each
    /// ended program has exited. Fails with what will not end, the opens no longer held back: a
    /// shell that will not close leaves the other shells closed, and a process that will not end
    /// leaves the shells working inside open.
    async fn close_shells_in_folder(
        &self,
        folder: &Path,
        action: FolderAction,
    ) -> Result<FolderShellsClosed, FolderShellsCloseError> {
        let distribution = sidekicks_platforms::distribution_of(folder);
        let folder_key = if distribution.is_some() {
            // A distribution supplies its own canonical key. Never resolve it on Windows.
            folder.to_owned()
        } else {
            canonical_folder_path(folder)
                .await
                .map_err(FolderShellsCloseError::Folder)?
        };
        let (released, released_reader) = watch::channel(());
        let (sequence, opening): (u64, Vec<_>) = {
            let sessions = self.shared.lock_sessions();
            let sequence = self.shared.next_sequence();
            self.shared.lock_folder_holds().push(FolderHold {
                sequence,
                folder_key: folder_key.clone(),
                released: released_reader,
            });
            let opening = sessions
                .iter()
                .filter(|(_, session)| !session.opening.is_empty())
                .map(|(session_id, session)| {
                    (
                        *session_id,
                        session.opening.values().cloned().collect::<Vec<_>>(),
                    )
                })
                .collect();
            (sequence, opening)
        };
        let hold = FolderShellsClosed {
            table: Arc::downgrade(&self.shared),
            sequence,
            _released: released,
        };
        for (session_id, waiting) in opening {
            if self
                .is_session_outside(session_id, &folder_key, action)
                .await
            {
                continue;
            }
            if action == FolderAction::RequireIdle {
                return Err(FolderShellsCloseError::ProcessesNotEnded(
                    io::ErrorKind::ResourceBusy.into(),
                ));
            }
            for mut waiting in waiting {
                while waiting.changed().await.is_ok() {}
            }
        }
        let shells = self.shared.every_shell();
        let inside = if let Some(distribution) = distribution {
            crate::wsl::close_folder(self.shared.deps.terminals.spawner(), distribution, action)
                .await
                .map_err(FolderShellsCloseError::ProcessesNotEnded)?
        } else {
            self.end_native_processes(&shells, &folder_key, action)
                .await?
        };
        let mut picked = Vec::new();
        for shell in shells {
            // A sandbox is bound to its launch folder. A concurrent close may already have
            // released the process id or guest registration while the terminal is settling.
            let is_inside = if shell.key.sandbox.is_some() {
                is_contained_within(&shell.start_folder, &folder_key)
            } else {
                let is_closing = lock(&shell.closing).is_some();
                inside.contains(&shell.terminal_id)
                    || (is_closing
                        && !self
                            .is_session_outside(shell.session_id, &folder_key, action)
                            .await)
            };
            if is_inside {
                picked.push(shell);
            }
        }
        if action == FolderAction::RequireIdle {
            return if picked.is_empty() {
                Ok(hold)
            } else {
                Err(FolderShellsCloseError::ProcessesNotEnded(
                    io::ErrorKind::ResourceBusy.into(),
                ))
            };
        }
        self.shared
            .end_shells(
                &picked,
                CloseReason::Folder,
                "closing the shells working in the folder",
            )
            .await?;
        Ok(hold)
    }

    async fn end_native_processes(
        &self,
        shells: &[Arc<ShellRecord>],
        folder_key: &Path,
        action: FolderAction,
    ) -> Result<HashSet<TerminalId>, FolderShellsCloseError> {
        // A process can exit before its terminal reports the end. Keep its nonce in the search.
        let mut nonces = HashSet::new();
        let roots = shells
            .iter()
            .filter_map(|shell| {
                let closing = lock(&shell.closing);
                let closing = closing.as_ref();
                nonces.insert(
                    shell
                        .spawn_nonce()
                        .or_else(|| closing?.spawn_nonce.clone())?,
                );
                let handle = shell.handle().or_else(|| closing?.handle)?;
                let told_folder = DOES_SHELL_MODE_KEEP_ITS_FOLDER.then(|| {
                    shell
                        .marks
                        .prompt_folder()
                        .unwrap_or_else(|| shell.start_folder.clone())
                });
                Some(ShellRoot {
                    id: shell.terminal_id.clone(),
                    terminals: Arc::clone(&self.shared.deps.terminals),
                    handle,
                    told_folder,
                })
            })
            .collect();
        let ended_nonces = self.shared.lock_ended_nonces().clone();
        nonces.extend(ended_nonces.iter().cloned());
        if nonces.is_empty() {
            return Ok(HashSet::new());
        }
        let FolderKillOutcome {
            roots_inside,
            carried_nonces,
        } = end_processes_inside(roots, nonces, folder_key, action).await?;
        // An ended shell's nonce no process carries any more has nothing left to find.
        self.shared
            .lock_ended_nonces()
            .retain(|nonce| !ended_nonces.contains(nonce) || carried_nonces.contains(nonce));
        Ok(roots_inside)
    }

    // Whether the session works outside the folder whose key is `folder_key`: `false` for a
    // session whose folder cannot be read, so its open is waited for.
    async fn is_session_outside(
        &self,
        session_id: SessionId,
        folder_key: &Path,
        action: FolderAction,
    ) -> bool {
        let Ok(session) = (self.shared.deps.read_working_folder)(session_id).await else {
            return false;
        };
        let Some(working_folder) = session.working_folder else {
            return true;
        };
        let spawner = self.shared.deps.terminals.spawner();
        let place = session.place.as_ref();
        let key = match action {
            FolderAction::Close => folder_key_with_spawner(spawner, place, &working_folder)
                .await
                .ok(),
            FolderAction::RequireIdle => {
                live_folder_key_with_spawner(spawner, place, &working_folder)
                    .await
                    .ok()
                    .flatten()
            }
        };
        key.is_some_and(|key| !is_contained_within(&key, folder_key))
    }
}

impl TableShared {
    /// Waits for the folder hold taken before the open `open_sequence` over `session_id`'s working
    /// `folder`, if one is in force; answers whether it waited, so the open reads its folder again.
    /// Refuses `session.notFound` once the session's deletion begins, so a deletion never waits for
    /// a move, and fails as a fault when the folder cannot be resolved.
    pub(in crate::table) async fn wait_for_folder_hold(
        self: &Arc<Self>,
        session_id: &SessionId,
        folder: &Path,
        place: Option<&Place>,
        open_sequence: u64,
        running_only: bool,
    ) -> Result<bool, HandlerError> {
        let mut close_begun = {
            let mut sessions = self.lock_sessions();
            let session = self.session_of(&mut sessions, session_id);
            if session.close_holds > 0 {
                return Err(session_not_found(session_id).into());
            }
            session.close_begun.subscribe()
        };
        // Every earlier hold was registered under the same lock as this open. A later one
        // waits for us, so the common path needs no extra trip to the distribution.
        if !self
            .lock_folder_holds()
            .iter()
            .any(|hold| hold.sequence < open_sequence)
        {
            return Ok(false);
        }
        let spawner = self.deps.terminals.spawner();
        let folder_key = if running_only {
            live_folder_key_with_spawner(spawner, place, folder)
                .await
                .map_err(|_| sidekicks_provider::cloud::terminal::handoff_refused())?
                .ok_or_else(sidekicks_provider::cloud::terminal::handoff_refused)?
        } else {
            folder_key_with_spawner(spawner, place, folder)
                .await
                .map_err(|error| {
                    HandlerError::Internal(Box::new(ShellLaunchFailure::folder(&error)))
                })?
        };
        let released = self
            .lock_folder_holds()
            .iter()
            .find(|hold| {
                hold.sequence < open_sequence && is_contained_within(&folder_key, &hold.folder_key)
            })
            .map(|hold| hold.released.clone());
        let Some(mut released) = released else {
            return Ok(false);
        };
        // The hold never sends; its sender drops as the hold does.
        let hold_released = async { while released.changed().await.is_ok() {} };
        tokio::select! {
            () = hold_released => Ok(true),
            Ok(()) = close_begun.changed() => Err(session_not_found(session_id).into()),
        }
    }
}

impl Drop for FolderShellsClosed {
    fn drop(&mut self) {
        if let Some(table) = self.table.upgrade() {
            table
                .lock_folder_holds()
                .retain(|hold| hold.sequence != self.sequence);
        }
    }
}

impl FolderProcessOwner for ShellTable {
    fn hold_processes_in_folder<'a>(
        &'a self,
        folder: &'a Path,
        action: FolderAction,
    ) -> BoxFuture<'a, Result<FolderProcessHold, Box<dyn Error + Send + Sync>>> {
        // The removal keeps the hold until its move or deletion lands.
        Box::pin(async move {
            Ok(Box::new(self.close_shells_in_folder(folder, action).await?) as FolderProcessHold)
        })
    }
}

/// Ends matching descendants and returns the shells their owner should close.
/// Fails if ownership cannot be established or a selected process cannot be ended.
pub(super) async fn end_processes_inside(
    roots: Vec<ShellRoot>,
    nonces: HashSet<String>,
    folder_key: &Path,
    action: FolderAction,
) -> Result<FolderKillOutcome, FolderShellsCloseError> {
    let (trees, carried_nonces) = tokio::task::spawn_blocking(move || {
        let mut pinned = Vec::new();
        for root in roots {
            // The terminal marks the child exited under its reap lock. Check it after pinning
            // so a child reaped between the two reads cannot lend its id to another tree.
            if let Some(id) = root.terminals.process_id(root.handle)
                && let Some(process) = pin_running_process(id)?
                && root.terminals.process_id(root.handle) == Some(id)
            {
                pinned.push((root.id, process, root.told_folder));
            }
        }
        read_trees(pinned, &nonces)
    })
    .await
    .map_err(FolderShellsCloseError::Interrupted)?
    .map_err(FolderShellsCloseError::ProcessesNotEnded)?;
    let roots_inside = end_matching_processes(trees, folder_key, action)
        .await
        .map_err(FolderShellsCloseError::ProcessesNotEnded)?;
    Ok(FolderKillOutcome {
        roots_inside,
        carried_nonces,
    })
}

async fn end_matching_processes(
    trees: Vec<ProcessTree>,
    folder_key: &Path,
    action: FolderAction,
) -> io::Result<HashSet<TerminalId>> {
    let mut folders_inside = HashMap::new();
    let mut roots_inside = HashSet::new();
    let mut selected = Vec::new();
    let mut listed = HashSet::new();
    for tree in trees {
        let mut ending = HashSet::new();
        for entry in tree.processes {
            let is_parent_ending = entry.parent.is_some_and(|parent| ending.contains(&parent));
            if !is_parent_ending
                && !is_working_inside(&entry, folder_key, &mut folders_inside, action).await
            {
                continue;
            }
            if action == FolderAction::RequireIdle {
                return Err(io::ErrorKind::ResourceBusy.into());
            }
            ending.insert(entry.process.id());
            if entry.parent.is_none()
                && let Some(shell) = &tree.shell
            {
                roots_inside.insert(shell.clone());
            } else if listed.insert(entry.process.id()) {
                selected.push(entry.process);
            }
        }
    }
    if !selected.is_empty() {
        end_processes(selected, |process| Ok(Some(process))).await?;
    }
    Ok(roots_inside)
}

// Resolve an outside path once in case a link leads inside. An inaccessible mount elsewhere
// must never block every close.
async fn is_working_inside(
    entry: &TreeProcess,
    folder_key: &Path,
    folders_inside: &mut HashMap<PathBuf, bool>,
    action: FolderAction,
) -> bool {
    let Some(working_folder) = &entry.working_folder else {
        return action == FolderAction::RequireIdle;
    };
    if is_contained_within(working_folder, folder_key) {
        return true;
    }
    if let Some(is_inside) = folders_inside.get(working_folder) {
        return *is_inside;
    }
    let is_inside = match canonical_folder_path(working_folder).await {
        Ok(key) => is_contained_within(&key, folder_key),
        Err(_) if action == FolderAction::RequireIdle => true,
        Err(error) => {
            tracing::debug!(
                process_id = entry.process.id(),
                error = &error as &(dyn Error + 'static),
                "a process's working folder could not be resolved, so it counts as outside"
            );
            false
        }
    };
    folders_inside.insert(working_folder.clone(), is_inside);
    is_inside
}

// Pin before reading folders. Keep each pin through path resolution and the kill, even if the
// process leaves the tree or its id is reused in the meantime.
fn read_trees(
    roots: Vec<(TerminalId, PinnedProcess, Option<PathBuf>)>,
    nonces: &HashSet<String>,
) -> io::Result<(Vec<ProcessTree>, HashSet<String>)> {
    let carried = find_processes_carrying_nonces(&nonces.iter().map(String::as_str).collect())?;
    if roots.is_empty() && carried.is_empty() {
        return Ok((Vec::new(), HashSet::new()));
    }
    let mut table = ProcessTable::default();
    let children = table.refresh_parents();
    let mut trees = Vec::new();
    let mut seen = HashSet::new();
    for (shell, process, folder) in roots {
        trees.push(ProcessTree::pin(
            &children,
            process,
            Some(shell),
            folder,
            &mut seen,
        )?);
    }
    // Prefer topmost carriers, but try a child independently if its parent disappeared.
    let mut candidates: Vec<_> = carried.keys().copied().collect();
    candidates.sort_unstable_by_key(|&id| {
        (
            table
                .parent_id(id)
                .is_some_and(|parent| carried.contains_key(&parent)),
            id,
        )
    });
    for id in candidates {
        if !seen.contains(&id)
            && let Some(process) = pin_carrier(id, &carried[&id])?
        {
            trees.push(ProcessTree::pin(&children, process, None, None, &mut seen)?);
        }
    }
    let folders = table.working_folders(seen);
    for entry in trees.iter_mut().flat_map(|tree| &mut tree.processes) {
        if entry.working_folder.is_none()
            && let Some(&folder) = folders.get(&entry.process.id())
            && entry.process.record()?.is_some()
        {
            entry.working_folder = Some(folder.to_owned());
        }
    }
    Ok((trees, carried.into_values().collect()))
}

impl ProcessTree {
    fn pin(
        children: &ProcessChildren,
        root: PinnedProcess,
        shell: Option<TerminalId>,
        working_folder: Option<PathBuf>,
        seen: &mut HashSet<u32>,
    ) -> io::Result<Self> {
        seen.insert(root.id());
        let descendants = root.pin_descendants(children);
        let mut processes = vec![TreeProcess {
            process: root,
            parent: None,
            working_folder,
        }];
        for child in descendants {
            let (process, parent) = child?;
            seen.insert(process.id());
            processes.push(TreeProcess {
                process,
                parent: Some(parent),
                working_folder: None,
            });
        }
        Ok(Self { shell, processes })
    }
}

#[cfg(test)]
mod tests;
