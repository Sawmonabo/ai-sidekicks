//! The one process table every reader of the machine's processes builds, the walk from a process
//! down to every process under it, and the outright end of the processes such a walk lists.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;
use std::sync::Once;
use std::time::Duration;

use futures_util::future::join_all;
use sysinfo::{Pid, Process, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

use crate::pinned_process::KILL_WAIT_BOUND;
use crate::{ParentProcess, PinnedProcess, pin_running_process, read_parent_process};

// The open-files setting is process-wide and takes effect at the first refresh, so it is set once.
static NO_OPEN_PROCESS_FILES: Once = Once::new();

/// A reusable reader of processes on this host. Reads block and omit inaccessible data.
pub struct ProcessTable {
    system: System,
}

/// The immediate children in a single parent listing, shared by all roots of a walk.
#[derive(Default)]
pub struct ProcessChildren(HashMap<u32, Vec<u32>>);

/// One process in a tree at the time of a resource reading.
pub struct ProcessUsage {
    /// The id at this reading. It may name another process after exit.
    pub pid: u32,
    /// Platform start time in whole seconds, paired with the pid for this sample.
    pub started: u64,
    /// Time used on all processors since the process started.
    pub processor_time: Duration,
    /// Time since the process started, in whole seconds.
    pub run_time: Duration,
    /// Resident memory in bytes.
    pub resident_bytes: u64,
}

impl Default for ProcessTable {
    fn default() -> Self {
        // Never hold open each process's stat file on Linux between readings.
        NO_OPEN_PROCESS_FILES.call_once(|| {
            sysinfo::set_open_files_limit(0);
        });
        Self {
            system: System::new(),
        }
    }
}

impl ProcessTable {
    // Drop ended processes. Never list threads as children with their process's memory.
    fn refresh(&mut self, which: ProcessesToUpdate<'_>, fields: ProcessRefreshKind) {
        self.system
            .refresh_processes_specifics(which, true, fields.without_tasks());
    }

    fn parent_links(&mut self) -> impl Iterator<Item = (u32, u32)> {
        self.refresh(ProcessesToUpdate::All, ProcessRefreshKind::nothing());
        self.system
            .processes()
            .values()
            .filter_map(|process| Some((process.parent()?.as_u32(), process.pid().as_u32())))
    }

    // Leave a gap for each process gone by the time we read it. A stall watch needs every
    // reading, while the other readers skip those gaps.
    fn selected(
        &mut self,
        ids: impl IntoIterator<Item = u32>,
        fields: ProcessRefreshKind,
    ) -> impl Iterator<Item = Option<&Process>> {
        let pids: Vec<_> = ids.into_iter().map(Pid::from_u32).collect();
        self.refresh(ProcessesToUpdate::Some(&pids), fields);
        let system = &self.system;
        pids.into_iter().map(move |pid| system.process(pid))
    }

    /// Reads ids and parents once and indexes children for all roots on the host.
    pub fn refresh_parents(&mut self) -> ProcessChildren {
        let mut children = ProcessChildren::default();
        for (parent, id) in self.parent_links() {
            children.add(parent, id);
        }
        children
    }

    /// The last listed parent, if known. Only a pin can prove the relationship is still live.
    pub fn parent_id(&self, id: u32) -> Option<u32> {
        self.system
            .process(Pid::from_u32(id))?
            .parent()
            .map(Pid::as_u32)
    }

    /// Lists the tree, then measures only its members. Processes gone by the second read drop out.
    pub fn tree_usage(&mut self, root: u32) -> impl Iterator<Item = ProcessUsage> {
        let tree = self.refresh_parents().under(root);
        self.selected(tree, ProcessRefreshKind::nothing().with_cpu().with_memory())
            .flatten()
            .map(|process| ProcessUsage {
                pid: process.pid().as_u32(),
                started: process.start_time(),
                processor_time: processor_time(process),
                run_time: Duration::from_secs(process.run_time()),
                resident_bytes: process.memory(),
            })
    }

    /// Reads only processor time for the given processes. Returns none if any has disappeared.
    pub fn processor_times(&mut self, ids: &[u32]) -> Option<HashMap<u32, Duration>> {
        self.selected(
            ids.iter().copied(),
            ProcessRefreshKind::nothing().with_cpu(),
        )
        .map(|process| {
            let process = process?;
            Some((process.pid().as_u32(), processor_time(process)))
        })
        .collect()
    }

    /// Reads only the working folders of the selected processes. Missing folders are omitted.
    pub fn working_folders(&mut self, ids: impl IntoIterator<Item = u32>) -> HashMap<u32, &Path> {
        self.selected(
            ids,
            ProcessRefreshKind::nothing().with_cwd(UpdateKind::Always),
        )
        .flatten()
        .filter_map(|process| Some((process.pid().as_u32(), process.cwd()?)))
        .collect()
    }

    /// Finds a child of the given process. Only reads command lines for those children, and
    /// only when asked to match a whole argument. Returns none when no child matches.
    #[cfg(any(test, feature = "test-support"))]
    pub fn find_child(&mut self, parent: u32, argument: Option<&std::ffi::OsStr>) -> Option<u32> {
        let mut children = self
            .parent_links()
            .filter_map(|(id, child)| (id == parent).then_some(child));
        let Some(argument) = argument else {
            return children.next();
        };
        let ids: Vec<_> = children.collect();
        self.selected(
            ids,
            ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always),
        )
        .flatten()
        .find(|process| process.cmd().iter().any(|arg| arg == argument))
        .map(|process| process.pid().as_u32())
    }
}

fn processor_time(process: &Process) -> Duration {
    Duration::from_millis(process.accumulated_cpu_time())
}

impl ProcessChildren {
    /// Adds a verified job member or a listed process to the walk.
    pub(crate) fn add(&mut self, parent: u32, child: u32) {
        self.0.entry(parent).or_default().push(child);
    }

    /// Visits a root and its descendants once, parents first.
    pub(crate) fn under(&self, root: u32) -> Vec<u32> {
        let mut tree = vec![root];
        let mut seen = HashSet::from([root]);
        let mut next = 0;
        while let Some(pid) = tree.get(next).copied() {
            next += 1;
            for child in self.0.get(&pid).into_iter().flatten() {
                if seen.insert(*child) {
                    tree.push(*child);
                }
            }
        }
        tree
    }
}

impl PinnedProcess {
    /// Pins descendants with their parents' ids, parents first, including detached members of
    /// the shell's job under its root. Blocks on the reads and reports failures in the result.
    pub fn pin_descendants(&self, children: &ProcessChildren) -> Vec<io::Result<(Self, u32)>> {
        #[cfg(windows)]
        match crate::windows::process_containment::pin_shell_job(self) {
            Ok(Some(members)) => return members.into_iter().map(Ok).collect(),
            Err(error) => return vec![Err(error)],
            Ok(None) => {}
        }
        let mut known = HashMap::from([(self.id(), self.clone())]);
        children
            .under(self.id())
            .into_iter()
            .skip(1)
            .filter_map(move |id| pin_descendant(id, &mut known).transpose())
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
        let children = ProcessTable::default().refresh_parents();
        Ok(root.pin_descendants(&children))
    })
    .await??;
    end_processes(descendants, |child| child.map(|(process, _)| Some(process))).await
}
