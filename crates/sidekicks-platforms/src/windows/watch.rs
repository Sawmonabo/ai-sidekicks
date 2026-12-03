//! Directory arrival wakes from one nonrecursive overlapped read. Callers list the directory on a
//! wake, including after an overflow. The async watch waits on the system thread pool.

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::path::Path;
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_NOTIFY_ENUM_DIR, FALSE, TRUE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED,
    FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, ReadDirectoryChangesW,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, ResetEvent, WaitForSingleObject,
};

use crate::windows::error_codes::win32_code;
use crate::windows::handle_wait::HandleWait;

/// The wake an async folder arrival watch waits on.
pub(crate) struct ChangeWake {
    wait: HandleWait,
    read: DirectoryRead,
}

/// The wake a blocking folder arrival watch waits on.
pub(crate) struct BlockingChangeWake(DirectoryRead);

// The buffer and OVERLAPPED stay at fixed addresses until the kernel completes each operation.
// The notifications themselves need no parsing because a wake always causes a directory listing.
struct DirectoryRead {
    directory: File,
    event: Arc<OwnedHandle>,
    overlapped: Box<OVERLAPPED>,
    buffer: Box<[u32; 1024]>,
    pending: bool,
}

// SAFETY: moving the boxes does not move the storage the kernel accesses. Access to the
// OVERLAPPED and buffer is exclusive to the kernel during an operation, which must finish before
// the storage is reused or freed. Operations and cancellation do not depend on the calling thread.
unsafe impl Send for DirectoryRead {}

impl ChangeWake {
    /// Arms a watch on immediate file name changes in the folder. Fails with the system's error.
    pub(crate) fn on_folder_renames(folder: &Path) -> io::Result<Self> {
        let read = DirectoryRead::new(folder)?;
        let wait = HandleWait::new(Arc::clone(&read.event))?;
        Ok(Self { wait, read })
    }

    /// Windows has no file append watch. Always fails with `Unsupported`.
    pub(crate) fn on_file_appends(_file: &File) -> io::Result<Self> {
        Err(io::Error::new(
            ErrorKind::Unsupported,
            "Windows has no file append watch here",
        ))
    }

    /// Takes the next wake and rearms the directory watch. Fails with the system's error.
    pub(crate) async fn changed(&mut self) -> io::Result<()> {
        self.wait.notified().await;
        self.read.take_change()?;
        self.wait.set();
        Ok(())
    }
}

impl BlockingChangeWake {
    /// Arms a watch on immediate file name changes in the folder. Fails with the system's error.
    pub(crate) fn on_folder_renames(folder: &Path) -> io::Result<Self> {
        DirectoryRead::new(folder).map(Self)
    }

