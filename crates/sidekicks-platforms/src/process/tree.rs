//! The one process table every reader of the machine's processes builds, the walk from a process
//! down to every process under it, and the outright end of the processes such a walk lists.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::io;
use std::sync::Once;

use futures_util::future::join_all;
use sysinfo::{Pid, System};

use crate::pinned_process::KILL_WAIT_BOUND;
use crate::{ParentProcess, PinnedProcess, pin_running_process, read_parent_process};

// The open-files setting is process-wide and takes effect at the first refresh, so it is set once.
static NO_OPEN_PROCESS_FILES: Once = Once::new();

/// An empty process table, which keeps no process file open between refreshes: on Linux a table
/// would otherwise keep each process's `stat` file open. Never fails.
pub fn process_table() -> System {
    NO_OPEN_PROCESS_FILES.call_once(|| {
        sysinfo::set_open_files_limit(0);
    });
    System::new()
}

/// `root` and every process in `system` whose parent chain reaches it, `root` first and each
/// process after its parent. Reads only the pids and parents `system` last refreshed.
pub fn tree_under(system: &System, root: Pid) -> Vec<Pid> {
    let links = system
        .processes()
        .iter()
        .filter_map(|(pid, process)| process.parent().map(|parent| (parent, *pid)));
    tree_order(root, links)
}

/// Visits a root and its descendants once, parents first, given their parent-child links.
pub(crate) fn tree_order<Id: Copy + Eq + Hash>(
    root: Id,
    links: impl Iterator<Item = (Id, Id)>,
) -> Vec<Id> {
    let mut children: HashMap<Id, Vec<Id>> = HashMap::new();
    for (parent, child) in links {
        children.entry(parent).or_default().push(child);
    }
    let mut tree = vec![root];
    let mut seen = HashSet::from([root]);
    let mut next = 0;
    while let Some(pid) = tree.get(next).copied() {
        next += 1;
        for child in children.get(&pid).into_iter().flatten() {
            if seen.insert(*child) {
                tree.push(*child);
            }
        }
    }
    tree
}

impl PinnedProcess {
    /// Pins descendants with their parents' ids, parents first, including detached members of
    /// the shell's job under its root. Blocks on the reads and reports failures in the result.
    pub fn pin_descendants(&self, system: &System) -> Vec<io::Result<(Self, u32)>> {
        #[cfg(windows)]
        match crate::windows::process_containment::pin_shell_job(self) {
            Ok(Some(members)) => return members.into_iter().map(Ok).collect(),
            Err(error) => return vec![Err(error)],
            Ok(None) => {}
        }
        let mut known = HashMap::from([(self.id(), self.clone())]);
        tree_under(system, Pid::from_u32(self.id()))
            .into_iter()
            .skip(1)
            .filter_map(move |id| pin_descendant(id.as_u32(), &mut known).transpose())
            .collect()
    }
}

fn pin_descendant(
    id: u32,
    known: &mut HashMap<u32, PinnedProcess>,
) -> io::Result<Option<(PinnedProcess, u32)>> {
    let Some((process, parent)) = pin_with_parent(id)? else {
        return Ok(None);
    };
    let Some(expected) = known.get(&parent.id()) else {
        return Ok(None);
    };
    // If our earlier pin still holds this id after the parent read, it was the parent we read.
    if expected.record()?.is_none() {
        return Ok(None);
    }
    known.insert(id, process.clone());
    Ok(Some((process, parent.id())))
}

/// Pins a candidate and reads its parent through the pin. Returns `None` if either is gone or
/// there is no parent, and propagates failures from either read.
pub(crate) fn pin_with_parent(id: u32) -> io::Result<Option<(PinnedProcess, PinnedProcess)>> {
    let Some(process) = pin_running_process(id)? else {
        return Ok(None);
    };
    let ParentProcess::Pinned(parent) = read_parent_process(&process)? else {
        return Ok(None);
    };
    Ok(Some((process, parent)))
}

/// Ends candidates in order under one wait bound, reporting the first error after trying all.
/// On the blocking pool, `pin` returns an existing pin or verifies ownership of a fresh one,
/// skipping stale candidates with `None`.
pub async fn end_processes<T: Send + 'static>(
    candidates: Vec<T>,
    pin: impl Fn(T) -> io::Result<Option<PinnedProcess>> + Send + 'static,
) -> io::Result<()> {
    let (killed, kill_result) =
        tokio::task::spawn_blocking(move || kill_processes(candidates.into_iter().map(pin)))
            .await
            .map_err(io::Error::other)?;
    let wait_result = tokio::time::timeout(
        KILL_WAIT_BOUND,
        join_all(killed.iter().map(PinnedProcess::wait_for_end)),
    )
    .await
    .map_err(|_elapsed| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "a killed process still runs past the kill's bound",
        )
    })
    .and_then(|exits| exits.into_iter().collect::<io::Result<()>>());
    kill_result.and(wait_result)
}

fn kill_processes(
    processes: impl Iterator<Item = io::Result<Option<PinnedProcess>>>,
) -> (Vec<PinnedProcess>, io::Result<()>) {
    let mut killed = Vec::new();
    let mut result = Ok(());
    for candidate in processes {
        let kill = candidate.and_then(|process| match process {
            Some(process) if process.kill()? => Ok(Some(process)),
            _ => Ok(None),
        });
        match kill {
            Ok(Some(process)) => killed.push(process),
            Ok(None) => {}
            Err(error) => result = result.and(Err(error)),
        }
    }
    (killed, result)
}

/// Ends an unreaped child's descendants even across sessions, proving ancestry before any
/// parent is signaled. Reports the first failure after trying every pinned descendant.
#[cfg(unix)]
pub(crate) async fn end_descendants(root: u32) -> io::Result<()> {
    let descendants = tokio::task::spawn_blocking(move || {
        let Some(root) = pin_running_process(root)? else {
            return Ok::<_, io::Error>(Vec::new());
        };
        let mut system = process_table();
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::All,
            true,
            sysinfo::ProcessRefreshKind::nothing().without_tasks(),
        );
        Ok(root.pin_descendants(&system))
    })
    .await??;
    end_processes(descendants, |child| child.map(|(process, _)| Some(process))).await
}
