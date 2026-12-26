//! A connection to an `AF_UNIX` socket on Windows, the kind a provider's own service listens on:
//! `uds_windows`' blocking connect run on the blocking pool, then the socket driven by `async-io`
//! and handed to tokio through `tokio_util`'s compatibility layer.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::windows::io::{AsRawSocket as _, AsSocket, BorrowedSocket, RawSocket};
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};

use async_io::{Async, IoSafe};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt as _};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FileAttributeTagInfo,
};
use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_AF_UNIX;

use crate::socket::path::SocketPathEntry;
use crate::windows::entry_identity::{open_entry, open_file_identity};
use crate::windows::file_information::read_information;
use crate::{FileFacts, HeldFolder};

/// An open `AF_UNIX` stream to a local socket, read and written as tokio's streams are.
#[derive(Debug)]
pub struct UnixDomainStream {
    stream: Compat<Async<AfUnixSocket>>,
    is_write_closed: bool,
}

/// The connected socket `async-io` drives: `uds_windows`' stream, which reads and writes the
/// socket and nothing else.
#[derive(Debug)]
struct AfUnixSocket(uds_windows::UnixStream);

impl UnixDomainStream {
    /// Connects on the blocking pool, retaining a caller's directory handle across the dial.
    pub(crate) fn connect_blocking(path: &Path) -> io::Result<Self> {
        let socket = uds_windows::UnixStream::connect(path)?;
        Ok(Self {
            stream: Async::new(AfUnixSocket(socket))?.compat(),
            is_write_closed: false,
        })
    }

    /// The socket's raw handle, for a system call that reads the socket itself.
    pub(crate) fn as_raw_socket(&self) -> RawSocket {
        self.stream.get_ref().get_ref().0.as_raw_socket()
    }
}

/// Connects to the `AF_UNIX` socket at `socket_path`. Fails with the system's error: `NotFound` or
/// `ConnectionRefused` when no socket or no listener is there, `PermissionDenied` when the socket
/// may not be opened.
pub async fn connect_unix_domain_socket(socket_path: &Path) -> io::Result<UnixDomainStream> {
    let socket_path = socket_path.to_path_buf();
    tokio::task::spawn_blocking(move || UnixDomainStream::connect_blocking(&socket_path)).await?
}

/// Classifies the entry at `path` without following links, using the Windows `AF_UNIX` reparse
/// tag to identify a socket file. Returns `Absent` for a missing entry and propagates read errors.
pub fn read_unix_domain_socket_path_entry(path: &Path) -> io::Result<SocketPathEntry> {
    let entry = match open_entry(path) {
        Ok(entry) => entry,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(SocketPathEntry::Absent);
        }
        Err(error) => return Err(error),
    };
    if is_socket(&entry)? {
        Ok(SocketPathEntry::Socket(open_file_identity(&entry)?))
    } else {
        Ok(SocketPathEntry::Other)
    }
}

fn is_socket(entry: &File) -> io::Result<bool> {
    let attributes: FILE_ATTRIBUTE_TAG_INFO = read_information(entry, FileAttributeTagInfo)?;
    Ok(
        attributes.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && attributes.ReparseTag == IO_REPARSE_TAG_AF_UNIX,
    )
}

impl HeldFolder {
    /// Read one AF_UNIX entry under this private directory without following
    /// a reparse point. Refuse a changed parent, another tag or a second link.
    pub fn socket_facts(&self, folder: &Path, name: &Path) -> io::Result<FileFacts> {
        let entry = self.open_socket_entry(folder, name)?;
        socket_facts_of(&entry)
    }

    fn open_socket_entry(&self, folder: &Path, name: &Path) -> io::Result<File> {
        crate::held_folder::check_child_name(name.as_os_str())?;
        self.verify_private_run_folder(folder)?;
        let entry = open_entry(&folder.join(name))?;
        self.require_named_entry(folder)?;
        Ok(entry)
    }

    /// Remove only this socket through a pinned handle. Refuse a changed
    /// identity, tag, link count or authorization.
    pub fn remove_selected_socket(
        &self,
        folder: &Path,
        name: &Path,
        expected: FileFacts,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let entry = self.open_socket_entry(folder, name)?;
        crate::windows::file_system::remove_selected_file(self, folder, name, &entry, || {
            check()?;
            if socket_facts_of(&entry)? != expected {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(true)
        })?;
        Ok(())
    }
}

fn socket_facts_of(entry: &File) -> io::Result<FileFacts> {
    let facts = crate::file_facts_of(entry)?;
    if !is_socket(entry)? || facts.link_count != 1 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(facts)
}

impl AsyncRead for UnixDomainStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(context, buffer)
    }
}

impl AsyncWrite for UnixDomainStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(context, buffer)
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.is_write_closed {
            std::task::ready!(self.as_mut().poll_flush(context))?;
            self.stream
                .get_ref()
                .get_ref()
                .0
                .shutdown(Shutdown::Write)?;
            self.is_write_closed = true;
        }
        Poll::Ready(Ok(()))
    }
}

impl AsSocket for AfUnixSocket {
    fn as_socket(&self) -> BorrowedSocket<'_> {
        self.0.as_socket()
    }
}

impl Read for AfUnixSocket {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.read(buffer)
    }
}

impl Write for AfUnixSocket {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

// SAFETY: its reads and writes only read and write the socket; none of them closes, replaces or
// moves the socket `async-io` registered, which is what `IoSafe` asks.
unsafe impl IoSafe for AfUnixSocket {}
