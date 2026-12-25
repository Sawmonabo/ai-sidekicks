//! The process number a helper sees from inside its sandbox, resolved by its caller.

#[cfg(not(target_os = "linux"))]
use std::io;

#[cfg(not(target_os = "linux"))]
use crate::{PinnedProcess, TerminalMasterReading, pin_process_for_inspection};

/// A helper's process number and the namespace that assigned it. A match locates a process
/// for inspection and does not vouch for its identity.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct ProcessClaim {
    /// The number reported by the helper.
    pub(crate) id: u32,
    /// The inode of the PID namespace reporting this number.
    #[cfg(target_os = "linux")]
    pub(crate) namespace: u64,
}

#[cfg(not(target_os = "linux"))]
impl ProcessClaim {
    /// Names a process in this process's numbering.
    pub fn local(id: u32) -> io::Result<Self> {
        Ok(Self { id })
    }

    /// Pins the named process for inspection, returning no process if it is gone or hidden.
    pub fn pin(self) -> io::Result<Option<PinnedProcess>> {
        pin_process_for_inspection(self.id)
    }

    /// The reported terminal uses the same numbering as the process that is reading it.
    pub fn translate_terminal(
        self,
        master: TerminalMasterReading,
    ) -> io::Result<Option<TerminalMasterReading>> {
        Ok(Some(master))
    }
}
