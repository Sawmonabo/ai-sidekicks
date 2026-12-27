//! Hidden answers use the same interruptible console reader lifetime as command input.

use std::io::{self, Read};
use std::ops::Range;
use std::os::windows::io::AsRawHandle as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use secrecy::zeroize::Zeroizing;
use tokio::sync::oneshot;
use windows_sys::Win32::Foundation::ERROR_OPERATION_ABORTED;
use windows_sys::Win32::System::Console::{
    ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT, FlushConsoleInputBuffer,
    STD_INPUT_HANDLE,
};

use super::input::read_console;
use super::{ConsoleMode, CopyThread};

/// A hidden terminal prompt. Dropping it stops its reader before restoring echo.
pub struct HiddenInput(ConsoleMode);

impl HiddenInput {
    /// Turn off echo before showing the prompt. Fails if the terminal cannot be configured.
    pub fn open() -> io::Result<Self> {
        ConsoleMode::enter(
            STD_INPUT_HANDLE,
            ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT,
            ENABLE_PROCESSED_INPUT,
        )?
        .map(Self)
        .ok_or_else(|| io::ErrorKind::NotConnected.into())
    }

    /// Run the password editor and restore the terminal. Fails on editor or terminal errors.
    pub async fn read(
        mut self,
        edit: impl FnOnce(Box<dyn Read>) -> io::Result<Zeroizing<String>> + Send + 'static,
    ) -> io::Result<Zeroizing<String>> {
        let (send, reply) = oneshot::channel();
        // This guard drops before the mode guard, including on loss of the service.
        let mut worker = CopyThread::spawn("hidden terminal input", move |stop| {
            let input = Input {
                stop,
                bytes: Zeroizing::new([0; 4]),
                pending: 0..0,
            };
            drop(send.send(edit(Box::new(input))));
            Ok(())
        })?;
        let result = reply.await.map_err(io::Error::other)?;
        worker.join()?;
        self.finish()?;
        result
    }

    fn finish(&mut self) -> io::Result<()> {
        if self.0.saved.is_none() {
            return Ok(());
        }
        // SAFETY: the mode guard retains the console input handle. Discard any unconsumed
        // pasted secret before returning the terminal to the shell.
        let flushed = unsafe { FlushConsoleInputBuffer(self.0.handle) };
        let failed = (flushed == 0).then(io::Error::last_os_error);
        self.0.restore_inner()?;
        failed.map_or(Ok(()), Err)
    }
}

impl Drop for HiddenInput {
    fn drop(&mut self) {
        if let Err(error) = self.finish() {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "could not finish hidden terminal input"
            );
        }
    }
}

struct Input {
    stop: Arc<AtomicBool>,
    bytes: Zeroizing<[u8; 4]>,
    pending: Range<usize>,
}

impl Input {
    fn unit(&self) -> io::Result<u16> {
        if self.stop.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut unit = Zeroizing::new([0_u16]);
        match read_console(io::stdin().as_raw_handle(), unit.as_mut()) {
            Ok(0) => Err(io::ErrorKind::Interrupted.into()),
            Ok(_) => Ok(unit[0]),
            Err(error)
                if crate::windows::error_codes::win32_code(&error)
                    == Some(ERROR_OPERATION_ABORTED) =>
            {
                Err(io::Error::new(io::ErrorKind::Interrupted, error))
            }
            Err(error) => Err(error),
        }
    }
}

impl Read for Input {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.pending.is_empty() {
            let first = self.unit()?;
            let second = (0xd800..=0xdbff)
                .contains(&first)
                .then(|| self.unit())
                .transpose()?;
            let character = char::decode_utf16(std::iter::once(first).chain(second))
                .next()
                .expect("at least one UTF-16 unit")
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            self.pending = 0..character.encode_utf8(self.bytes.as_mut()).len();
        }
        let count = self.pending.len().min(buffer.len());
        buffer[..count].copy_from_slice(&self.bytes[self.pending.start..][..count]);
        self.pending.start += count;
        Ok(count)
    }
}
