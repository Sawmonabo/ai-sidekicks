//! One overlapped directory read wakes a folder listing or a read of an open file.
//! An overflow also wakes the reader, which always reads from its own last offset.

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::path::Path;
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_DELETE_PENDING, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING,
    ERROR_NOTIFY_ENUM_DIR, FALSE, TRUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED,
    FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, ReadDirectoryChangesW,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, ResetEvent, WaitForSingleObject,
};

use crate::windows::descriptor_path::read_descriptor_path;
use crate::windows::entry_identity::is_marked_for_deletion;
use crate::windows::error_codes::win32_code;
use crate::windows::handle_wait::HandleWait;

// Windows can defer size notifications until a flush. A moved or unlinked file can also
// keep growing outside the watched directory. Recheck its open handle only while awaiting data.
const APPEND_RECHECK: Duration = Duration::from_millis(500);

/// The wake for a folder listing or an append. An unlinked file has only its open handle.
pub(crate) struct ChangeWake(Option<DirectoryWake>);

struct DirectoryWake {
    wait: HandleWait,
    read: DirectoryRead,
}

/// The wake a blocking folder arrival watch waits on.
pub(crate) struct BlockingChangeWake(DirectoryRead);

// The buffer and OVERLAPPED stay at fixed addresses until the kernel completes each operation.
// The reader gets the current names or bytes directly, so the notification needs no parsing.
struct DirectoryRead {
    directory: File,
    filter: FILE_NOTIFY_CHANGE,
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
        Self::for_directory(folder, FILE_NOTIFY_CHANGE_FILE_NAME)
    }

    /// Wakes on writes beside the open file. Fails if the directory cannot be watched.
    pub(crate) fn on_file_appends(file: &File) -> io::Result<Self> {
        let watch = read_descriptor_path(file).and_then(|path| {
            let folder = path
                .parent()
                .ok_or_else(|| io::Error::other("no parent for the watched file"))?;
            Self::for_directory(
                folder,
                FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE,
            )
        });
        match watch {
            Err(error)
                if error.kind() == ErrorKind::NotFound
                    || win32_code(&error) == Some(ERROR_DELETE_PENDING) =>
            {
                Ok(Self(None))
            }
            result => result,
        }
    }

    fn for_directory(folder: &Path, filter: FILE_NOTIFY_CHANGE) -> io::Result<Self> {
        let read = DirectoryRead::new(folder, filter)?;
        let wait = HandleWait::new(Arc::clone(&read.event))?;
        Ok(Self(Some(DirectoryWake { wait, read })))
    }

    /// Wakes the reader and rearms a completed notification. Fails with the system's error.
    pub(crate) async fn changed(&mut self) -> io::Result<()> {
        let Some(wake) = &mut self.0 else {
            tokio::time::sleep(APPEND_RECHECK).await;
            return Ok(());
        };
        let is_folder_watch = wake.read.filter == FILE_NOTIFY_CHANGE_FILE_NAME;
        if is_folder_watch {
            wake.wait.notified().await;
        } else if tokio::time::timeout(APPEND_RECHECK, wake.wait.notified())
            .await
            .is_err()
        {
            // Leave the pending read armed. The notification remains available on the next wait.
            return Ok(());
        }
        match wake.read.take_change() {
            Ok(()) => wake.wait.set(),
            // The writer may still be appending through its handle in another directory.
            Err(error) if !is_folder_watch && error.kind() == ErrorKind::NotFound => self.0 = None,
            Err(error) => return Err(error),
        }
        Ok(())
    }
}

impl BlockingChangeWake {
    /// Arms a watch on immediate file name changes in the folder. Fails with the system's error.
    pub(crate) fn on_folder_renames(folder: &Path) -> io::Result<Self> {
        DirectoryRead::new(folder, FILE_NOTIFY_CHANGE_FILE_NAME).map(Self)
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
    fn new(folder: &Path, filter: FILE_NOTIFY_CHANGE) -> io::Result<Self> {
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
            filter,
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
                self.filter,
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
        if let Err(error) = self.finish(false).and_then(|()| self.arm()) {
            // Deleting a watched directory can complete the read with access denied. Keep a
            // genuine loss of access distinct from the directory disappearing.
            let code = win32_code(&error);
            if code == Some(ERROR_DELETE_PENDING)
                || (code == Some(ERROR_ACCESS_DENIED) && is_marked_for_deletion(&self.directory)?)
            {
                return Err(io::Error::new(ErrorKind::NotFound, error));
            }
            return Err(error);
        }
        Ok(())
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
