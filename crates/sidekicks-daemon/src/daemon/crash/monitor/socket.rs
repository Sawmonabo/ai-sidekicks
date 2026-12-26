//! One private directory per bind. A monitor that reached bind records its
//! socket there. The watch and the next start require the same evidence to
//! remove it. A failed bind or an interrupted record never authorizes unlink.

use std::error::Error;
use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};
use sidekicks_platforms::{
    ConditionalWrite, EntryIdentity, FileFacts, HeldFolder, SocketPathEntry, file_facts_of,
    pin_running_process, read_unix_domain_socket_path_entry, write_file_atomically_while,
};
use tokio_util::sync::CancellationToken;

use super::CrashMonitorError;

const SOCKET: &str = "s";
const BOUND: &str = "bound";
const MAX_RECORD_BYTES: u64 = 1024;

/// The watch keeps the same private run directory across all its attempts.
pub(crate) struct MonitorRun {
    path: PathBuf,
    held: OnceLock<HeldFolder>,
}

/// One attempt, retained by the watch until the child has exited.
pub(crate) struct MonitorSocket {
    run: Arc<MonitorRun>,
    attempt: u32,
    folder: HeldFolder,
    path: PathBuf,
    // After the first successful read, a replacement record cannot authorize
    // a different socket, even if it names the same child.
    observed: OnceLock<(FileFacts, Binding)>,
}

/// The evidence captured after a successful bind. Retained even if the
/// on-disk record cannot be published.
#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    monitor: u32,
    attempt: u32,
    run: EntryIdentity,
    folder: EntryIdentity,
    socket: FileFacts,
}

/// All attempts have the same length so startup can check the bound before
/// creating anything. The two components together fit in eleven bytes.
pub(crate) fn crash_monitor_socket_path(run: &Path, attempt: u32) -> PathBuf {
    run.join(attempt_name(attempt)).join(SOCKET)
}

fn attempt_name(attempt: u32) -> String {
    format!("m{attempt:08x}")
}

impl MonitorRun {
    /// Defer opening the prepared run folder to the watch's blocking worker.
    pub(crate) fn new(path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            path,
            held: OnceLock::new(),
        })
    }

    fn hold(&self) -> io::Result<&HeldFolder> {
        let held = if let Some(held) = self.held.get() {
            held
        } else {
            let held = HeldFolder::open_stored(&self.path, &self.path)?;
            held.verify_private_run_folder(&self.path)?;
            self.held.get_or_init(|| held)
        };
        held.verify_private_run_folder(&self.path)?;
        Ok(held)
    }

    /// On the first attempt also recover any sockets whose monitors have
    /// exited. Refuse displacement or an occupied attempt name.
    pub(crate) fn create(
        self: &Arc<Self>,
        stop: &CancellationToken,
    ) -> Result<MonitorSocket, CrashMonitorError> {
        if self.held.get().is_none() {
            self.sweep(stop);
        }
        if stop.is_cancelled() {
            return Err(CrashMonitorError::ConnectStopped);
        }
        self.reserve()
            .map_err(|source| CrashMonitorError::SocketEntry {
                path: self.path.clone(),
                source,
            })
    }

    fn reserve(self: &Arc<Self>) -> io::Result<MonitorSocket> {
        let held = self.hold()?;
        let attempt = getrandom::u32().map_err(io::Error::other)?;
        let path = crash_monitor_socket_path(&self.path, attempt);
        let directory = path.parent().expect("the socket has a directory");
        let name = directory.file_name().expect("the attempt has a name");
        let folder = held.create_held_private_child(&self.path, name)?;
        Ok(MonitorSocket {
            run: Arc::clone(self),
            attempt,
            folder,
            path,
            observed: OnceLock::new(),
        })
    }

    /// Ignore old unmarked paths, unrecognized entries and incomplete binds.
    /// Even a well-formed name and a dead pid alone prove no ownership.
    pub(super) fn sweep(self: &Arc<Self>, stop: &CancellationToken) {
        let entries = self.hold().and_then(|held| {
            let listing = HeldFolder::open_stored(&self.path, &self.path)?;
            if listing.identity()? != held.identity()? {
                return Err(io::ErrorKind::InvalidData.into());
            }
            listing.entry_names()
        });
        let entries = match entries {
            Ok(entries) => entries,
            Err(error) => return warn(&self.path, &error),
        };
        for entry in entries {
            if stop.is_cancelled() {
                break;
            }
            let path = match entry {
                Ok(name) => self.path.join(name),
                Err(error) => {
                    // A failed native directory read need not advance the cursor.
                    warn(&self.path, &error);
                    break;
                }
            };
            let Some(attempt) = attempt_number(&path) else {
                continue;
            };
            let recovered = self.open(attempt).and_then(|socket| socket.retire(None));
            if let Err(error) = recovered {
                warn(&path, &error);
            }
        }
    }

    fn open(self: &Arc<Self>, attempt: u32) -> io::Result<MonitorSocket> {
        let path = crash_monitor_socket_path(&self.path, attempt);
        let directory = path.parent().expect("the socket has a directory");
        self.hold()?;
        let folder = HeldFolder::open_stored(&self.path, directory)?;
        let socket = MonitorSocket {
            run: Arc::clone(self),
            attempt,
            folder,
            path,
            observed: OnceLock::new(),
        };
        socket.verify()?;
        Ok(socket)
    }
}

