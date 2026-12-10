//! What a failed file, process or socket call on macOS and Linux means, read from its system error
//! code: out of open files, a busy entry, a volume with no hard links, a link the system refuses, a
//! rename a held file stops, a link that loops, a name the file system cannot hold, a signal that
//! found no process, an address family the system has turned off.

use std::io::{self, ErrorKind};

/// Whether `error` says the process or the system is out of open files (`EMFILE`, `ENFILE`).
pub fn is_out_of_open_files(error: &io::Error) -> bool {
    error
        .raw_os_error()
        .is_some_and(|code| code == libc::EMFILE || code == libc::ENFILE)
}

/// Whether `error` says a path ran through more links than the system follows, a loop among
/// them (`ELOOP`), which std reads as a kind that is not yet stable.
pub fn is_link_loop(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ELOOP)
}

/// Whether `error` says the system refused a name whose bytes its file system cannot hold
/// (`EILSEQ`), as APFS refuses a name that is not UTF-8.
#[cfg(any(test, feature = "test-support"))]
pub fn is_illegal_byte_sequence(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::EILSEQ)
}

/// Whether `error`, from opening a socket, says the system does not support its address family
/// (`EAFNOSUPPORT`), as Linux answers for IPv6 booted with it off.
pub(crate) fn is_address_family_unsupported(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::EAFNOSUPPORT)
}

/// Whether `error` says the entry is busy (`EBUSY`).
pub fn is_resource_busy(error: &io::Error) -> bool {
    error.kind() == ErrorKind::ResourceBusy
}

/// Whether `error`, from hard-linking a regular file the caller made, says the volume makes no hard
/// links: macOS's exFAT answers `ENOTSUP`, which std leaves unmapped, and Linux's FAT and exFAT
/// answer `EPERM`, which for a file its owner links means the file system has no links at all.
pub fn is_hard_link_unsupported(error: &io::Error) -> bool {
    // Linux gives both names one value; each is compared, never matched, so neither goes unread.
    error.raw_os_error().is_some_and(|code| {
        code == libc::ENOTSUP
            || code == libc::EOPNOTSUPP
            || (cfg!(target_os = "linux") && code == libc::EPERM)
    })
}

/// Whether `error`, from making a symbolic link, says the system refuses this process links: never
/// on macOS and Linux, where any process makes one.
pub fn is_link_refusal(_error: &io::Error) -> bool {
    false
}

/// Whether `error` says a rename was refused because a program holds a file under it open; a
/// permission refusal is itself on macOS and Linux, so only a busy entry counts.
pub fn is_held_file_error(error: &io::Error) -> bool {
    is_resource_busy(error)
}
