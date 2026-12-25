//! What a process started with, its arguments and its environment, as Linux shows them under
//! `/proc`.

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;

use crate::linux::read_process_file;
use crate::process::start::ProcessImage;
use crate::{PinnedProcess, ProcessStart};

/// Gets a metadata handle to the executable mapped in the pinned process, even after unlink.
/// Returns `None` when the process was reaped and the native error when the link cannot be opened.
pub(crate) fn open_process_image(process: &PinnedProcess) -> io::Result<Option<ProcessImage>> {
    let executable = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(format!("/proc/{}/exe", process.id()))?;
    Ok(process.holds_id()?.then_some(ProcessImage {
        executable,
        path: None,
    }))
}

/// The arguments and environment process `process_id` started with, bytes that are not UTF-8 read
/// lossily; `None` when the system refuses the read because the process ended or another user runs
/// it, and when it shows no arguments: a process its parent just started, whose exec has not yet
/// set them, as the parent can see once its own wait on the start returns, or a kernel thread.
/// Blocks on the reads; fails with the system's error on any other refusal.
pub fn read_process_start(process_id: u32) -> io::Result<Option<ProcessStart>> {
    let Some(arguments) = read_arguments(process_id)? else {
        return Ok(None);
    };
    let Some(environment) = decode_entries(read_process_file(process_id, "environ"))? else {
        return Ok(None);
    };
    Ok(Some(ProcessStart {
        arguments,
        environment,
    }))
}

/// The process's arguments alone, with the same absence and refusal semantics as its full start.
pub(crate) fn read_arguments(process_id: u32) -> io::Result<Option<Vec<String>>> {
    decode_entries(read_command_line(process_id))
}

/// Compares every argument byte for byte, including the program name. Returns `None` when the
/// pinned process has ended or has no command line, and propagates access and read errors.
pub(crate) fn matches_process_arguments(
    process: &PinnedProcess,
    expected: &[&OsStr],
) -> io::Result<Option<bool>> {
    let Some(bytes) = read_command_line(process.id())? else {
        return Ok(None);
    };
    if !process.holds_id()? {
        return Ok(None);
    }
    let matches = entries(&bytes).eq(expected.iter().map(|word| word.as_bytes()));
    Ok(Some(matches))
}

fn read_command_line(process_id: u32) -> io::Result<Option<Vec<u8>>> {
    Ok(read_process_file(process_id, "cmdline")?.filter(|bytes| !bytes.is_empty()))
}

// An inspection may skip another user's process, but a command-line match must report a refusal.
fn decode_entries(read: io::Result<Option<Vec<u8>>>) -> io::Result<Option<Vec<String>>> {
    let bytes = match read {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(error) if error.raw_os_error() == Some(libc::EACCES) => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(Some(
        entries(&bytes)
            .map(|entry| String::from_utf8_lossy(entry).into_owned())
            .collect(),
    ))
}

fn entries(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split_inclusive(|byte| *byte == 0)
        .map(|entry| entry.strip_suffix(&[0]).unwrap_or(entry))
}
