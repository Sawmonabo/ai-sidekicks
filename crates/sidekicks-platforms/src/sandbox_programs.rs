//! Optional Linux programs the provider itself finds through its process search path.
//! A distribution's server publishes its own paths, independent of the host's choices.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
pub use crate::linux::command_prefix::{PrefixInput, prefix_isolation, wait_for_prefix};
use crate::{HeldFolder, Spawner};

/// Creates an isolated entry inside the channel's held requests directory on the
/// machine that owns it. A missing implementation is never an unprotected fallback.
pub fn install_command_prefix(
    held: &HeldFolder,
    directory: &Path,
    wrapper: &Path,
    marker: &str,
    channel: [(&str, &OsStr); 2],
) -> io::Result<Option<PathBuf>> {
    #[cfg(target_os = "linux")]
    {
        crate::linux::command_prefix::install(held, directory, wrapper, marker, channel).map(Some)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (held, directory, wrapper, marker, channel);
        Ok(None)
    }
}

/// A pin can still name an unreaped process. Check its exit event before publishing
/// a prefix decision. An unsupported platform cannot prove a live prefix.
pub fn prefix_process_alive(process: &crate::PinnedProcess) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        process
            .wait_for_exit(std::time::Duration::ZERO)
            .map(|ended| !ended)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = process;
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// A server prefix cannot be started on this host.
#[cfg(not(target_os = "linux"))]
pub fn wait_for_prefix(_: u32, _: &crate::PinnedProcess) -> io::Result<bool> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(target_os = "linux"))]
/// No protected launch entry on this host. WSL uses the distribution's own entry.
pub enum PrefixInput {}

#[cfg(not(target_os = "linux"))]
impl PrefixInput {
    /// Reject a request to read input without a supported entry.
    pub fn take() -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// The original command, where a trusted entry could hand one over.
    pub fn line(&self) -> &OsStr {
        match *self {}
    }

    /// No authenticated prefix input on this host.
    pub fn inspect<T>(&self, _: impl FnOnce(&[u8], Option<u32>) -> T) -> Option<T> {
        match *self {}
    }

    /// Put the startup frame on an isolated helper's input stream.
    pub fn forward(self, _: &mut std::process::Command) -> io::Result<()> {
        match self {}
    }

    /// A protected input cannot reach this host.
    pub fn receive() -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Values to restore only on an authorized child.
    pub fn environment(&self) -> std::iter::Empty<(&OsStr, &OsStr)> {
        match *self {}
    }
}

/// The process relationship the owning machine actually established.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrefixIsolation {
    /// The command runs under distinct user, PID and mount namespaces.
    Isolated,
    /// The original provider launched this party directly or through the system shell.
    ProviderChild,
    /// The isolation or the precise launch relationship could not be established.
    Unknown,
}

#[cfg(not(target_os = "linux"))]
/// No positive isolation or process-lineage proof on this host.
pub fn prefix_isolation(_: &crate::PinnedProcess, _: &crate::PinnedProcess) -> PrefixIsolation {
    PrefixIsolation::Unknown
}

/// Programs a command sandbox can use when absent from the person's search path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SandboxProgram {
    /// Relays connections through the sandbox's proxy.
    Socat,
    /// Creates the namespaces a Linux sandbox requests.
    Bubblewrap,
}

/// The target's packaged copy and the notices that travel with it.
pub struct Package {
    /// Upstream version used for the installation directory.
    pub version: &'static str,
    /// Compressed executable for this machine.
    pub gzip: &'static [u8],
    /// SHA-256 of the uncompressed executable.
    pub sha256: &'static str,
    /// File names and contents of the notices kept beside the executable.
    pub notices: &'static [(&'static str, &'static [u8])],
}

impl SandboxProgram {
    /// The executable name the provider looks up.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Socat => "socat",
            Self::Bubblewrap => "bwrap",
        }
    }

    /// The packaged fallback if usable here. A distribution profile can make only the
    /// administrator's copy eligible to create namespaces. Report inspection failures.
    pub fn package(self) -> std::io::Result<Option<Package>> {
        #[cfg(target_os = "linux")]
        {
            crate::linux::sandbox_programs::package(self)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Ok(None)
        }
    }
}

impl Spawner {
    /// Records successful installations once for all children of this daemon.
    pub fn publish_sandbox_programs(&self, installed: Vec<(SandboxProgram, PathBuf)>) {
        self.sandbox_programs
            .set(installed)
            .expect("published once at startup");
    }

    /// The verified directories in this driver's declaration order.
    pub fn sandbox_program_folders(&self, needs: &[SandboxProgram]) -> Vec<PathBuf> {
        let Some(installed) = self.sandbox_programs.get() else {
            return Vec::new();
        };
        needs
            .iter()
            .filter_map(|program| {
                let (_, folder) = installed.iter().find(|(name, _)| name == program)?;
                Some(folder.clone())
            })
            .collect()
    }
}
