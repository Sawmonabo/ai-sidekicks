//! Locate a sandboxed helper by its PID namespace and the number it sees there.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt as _;

use crate::linux::{is_gone, read_process_file};
use crate::{PinnedProcess, ProcessClaim, TerminalMasterReading, pin_process_for_inspection};

impl ProcessClaim {
    /// Names a process in this process's namespace. Fails if the namespace cannot be read.
    pub fn local(id: u32) -> io::Result<Self> {
        Ok(Self {
            id,
            namespace: fs::metadata("/proc/self/ns/pid")?.ino(),
        })
    }

    /// Pins the claimed process for inspection, rechecking its namespace and number after the
    /// pin. Returns no process if it is gone or hidden, and fails on other system errors.
    pub fn pin(self) -> io::Result<Option<PinnedProcess>> {
        if self.namespace == Self::local(self.id)?.namespace {
            return pin_process_for_inspection(self.id);
        }
        let mut found = None;
        self.visit(|id, status| {
            if self.is_match(status)
                && let Some(process) = pin_process_for_inspection(id)?
                && let Some(status) = self.status(id)?
                && self.is_match(&String::from_utf8_lossy(&status))
                && process.record()?.is_some()
            {
                found = Some(process);
            }
            Ok(found.is_some())
        })?;
        Ok(found)
    }

    /// Translates a helper's terminal ids into this namespace's numbering. Returns no reading
    /// once the group has no visible member and fails on system errors.
    pub fn translate_terminal(
        self,
        mut master: TerminalMasterReading,
    ) -> io::Result<Option<TerminalMasterReading>> {
        if self.namespace == Self::local(self.id)?.namespace {
            return Ok(Some(master));
        }
        // The leaders may have exited. A foreground member still names both groups.
        let mut translated = None;
        self.visit(|_, status| {
            if let Some((session, local_session)) = numbers(status, "NSsid:")
                && let Some((group, local_group)) = numbers(status, "NSpgid:")
                && local_session == master.session_leader
                && local_group == master.foreground_group
            {
                master.session_leader = session;
                master.foreground_group = group;
                translated = Some(master);
            }
            Ok(translated.is_some())
        })?;
        Ok(translated)
    }

    fn is_match(self, status: &str) -> bool {
        numbers(status, "NSpid:").is_some_and(|(_, local)| local == self.id)
    }

    fn visit(self, mut visit: impl FnMut(u32, &str) -> io::Result<bool>) -> io::Result<()> {
        for entry in fs::read_dir("/proc")? {
            if let Some(id) = entry?
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
                && let Some(status) = self.status(id)?
                && visit(id, &String::from_utf8_lossy(&status))?
            {
                break;
            }
        }
        Ok(())
    }

    fn status(self, id: u32) -> io::Result<Option<Vec<u8>>> {
        match fs::metadata(format!("/proc/{id}/ns/pid")) {
            Ok(namespace) if namespace.ino() == self.namespace => {
                match read_process_file(id, "status") {
                    Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(None),
                    result => result,
                }
            }
            Ok(_) => Ok(None),
            Err(error) if is_gone(&error) || error.kind() == io::ErrorKind::PermissionDenied => {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

fn numbers(status: &str, field: &str) -> Option<(u32, u32)> {
    let row = status.lines().find_map(|line| line.strip_prefix(field))?;
    let mut ids = row.split_ascii_whitespace();
    Some((ids.next()?.parse().ok()?, ids.next_back()?.parse().ok()?))
}
