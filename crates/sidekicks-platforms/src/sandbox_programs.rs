//! Optional Linux programs the provider itself finds through its process search path.
//! A distribution's server publishes its own paths, independent of the host's choices.

use std::path::PathBuf;

use crate::Spawner;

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
