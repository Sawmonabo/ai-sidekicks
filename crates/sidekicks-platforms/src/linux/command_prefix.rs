//! Install the channel entry and open its sealed handoff after the party-key restart.
//! The static entry owns the binary layout. No dynamic program inherits entry settings.

use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};

use nix::fcntl::{FcntlArg, SealFlag, fcntl};
use secrecy::{ExposeSecret as _, ExposeSecretMut as _, SecretBox};

use crate::linux::sandbox_programs::command_prefix;
use crate::posix::secret_pipe::inherited_file;
use crate::{HeldFolder, RegularFileChange, ReplacementMode};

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

    /// Put the complete private startup frame on the isolated helper's input stream.
    pub fn send(&self, target: &mut impl Write) -> io::Result<()> {
        let bytes = self.bytes.expose_secret();
        target.write_all(&(bytes.len() as u32).to_ne_bytes())?;
        target.write_all(bytes)
    }

    /// Consume just the startup frame. The helper can then give stdin to its target.
    pub fn receive(source: &mut impl Read) -> io::Result<Self> {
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