impl MonitorSocket {
    /// Open an exact attempt passed to the monitor. Refuse aliases or
    /// unprotected directories before giving the listener any path.
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let attempt = attempt_number(directory).ok_or(io::ErrorKind::InvalidInput)?;
        let root = directory.parent().ok_or(io::ErrorKind::InvalidInput)?;
        if path.as_os_str() != crash_monitor_socket_path(root, attempt).as_os_str() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        MonitorRun::new(root.to_owned()).open(attempt)
    }

    /// The endpoint passed to the monitor and its client.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    fn directory(&self) -> &Path {
        self.path.parent().expect("the socket has a directory")
    }

    /// The identity the child must observe before binding.
    pub(crate) fn identity(&self) -> io::Result<EntryIdentity> {
        self.verify()?;
        self.folder.identity()
    }

    fn verify(&self) -> io::Result<()> {
        self.run.hold()?;
        self.folder.verify_private_run_folder(self.directory())
    }

    /// The library unlinks before binding. Only pass it the vacant endpoint
    /// of this fresh private directory. Never retry in the same directory.
    pub(super) fn require_vacant(&self) -> io::Result<()> {
        self.verify()?;
        if self
            .folder
            .open_isolated_file(self.directory(), Path::new(BOUND))?
            .is_some()
        {
            return Err(io::ErrorKind::AddrInUse.into());
        }
        self.verify()?;
        if read_unix_domain_socket_path_entry(self.path())? != SocketPathEntry::Absent {
            return Err(io::ErrorKind::AddrInUse.into());
        }
        Ok(())
    }

    /// Select the bound socket. Refuse an unsafe or displaced endpoint.
    pub(super) fn binding(&self, monitor: u32) -> io::Result<Binding> {
        Ok(Binding {
            monitor,
            attempt: self.attempt,
            run: self.run.hold()?.identity()?,
            folder: self.identity()?,
            socket: self
                .folder
                .socket_facts(self.directory(), Path::new(SOCKET))?,
        })
    }

    /// Record a successful bind before the parent connects. Never replace an
    /// existing record or publish one after the socket has changed.
    pub(super) fn record(&self, binding: Binding) -> io::Result<()> {
        let bytes = serde_json::to_vec(&binding)?;
        write_file_atomically_while(
            &self.directory().join(BOUND),
            &bytes,
            &self.folder,
            ConditionalWrite::Private(None),
            || Ok(self.binding(binding.monitor)? == binding),
            |_| true,
        )
        .map_err(io::Error::other)?
        .ok_or(io::ErrorKind::InvalidData)?;
        Ok(())
    }

    fn read_binding(&self) -> io::Result<Option<(File, Binding)>> {
        self.verify()?;
        let Some((file, facts)) = self
            .folder
            .open_isolated_file(self.directory(), Path::new(BOUND))?
        else {
            return Ok(None);
        };
        self.folder.verify_private_file(self.directory(), &file)?;
        if facts.size > MAX_RECORD_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let binding: Binding = serde_json::from_reader((&file).take(MAX_RECORD_BYTES))?;
        if binding.monitor == 0
            || binding.attempt != self.attempt
            || binding.run != self.run.hold()?.identity()?
            || binding.folder != self.identity()?
            || self.observed.get_or_init(|| (facts, binding)) != &(facts, binding)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.verify_record(&file)?;
        Ok(Some((file, binding)))
    }

    fn verify_record(&self, file: &File) -> io::Result<()> {
        self.verify()?;
        self.folder
            .verify_record_target(self.directory(), Path::new(BOUND), Some(file))?;
        if file_facts_of(file)? != self.observed.get().expect("the record was read").0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    /// Wait for the successful bind, refusing another monitor or a changed
    /// socket. Propagate failures to the watch so it can restart.
    pub(super) fn ready(&self, monitor: u32) -> io::Result<bool> {
        let Some((_, binding)) = self.read_binding()? else {
            return Ok(false);
        };
        if binding != self.binding(monitor)? {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(true)
    }

    /// The watch has reaped this exact child. Cleanup runs off the executor.
    pub(crate) async fn remove(self: Arc<Self>, monitor: u32) -> io::Result<()> {
        tokio::task::spawn_blocking(move || self.retire(Some(monitor)))
            .await
            .map_err(io::Error::other)?
    }

    /// The spawn failed or was cancelled. Only an empty held reservation can go.
    pub(crate) async fn abandon(self: Arc<Self>) {
        if let Err(error) = tokio::task::spawn_blocking(move || {
            if let Err(error) = self.remove_empty() {
                warn(self.path(), &error);
            }
        })
        .await
        {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the unused crash monitor directory cleanup was interrupted"
            );
        }
    }

    /// Retire only the bound socket. The binding comes from the live child
    /// if publication failed, or from its verified private record after exit.
    /// Fail on a changed socket, directory, record or removal failure.
    pub(super) fn remove_endpoint(
        &self,
        binding: Binding,
        record: Option<&File>,
    ) -> io::Result<()> {
        self.verify()?;
        if read_unix_domain_socket_path_entry(self.path())? == SocketPathEntry::Absent {
            return Ok(());
        }
        self.folder.remove_selected_socket(
            self.directory(),
            Path::new(SOCKET),
            binding.socket,
            || match record {
                Some(file) => self.verify_record(file),
                None => self.verify(),
            },
        )
    }

    fn retire(&self, ended: Option<u32>) -> io::Result<()> {
        let Some((file, binding)) = self.read_binding()? else {
            // Only the original creator can prove ownership before bind.
            return if ended.is_some() {
                self.remove_empty()
            } else {
                Ok(())
            };
        };
        if let Some(pid) = ended {
            if pid != binding.monitor {
                return Err(io::ErrorKind::InvalidData.into());
            }
        } else if pin_running_process(binding.monitor)?.is_some() {
            return Ok(());
        }
        self.remove_endpoint(binding, Some(&file))?;
        self.folder
            .remove_regular_file_while(self.directory(), Path::new(BOUND), &file, || {
                self.verify_record(&file)?;
                Ok(true)
            })?;
        drop(file);
        self.remove_empty()
    }

    fn remove_empty(&self) -> io::Result<()> {
        self.verify()?;
        self.folder.remove_empty(self.directory())
    }

    /// Attach this attempt's path to a selection or bind failure.
    pub(crate) fn error(&self, source: io::Error) -> CrashMonitorError {
        CrashMonitorError::SocketEntry {
            path: self.path.clone(),
            source,
        }
    }
}

fn attempt_number(directory: &Path) -> Option<u32> {
    let name = directory.file_name()?.to_str()?;
    let attempt = u32::from_str_radix(name.strip_prefix('m')?, 16).ok()?;
    (name == attempt_name(attempt)).then_some(attempt)
}

fn warn(path: &Path, error: &io::Error) {
    tracing::warn!(
        path = %path.display(),
        error = error as &(dyn Error + 'static),
        "an ended crash monitor socket could not be removed"
    );
}
