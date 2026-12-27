//! Install the channel entry and open its sealed handoff after the party-key restart.
//! The static entry owns the binary layout. No dynamic program inherits entry settings.

use std::ffi::OsStr;
use std::io::{self, IoSliceMut, Read, Write};
use std::os::fd::{AsFd as _, AsRawFd as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use nix::fcntl::{FcntlArg, SealFlag, fcntl};
use nix::sys::socket::{
    ControlMessageOwned, MsgFlags, SockType, UnixCredentials, getsockopt, recvmsg, sockopt,
};
use nix::unistd::getuid;
use rustix::io::ioctl_fionread;
use secrecy::{ExposeSecret as _, ExposeSecretMut as _, SecretBox};

use crate::linux::caller_process::{read_parent_id, socket_peer};
use crate::linux::sandbox_programs::command_prefix;
use crate::linux::shell_start_confirmation::check_confirming_writer;
use crate::posix::secret_pipe::inherited_file;
use crate::posix::shell_start_confirmation::WriterCheck;
use crate::sandbox_programs::PrefixIsolation;
use crate::{HeldFolder, PinnedProcess, RegularFileChange, ReplacementMode, pin_running_process};

const INPUT_LIMIT: usize = 2 * 1024 * 1024;
const INPUT: i32 = 3;
const HEADER: usize = size_of::<u32>();

/// Publish the verified executable last, in the original daemon-only directory.
pub(crate) fn install(
    held: &HeldFolder,
    directory: &Path,
    wrapper: &Path,
    marker: &str,
    channel: [(&str, &OsStr); 2],
) -> io::Result<PathBuf> {
    let image = std::env::current_exe()?;
    let running = std::fs::metadata("/proc/self/exe")?;
    for path in [image.as_path(), wrapper] {
        let metadata = std::fs::metadata(path)?;
        if !path.is_absolute() || (metadata.dev(), metadata.ino()) != (running.dev(), running.ino())
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    let mut start = running.dev().to_ne_bytes().to_vec();
    start.extend(running.ino().to_ne_bytes());
    for value in [image.as_os_str(), wrapper.as_os_str(), OsStr::new(marker)] {
        put_field(&mut start, value)?;
    }
    for (name, value) in channel {
        start.extend(name.as_bytes());
        start.push(b'=');
        put_field(&mut start, value)?;
    }
    if start.len() > 4 * libc::PATH_MAX as usize {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let prefix = command_prefix()?;
    let (notice, license) = super::sandbox_programs::MUSL;
    for (name, mode, bytes) in [
        (notice, 0o400, license),
        ("start", 0o400, start.as_slice()),
        ("prefix", 0o500, prefix),
    ] {
        if !held.write_regular_file_while(
            directory,
            Path::new(name),
            ReplacementMode::Exact(mode),
            |file| file.write_all(bytes),
            || Ok(RegularFileChange::Create),
        )? {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
    }
    Ok(directory.join("prefix"))
}

fn put_field(start: &mut Vec<u8>, field: &OsStr) -> io::Result<()> {
    if field.is_empty() || field.as_bytes().contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    start.extend(field.as_bytes());
    start.push(0);
    Ok(())
}

/// Original input to a protected command, never consulted for channel or launcher settings.
pub struct PrefixInput {
    bytes: SecretBox<[u8]>,
    line_end: usize,
}

impl PrefixInput {
    /// Secure the descriptor across further execs before examining the sealed contents.
    pub fn take() -> io::Result<Self> {
        let file = inherited_file(INPUT)?;
        let required = SealFlag::F_SEAL_SEAL
            | SealFlag::F_SEAL_WRITE
            | SealFlag::F_SEAL_GROW
            | SealFlag::F_SEAL_SHRINK;
        let seals = fcntl(&file, FcntlArg::F_GET_SEALS).map_err(io::Error::from)?;
        let info = file.metadata()?;
        if !info.is_file()
            || info.nlink() != 0
            || info.mode() & 0o777 != 0
            || !SealFlag::from_bits_retain(seals).contains(required)
            || info.len() > INPUT_LIMIT as u64
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut bytes = SecretBox::new(vec![0_u8; info.len() as usize].into_boxed_slice());
        file.read_exact_at(bytes.expose_secret_mut(), 0)?;
        Self::parse(bytes)
    }

    /// Inspect one bounded envelope without consuming input. Report a sender only
    /// when its credentials match the creator. Unattributed bytes carry no authority.
    pub fn inspect<T>(&self, parse: impl FnOnce(&[u8], Option<u32>) -> T) -> Option<T> {
        let input = UnixStream::from(io::stdin().as_fd().try_clone_to_owned().ok()?);
        if getsockopt(&input, sockopt::SockType).ok()? != SockType::Stream
            || !getsockopt(&input, sockopt::PassCred).ok()?
            || !input.local_addr().ok()?.is_unnamed()
        {
            return None;
        }
        let creator = socket_peer(&input).ok()??;
        check_confirming_writer(&input, creator.id(), WriterCheck::Daemon).ok()?;
        let mut poll = libc::pollfd {
            fd: input.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: the descriptor is held for the complete call and poll is writable.
        if unsafe { libc::poll(&raw mut poll, 1, 200) } != 1 {
            return None;
        }
        let mut envelope = SecretBox::new(vec![0_u8; 128 * 1024 + 1].into_boxed_slice());
        let bytes = envelope.expose_secret_mut();
        // Linux stops a credentialled stream read at a sender change. Require all
        // queued bytes in that one read. Data queued before SO_PASSCRED may have
        // no writer PID, even when the socket itself has a known creator.
        let (read, writer) = {
            let mut messages = nix::cmsg_space!(UnixCredentials);
            let mut buffer = [IoSliceMut::new(bytes)];
            let peek = recvmsg::<()>(
                input.as_raw_fd(),
                &mut buffer,
                Some(&mut messages),
                MsgFlags::MSG_DONTWAIT | MsgFlags::MSG_PEEK | MsgFlags::MSG_CMSG_CLOEXEC,
            )
            .ok()?;
            let mut headers = peek.cmsgs().ok()?;
            let writer = match headers.next() {
                Some(ControlMessageOwned::ScmCredentials(writer))
                    if writer.uid() == getuid().as_raw()
                        && u32::try_from(writer.pid()).ok() == Some(creator.id()) =>
                {
                    Some(creator.id())
                }
                _ => None,
            };
            if headers.next().is_some()
                || peek
                    .flags
                    .intersects(MsgFlags::MSG_TRUNC | MsgFlags::MSG_CTRUNC)
                || peek.bytes as u64 != ioctl_fionread(&input).ok()?
            {
                return None;
            }
            (peek.bytes, writer)
        };
        if read == 0 || read == bytes.len() || !creator.holds_id().ok()? {
            return None;
        }
        Some(parse(&bytes[..read], writer))
    }

    /// Put the complete private startup frame on the isolated helper's input stream.
    fn send(&self, target: &mut impl Write) -> io::Result<()> {
        let bytes = self.bytes.expose_secret();
        target.write_all(&(bytes.len() as u32).to_ne_bytes())?;
        target.write_all(bytes)
    }

    /// Keep the wrapper between the launcher and provider. Give the sandbox no inherited
    /// entry environment. The original tool stream follows one complete startup frame.
    pub fn forward(self, command: &mut Command) -> io::Result<()> {
        let (input, mut writer) = io::pipe()?;
        let parent = std::process::id();
        command.stdin(input);
        // SAFETY: arm_parent_death is async-signal-safe, uses no locks and allocates nothing.
        unsafe {
            command.pre_exec(move || crate::posix::shell_start::arm_parent_death(parent));
        }
        std::thread::Builder::new().spawn(move || {
            if self.send(&mut writer).is_ok() {
                drop(self);
                // A closed reader or an aborted write closes the stream to the child.
                let _ = io::copy(&mut io::stdin().lock(), &mut writer);
            }
        })?;
        Ok(())
    }

    /// Consume just the startup frame. An unbuffered duplicate ensures no protocol bytes
    /// following it are lost when the final target replaces the helper.
    pub fn receive() -> io::Result<Self> {
        let mut source = std::fs::File::from(io::stdin().as_fd().try_clone_to_owned()?);
        let mut header = [0; HEADER];
        source.read_exact(&mut header)?;
        let length = u32::from_ne_bytes(header) as usize;
        if length > INPUT_LIMIT {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = SecretBox::new(vec![0_u8; length].into_boxed_slice());
        source.read_exact(bytes.expose_secret_mut())?;
        Self::parse(bytes)
    }

    fn parse(bytes: SecretBox<[u8]>) -> io::Result<Self> {
        let data = bytes.expose_secret();
        // The shared prefix takes one complete command. Never concatenate extra words.
        if !data.starts_with(&1_u32.to_ne_bytes()) || data.last() != Some(&0) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let length = data[HEADER..]
            .iter()
            .position(|byte| *byte == 0)
            .filter(|length| *length > 0)
            .ok_or(io::ErrorKind::InvalidData)?;
        let input = Self {
            bytes,
            line_end: HEADER + length,
        };
        for field in input.fields() {
            if !matches!(field.iter().position(|byte| *byte == b'='), Some(1..)) {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        Ok(input)
    }

    fn fields(&self) -> impl Iterator<Item = &[u8]> {
        self.bytes.expose_secret()[self.line_end + 1..]
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
    }

    /// The complete original command, excluding the private environment.
    pub fn line(&self) -> &OsStr {
        OsStr::from_bytes(&self.bytes.expose_secret()[HEADER..self.line_end])
    }

    /// Values to restore only on the authorized native target or inside the sandbox.
    pub fn environment(&self) -> impl Iterator<Item = (&OsStr, &OsStr)> {
        self.fields().map(|entry| {
            let index = entry
                .iter()
                .position(|byte| *byte == b'=')
                .expect("validated field");
            (
                OsStr::from_bytes(&entry[..index]),
                OsStr::from_bytes(&entry[index + 1..]),
            )
        })
    }
}

/// Wait for the unreaped child while the process owning its sandbox lease is
/// alive. False means the owner died. Both events use the original descriptors,
/// including if an idle server never reads stdin.
pub fn wait_for_prefix(child: u32, owner: &PinnedProcess) -> io::Result<bool> {
    let child = crate::pin_child_process(child)?;
    let mut descriptors = [&child, owner].map(|process| libc::pollfd {
        fd: process.descriptor.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    });
    loop {
        // SAFETY: both process pins outlive the wait and the array is writable.
        let ready = unsafe { libc::poll(descriptors.as_mut_ptr(), 2, -1) };
        if ready > 0 {
            return Ok(descriptors[1].revents == 0 && descriptors[0].revents & libc::POLLIN != 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Check the host's view of an admitted descendant. A partially observed namespace
/// change is insufficient. Direct launch evidence also needs separate input proof.
pub fn prefix_isolation(child: &PinnedProcess, provider: &PinnedProcess) -> PrefixIsolation {
    inspect_lineage(child, provider).unwrap_or(PrefixIsolation::Unknown)
}

fn inspect_lineage(child: &PinnedProcess, provider: &PinnedProcess) -> io::Result<PrefixIsolation> {
    let namespace = |process: &PinnedProcess, kind: &str| -> io::Result<_> {
        let info = std::fs::metadata(format!("/proc/{}/ns/{kind}", process.id()))?;
        Ok((info.dev(), info.ino()))
    };
    let mut changes = 0;
    for kind in ["user", "pid", "mnt"] {
        if namespace(provider, kind)? != namespace(child, kind)? {
            changes += 1;
        }
    }
    let origin = match changes {
        3 => PrefixIsolation::Isolated,
        0 if is_direct_child(child, provider)? => PrefixIsolation::ProviderChild,
        _ => PrefixIsolation::Unknown,
    };
    if child.holds_id()? && provider.holds_id()? {
        Ok(origin)
    } else {
        Ok(PrefixIsolation::Unknown)
    }
}

fn is_direct_child(child: &PinnedProcess, provider: &PinnedProcess) -> io::Result<bool> {
    let Some(parent) = read_parent_id(child)? else {
        return Ok(false);
    };
    if parent == provider.id() {
        return Ok(true);
    }
    let Some(shell) = pin_running_process(parent)? else {
        return Ok(false);
    };
    let running = std::fs::metadata(format!("/proc/{parent}/exe"))?;
    let system = std::fs::metadata("/bin/sh")?;
    Ok(
        (running.dev(), running.ino()) == (system.dev(), system.ino())
            && read_parent_id(&shell)? == Some(provider.id())
            && read_parent_id(child)? == Some(parent)
            && shell.holds_id()?,
    )
}
