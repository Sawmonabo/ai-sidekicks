//! Private files published in the running service's folder.
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use super::{AtomicWriteError, Publishing};
use crate::regular_write::{WritePermissions, write_regular_file};
use crate::{DaemonRunFolder, HeldFolder, RegularFileChange};

/// A private run-folder publication. A stop in progress uses the status name
/// without waiting for disk flushes at each step.
#[derive(Clone, Copy)]
pub enum RunFile {
    /// The token of the bound gateway.
    Token,
    /// A failure that clients can read after the service exits.
    Status,
    /// Progress that matters only while the service lives.
    Stopping,
    /// The last deliberate stop, observed by already running desktop clients.
    ManualStop,
    /// The bound socket of the terminal bridge.
    BridgeAddress,
    /// The Windows CLI used to reach the service from a distribution.
    BridgeProgram,
    /// Display history for the next start after a requested restart.
    TerminalHistory,
}

/// A published record awaiting the directory flush. Keep the bridge address
/// open across the rename until the listener can take ownership of it.
pub struct RunFilePublication {
    parent: HeldFolder,
    address: Option<File>,
}

/// The address entry owned by one terminal listener. Drop removes only that
/// unchanged entry, with its file held open to prevent identity reuse.
pub struct PublishedAddress {
    run: DaemonRunFolder,
    parent: HeldFolder,
    file: File,
    facts: crate::FileFacts,
}

impl RunFile {
    /// The direct child name shared by publication and discovery.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Token => DaemonRunFolder::TOKEN_FILE_NAME,
            Self::Status | Self::Stopping => DaemonRunFolder::STATUS_FILE_NAME,
            Self::ManualStop => "manual-stop",
            Self::TerminalHistory => "terminal-history",
            Self::BridgeAddress => "bridge.address",
            Self::BridgeProgram => "bridge.program",
        }
    }

    /// The destination in this instance's run folder.
    pub fn path(self, run: &DaemonRunFolder) -> PathBuf {
        run.folder_path.join(self.name())
    }

    /// Stage with private access before writing, then replace the name atomically.
    /// Return a publication when a directory flush is due. Refuse an unsafe
    /// or displaced destination, a competing writer or a filesystem failure.
    pub fn replace(
        self,
        run: &DaemonRunFolder,
        contents: &[u8],
    ) -> Result<Option<RunFilePublication>, AtomicWriteError> {
        self.replace_while(run, contents, || Ok(true))
    }

    /// As in [Self::replace], but skip a superseded record before the final rename.
    pub fn replace_while(
        self,
        run: &DaemonRunFolder,
        contents: &[u8],
        current: impl FnOnce() -> io::Result<bool>,
    ) -> Result<Option<RunFilePublication>, AtomicWriteError> {
        self.write_while(run, |file| file.write_all(contents), current)
    }

    /// Stream a private record through the same staging and final identity checks as [Self::replace_while].
    pub fn write_while(
        self,
        run: &DaemonRunFolder,
        write: impl FnOnce(&mut File) -> io::Result<()>,
        current: impl FnOnce() -> io::Result<bool>,
    ) -> Result<Option<RunFilePublication>, AtomicWriteError> {
        let parent = run
            .hold_private_if_present()
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let target = self.path(run);
        let name = Path::new(self.name());
        let selected = parent.open_isolated_file(&run.folder_path, name)?;
        let original = if let Some((file, facts)) = &selected {
            run.verify_file(&parent, &target, file)?;
            let hold = Publishing::take(file)?
                .ok_or_else(|| io::Error::from(io::ErrorKind::WouldBlock))?;
            if hold.facts != *facts {
                return Err(io::Error::from(io::ErrorKind::InvalidData).into());
            }
            Some(hold)
        } else {
            None
        };
        let permissions = WritePermissions::RunFile(self);
        let mut address = None;
        let mut superseded = false;
        let written = write_regular_file(
            &run.folder_path,
            name,
            permissions,
            Some(&parent),
            |file| {
                if matches!(self, Self::BridgeAddress) {
                    address = Some(file.try_clone()?);
                }
                write(file)
            },
            || {
                run.verify_parent(&parent)?;
                Ok(if original.is_some() {
                    RegularFileChange::Replace
                } else {
                    RegularFileChange::Create
                })
            },
            |_| {
                if let Some(hold) = &original {
                    run.verify_file(&parent, &target, hold.file)?;
                    if !hold.permits(&target)? {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                }
                superseded = !current()?;
                Ok(!superseded)
            },
        )?;
        if superseded {
            return Ok(None);
        }
        if !written {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
        }
        Ok(permissions
            .should_flush()
            .then_some(RunFilePublication { parent, address }))
    }
}

impl RunFilePublication {
    /// Confirm the listener's address if present, then flush the selected folder.
    /// Fail on displacement or I/O error, removing only a confirmed address.
    pub fn finish(self, run: &DaemonRunFolder) -> io::Result<Option<PublishedAddress>> {
        let Some(stage) = self.address else {
            self.parent.flush(&run.folder_path)?;
            return Ok(None);
        };
        let address = RunFile::BridgeAddress;
        let (file, facts) = self
            .parent
            .open_isolated_file(&run.folder_path, Path::new(address.name()))?
            .ok_or(io::ErrorKind::NotFound)?;
        if facts.identity != crate::open_file_identity(&stage)? {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // Windows can settle a file's write time when the last writer closes.
        drop(stage);
        run.verify_file(&self.parent, &address.path(run), &file)?;
        let facts = crate::file_facts_of(&file)?;
        let owned = PublishedAddress {
            run: run.clone(),
            parent: self.parent,
            file,
            facts,
        };
        owned.parent.flush(&run.folder_path)?;
        Ok(Some(owned))
    }
}

impl Drop for PublishedAddress {
    fn drop(&mut self) {
        if let Err(error) = self.run.remove_selected_file(
            &self.parent,
            &RunFile::BridgeAddress.path(&self.run),
            &self.file,
            self.facts,
        ) && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "the terminal address could not be removed"
            );
        }
    }
}
