//! What every call of Apple's `security` tool shares, whoever makes it: the tool's path, the one
//! runner that starts it, feeds its input and reads its output within a bound, ending it past the
//! bound, how its exit reads as the keychain's answer, the line `security -i` reads an add from,
//! and what it prints of an item (`printed_form`).
//!
//! A call blocks until the tool ends, and a prompt the person leaves open holds it only until its
//! bound.

use std::ffi::OsStr;
use std::io::{self, Read, Write as _};
use std::os::fd::{AsFd, AsRawFd as _};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};
use secrecy::zeroize::Zeroizing;
use tokio::runtime::Handle;

use super::secret_pipe::spawn_tool;
use crate::{KeychainItemRefusal, Spawner};

pub(crate) mod printed_form;

/// The keychain tool, by its full path so no `PATH` entry stands in for it.
pub(crate) const SECURITY_PROGRAM: &str = "/usr/bin/security";

/// The longest line, its newline included, `security -i` reads as one command: it reads each line
/// into a 4096-byte buffer and splits a longer one silently, so a line past this is never sent.
pub(crate) const INTERACTIVE_LINE_LIMIT: usize = 4095;

// The tool's exit for `errSecItemNotFound`: a read or a delete found no item.
const ITEM_NOT_FOUND: i32 = 44;
// The tool's exits for a keychain that cannot answer now: `errSecInteractionNotAllowed`, a locked
// keychain where no prompt can be shown, and `errSecUserCanceled`, its unlock or access prompt
// dismissed, so either way the person is told to unlock it and retry.
const KEYCHAIN_LOCKED: [i32; 2] = [36, 128];
// The tool's exits for `errSecNoDefaultKeychain` and `errSecNoSuchKeychain`: the account has no
// login keychain.
const NO_LOGIN_KEYCHAIN: [i32; 2] = [37, 50];

// How much of the tool's output a call first makes room for; an item is a few kilobytes at most.
const OUTPUT_START_CAPACITY: usize = 8 * 1024;

/// What a call of the tool answered, where it did not refuse.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ToolAnswer {
    /// The call did what it asked.
    Done,
    /// The item the call named does not exist.
    NoItem,
}

/// Which of the tool's streams a call reads to its end; the other output stream is closed.
#[derive(Clone, Copy)]
pub(crate) enum Capture {
    /// Its standard output, where a dump and a delete's or an add's words go.
    Output,
    /// Its standard error, where `find-generic-password -g` prints the password line.
    Errors,
}

/// How one run of the tool ended: its exit and the stream it was asked for, wiped when dropped.
pub(crate) struct ToolEnd {
    /// The tool's exit.
    pub(crate) status: ExitStatus,
    /// What it printed on the stream the call named.
    pub(crate) printed: Zeroizing<Vec<u8>>,
}

/// What the tool's exit `status` answers: done, no item, or the keychain's refusal.
pub(crate) fn tool_answer(status: ExitStatus) -> Result<ToolAnswer, KeychainItemRefusal> {
    match status.code() {
        Some(0) => Ok(ToolAnswer::Done),
        Some(ITEM_NOT_FOUND) => Ok(ToolAnswer::NoItem),
        Some(code) if KEYCHAIN_LOCKED.contains(&code) => Err(KeychainItemRefusal::Locked),
        Some(code) if NO_LOGIN_KEYCHAIN.contains(&code) => {
            Err(KeychainItemRefusal::NoLoginKeychain)
        }
        Some(_) | None => Err(KeychainItemRefusal::Ended(status)),
    }
}

/// The line `security -i` reads as `add-generic-password` with `options`, then
/// `-a "<account>" -s "<service>" -X "<hex>"` and a newline, each name quoted with `\` and `"`
/// escaped; `None` when it would run past [`INTERACTIVE_LINE_LIMIT`]. Fails with
/// [`KeychainItemRefusal::UnwritableName`] when a name holds a line break or a NUL.
pub(crate) fn add_line(
    options: &[&str],
    service: &str,
    account: &str,
    hex: &str,
) -> Result<Option<Zeroizing<Vec<u8>>>, KeychainItemRefusal> {
    if [service, account]
        .iter()
        .any(|name| name.contains(['\n', '\0']))
    {
        return Err(KeychainItemRefusal::UnwritableName);
    }
    let options_length: usize = options.iter().map(|option| option.len() + 1).sum();
    // Room for the words, each name doubled by escapes, and the hex, so the line never moves.
    let capacity = 64 + options_length + 2 * (service.len() + account.len()) + hex.len();
    let mut line = Zeroizing::new(Vec::with_capacity(capacity));
    line.extend_from_slice(b"add-generic-password");
    for option in options {
        line.push(b' ');
        line.extend_from_slice(option.as_bytes());
    }
    line.extend_from_slice(b" -a ");
    push_quoted(&mut line, account);
    line.extend_from_slice(b" -s ");
    push_quoted(&mut line, service);
    line.extend_from_slice(b" -X \"");
    line.extend_from_slice(hex.as_bytes());
    line.extend_from_slice(b"\"\n");
    Ok((line.len() <= INTERACTIVE_LINE_LIMIT).then_some(line))
}