    /// Takes the next wake and rearms the watch. Returns false on timeout, leaving the same
    /// operation armed. Fails with the system's error.
    pub(crate) fn changed(&mut self, timeout: Option<Duration>) -> io::Result<bool> {
        let milliseconds = timeout.map_or(INFINITE, |duration| {
            let milliseconds = duration.as_nanos().div_ceil(1_000_000);
            u32::try_from(milliseconds)
                .unwrap_or(u32::MAX)
                .min(INFINITE - 1)
        });
        // SAFETY: the event is open for this wait.
        match unsafe { WaitForSingleObject(self.0.event.as_raw_handle(), milliseconds) } {
            WAIT_OBJECT_0 => self.0.take_change().map(|()| true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

impl DirectoryRead {
    fn new(folder: &Path) -> io::Result<Self> {
        let directory = OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OVERLAPPED,
            )
            .open(folder)?;
        // SAFETY: a null name creates a private manual-reset event, with no security attributes.
        let raw_event = unsafe { CreateEventW(ptr::null(), TRUE, FALSE, ptr::null()) };
        if raw_event.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the event creation succeeded and no one else owns the returned handle.
        let event = Arc::new(unsafe { OwnedHandle::from_raw_handle(raw_event) });
        let mut read = Self {
            directory,
            event,
            overlapped: Box::default(),
            buffer: Box::new([0; 1024]),
            pending: false,
        };
        read.arm()?;
        Ok(read)
    }

    fn arm(&mut self) -> io::Result<()> {
        // SAFETY: the event is open, and no operation uses it while the watch is being armed.
        if unsafe { ResetEvent(self.event.as_raw_handle()) } == FALSE {
            return Err(io::Error::last_os_error());
        }
        *self.overlapped = OVERLAPPED {
            hEvent: self.event.as_raw_handle(),
            ..OVERLAPPED::default()
        };
        let capacity =
            u32::try_from(size_of_val(&*self.buffer)).expect("the watch buffer fits a u32");
        // SAFETY: the read owns the two allocations and the directory handle until completion.
        // The buffer is DWORD-aligned and no completion routine can outlive the allocations.
        let started = unsafe {
            ReadDirectoryChangesW(
                self.directory.as_raw_handle(),
                self.buffer.as_mut_ptr().cast(),
                capacity,
                FALSE,
                FILE_NOTIFY_CHANGE_FILE_NAME,
                ptr::null_mut(),
                &raw mut *self.overlapped,
                None,
            )
        };
        if started == FALSE {
            let error = io::Error::last_os_error();
            if win32_code(&error) != Some(ERROR_IO_PENDING) {
                return Err(error);
            }
        }
        self.pending = true;
        Ok(())
    }

    fn take_change(&mut self) -> io::Result<()> {
        self.finish(false)?;
        self.arm()
    }

    fn finish(&mut self, wait: bool) -> io::Result<()> {
        let mut bytes = 0;
        // SAFETY: these are the original handle and OVERLAPPED used for the operation. Polling
        // callers have observed its event. The drop always waits for completion.
        let complete = unsafe {
            GetOverlappedResult(
                self.directory.as_raw_handle(),
                &raw const *self.overlapped,
                &raw mut bytes,
                i32::from(wait),
            )
        };
        if complete == FALSE {
            let error = io::Error::last_os_error();
            let code = win32_code(&error);
            self.pending = code == Some(ERROR_IO_INCOMPLETE);
            if code != Some(ERROR_NOTIFY_ENUM_DIR) {
                return Err(error);
            }
        }
        self.pending = false;
        Ok(())
    }
}

impl Drop for DirectoryRead {
    fn drop(&mut self) {
        if self.pending {
            // SAFETY: this handle and OVERLAPPED name this watch's only outstanding operation.
            // A cancellation miss is possible if the arrival already completed the read.
            unsafe { CancelIoEx(self.directory.as_raw_handle(), &raw const *self.overlapped) };
            // An aborted read is expected. Wait for completion before releasing the buffers.
            drop(self.finish(true));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use super::{BlockingChangeWake, ChangeWake};

    #[tokio::test]
    async fn a_directory_watch_keeps_a_rename_after_a_dropped_wait() {
        let folder = tempfile::tempdir().expect("a local scratch folder");
        let staged = folder.path().join("staged");
        fs::write(&staged, b"private watch test").expect("stage the file");
        let mut watch = ChangeWake::on_folder_renames(folder.path()).expect("watch");
        assert!(
            tokio::time::timeout(Duration::from_millis(20), watch.changed())
                .await
                .is_err()
        );
        fs::rename(staged, folder.path().join("ready")).expect("publish the file");
        tokio::time::timeout(Duration::from_secs(2), watch.changed())
            .await
            .expect("the dir changed")
            .expect("the watch ran");
    }

    #[test]
    fn a_blocking_directory_watch_rearms_after_an_arrival() {
        let folder = tempfile::tempdir().expect("a local scratch folder");
        let mut staged = folder.path().join("staged");
        fs::write(&staged, b"private watch test").expect("stage the file");
        let mut watch = BlockingChangeWake::on_folder_renames(folder.path()).expect("watch");
        let first = folder.path().join("first");
        let second = folder.path().join("second");
        assert!(
            !watch
                .changed(Some(Duration::from_millis(20)))
                .expect("the watch ran")
        );
        for arrival in [first, second] {
            fs::rename(staged, &arrival).expect("publish the file");
            assert!(
                watch
                    .changed(Some(Duration::from_secs(2)))
                    .expect("the watch ran")
            );
            staged = arrival;
        }
    }
}