/// Run the tool directly or on the daemon's spawner. One deadline covers queueing,
/// starting, both pipes and exit. Fail with Unanswered on timeout or Unreachable on
/// an operating system failure. Keep the caller's turn until the child is reaped.
pub(crate) fn run_tool(
    spawner: Option<&Spawner>,
    program: &Path,
    arguments: &[&OsStr],
    line: Option<&[u8]>,
    capture: Capture,
    deadline: Instant,
) -> Result<ToolEnd, KeychainItemRefusal> {
    let piped_if = |is_piped: bool| {
        if is_piped {
            Stdio::piped()
        } else {
            Stdio::null()
        }
    };
    let mut command = Command::new(program);
    command
        .args(arguments)
        .stdin(piped_if(line.is_some()))
        .stdout(piped_if(matches!(capture, Capture::Output)))
        .stderr(piped_if(matches!(capture, Capture::Errors)));
    let run = || -> io::Result<ToolEnd> {
        remaining(deadline)?;
        let start = move || spawn_tool(command, Some(deadline));
        let mut child = match spawner {
            Some(spawner) => Handle::current().block_on(spawner.run(start))??,
            None => start()?,
        };
        let answer = finish(&mut child, line, capture, deadline);
        if answer.is_err() {
            end_child(&mut child);
        }
        answer
    };
    run().map_err(|error| {
        if error.kind() == io::ErrorKind::TimedOut {
            KeychainItemRefusal::Unanswered
        } else {
            KeychainItemRefusal::Unreachable(error)
        }
    })
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|time| !time.is_zero())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

// EOF may precede exit, and a descendant may keep a pipe open after the tool exits.
// A failure in either stream ends the run without waiting for the other side.
fn finish(
    child: &mut Child,
    line: Option<&[u8]>,
    capture: Capture,
    deadline: Instant,
) -> io::Result<ToolEnd> {
    if let (Some(mut input), Some(mut bytes)) = (child.stdin.take(), line) {
        nonblocking(&input)?;
        while !bytes.is_empty() {
            let sent = transfer(&mut input, EventFilter::EVFILT_WRITE, deadline, |pipe| {
                pipe.write(bytes)
            })?;
            if sent == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            bytes = &bytes[sent..];
        }
    }
    let printed = match capture {
        Capture::Output => read_wiped(child.stdout.take().expect("the output is piped"), deadline)?,
        Capture::Errors => {
            read_wiped(child.stderr.take().expect("the errors are piped"), deadline)?
        }
    };
    if !crate::wait_for_exit(child.id(), Some(remaining(deadline)?))? {
        return Err(io::ErrorKind::TimedOut.into());
    }
    let status = child.wait()?;
    remaining(deadline)?;
    Ok(ToolEnd { status, printed })
}

fn nonblocking(pipe: &impl AsFd) -> io::Result<()> {
    fcntl(pipe, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).map_err(io::Error::from)?;
    Ok(())
}

// Never leave a blocking pipe operation on a detached thread. A readiness
// notification permits one more attempt within the same deadline.
fn transfer<P: AsFd>(
    pipe: &mut P,
    filter: EventFilter,
    deadline: Instant,
    mut operation: impl FnMut(&mut P) -> io::Result<usize>,
) -> io::Result<usize> {
    loop {
        remaining(deadline)?;
        match operation(pipe) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            answer => return answer,
        }
        let queue = Kqueue::new().map_err(io::Error::from)?;
        let event = KEvent::new(
            usize::try_from(pipe.as_fd().as_raw_fd()).map_err(io::Error::other)?,
            filter,
            EvFlags::EV_ADD | EvFlags::EV_ONESHOT,
            FilterFlag::empty(),
            0,
            0,
        );
        queue
            .kevent(&[event], &mut [], None)
            .map_err(io::Error::from)?;
        let budget = remaining(deadline)?;
        let timeout = libc::timespec {
            tv_sec: libc::time_t::try_from(budget.as_secs()).unwrap_or(libc::time_t::MAX),
            tv_nsec: libc::c_long::from(budget.subsec_nanos()),
        };
        match queue.kevent(&[], &mut [event], Some(timeout)) {
            Ok(0) => return Err(io::ErrorKind::TimedOut.into()),
            Ok(_) | Err(nix::errno::Errno::EINTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

// A failed signal does not release ownership of an unreaped child.
fn end_child(child: &mut Child) {
    if let Err(error) = child.kill() {
        tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "the keychain tool could not be ended"
        );
    }
    if let Err(error) = child.wait() {
        tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "the keychain tool could not be reaped"
        );
    }
}

// Reads `reader` to its end into a buffer wiped when dropped; a full buffer is copied into one of
// twice its size and wiped, so no copy of the output is left behind in freed memory.
fn read_wiped(mut reader: impl Read + AsFd, deadline: Instant) -> io::Result<Zeroizing<Vec<u8>>> {
    nonblocking(&reader)?;
    let mut held = Zeroizing::new(Vec::with_capacity(OUTPUT_START_CAPACITY));
    loop {
        if held.len() == held.capacity() {
            let mut larger = Zeroizing::new(Vec::with_capacity(held.capacity() * 2));
            larger.extend_from_slice(&held);
            held = larger;
        }
        let filled = held.len();
        let capacity = held.capacity();
        held.resize(capacity, 0);
        let read = transfer(&mut reader, EventFilter::EVFILT_READ, deadline, |pipe| {
            pipe.read(&mut held[filled..])
        })?;
        held.truncate(filled + read);
        if read == 0 {
            return Ok(held);
        }
    }
}

// Appends `name` in double quotes, a `\` before each `\` and `"`, as the tool's line reader
// unquotes it.
fn push_quoted(line: &mut Vec<u8>, name: &str) {
    line.push(b'"');
    for byte in name.bytes() {
        if matches!(byte, b'\\' | b'"') {
            line.push(b'\\');
        }
        line.push(byte);
    }
    line.push(b'"');
}
