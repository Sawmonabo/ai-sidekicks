//! The log of a provider's lasting service, one per provider and home in the daemon's `logs/`
//! folder, `<provider id>-service-<home key>.log`: begun empty at each start with the former
//! start's last 256 KiB kept beside it as `.previous.log`, written by the service in append mode,
//! and cut the same way in place once it passes [`SERVICE_LOG_CAP_BYTES`], so a service that runs
//! for weeks never fills the disk. The diagnostic-log expiry deletes these files with the daemon's
//! own.

use std::error::Error;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::provider::id::{ProviderId, is_provider_id};
use sidekicks_platforms::{
    ConditionalWrite, HeldFolder, open_file_identity, write_file_atomically_while,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::output_tail::OutputTail;

/// How much of the log is kept beside it when a start or the cap begins it again.
const PREVIOUS_LOG_TAIL_BYTES: u64 = 256 * 1024;

/// The size past which a running service's log is cut: 64 MiB.
pub const SERVICE_LOG_CAP_BYTES: u64 = 64 * 1024 * 1024;

/// The hex digits of a home's key: the first 16 of its path's `blake3` hash.
const HOME_KEY_HEX_DIGITS: usize = 16;

/// Between the provider id and the home key in a log's name.
const SERVICE_LOG_NAME_INFIX: &str = "-service-";

/// The endings of a log and the tail kept beside it.
const SERVICE_LOG_ENDINGS: [&str; 2] = [".previous.log", ".log"];

static SERVICE_LOG_ACCESS: Mutex<()> = Mutex::new(());

/// A name protected by the registry. Only the current launch can bind its open log.
#[derive(Clone)]
pub struct RunningServiceLog {
    path: PathBuf,
    // A previous daemon's records contain only names. A local launch shares the
    // selection with expiry without pinning the file after the exit reader ends.
    launch: Option<Arc<OnceLock<Weak<ServiceLog>>>>,
}

/// The selected directory and original file held through the service's exit.
pub struct ServiceLog {
    parent: HeldFolder,
    folder: PathBuf,
    name: PathBuf,
    file: File,
}

impl RunningServiceLog {
    /// Reserve a new launch's name before opening the file.
    pub fn starting(path: PathBuf) -> Self {
        Self {
            path,
            launch: Some(Arc::default()),
        }
    }

    /// Preserve a log known only by its name, including a former daemon's launch.
    pub fn recorded(path: PathBuf) -> Self {
        Self { path, launch: None }
    }

    /// The log name to protect from expiry.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Match a direct log name even when callers spell the data folder differently.
    pub fn names(&self, name: &OsStr) -> bool {
        self.path.file_name() == Some(name)
    }
}

/// The key a provider's home is known by in the daemon's files: the first 16 hex digits of the
/// `blake3` hash of `home`, its path with every link resolved, so two spellings of one home share
/// one key and nothing is written into the home itself. A folder whose path length is bounded, a
/// provider's scratch folder, is named by its leading digits (`scratch_folder_key`).
pub fn provider_home_key(home: &Path) -> String {
    let hash = blake3::hash(home.as_os_str().as_encoded_bytes()).to_hex();
    hash.as_str()[..HOME_KEY_HEX_DIGITS].to_owned()
}

/// The log of `provider_id`'s lasting service on `home`, in the daemon's `logs_folder`; `home` is
/// resolved first. Fails with the resolve's error, a missing home among them.
pub fn provider_service_log_file(
    logs_folder: &Path,
    provider_id: &ProviderId,
    home: &Path,
) -> io::Result<PathBuf> {
    let key = provider_home_key(&sidekicks_platforms::real_path(home)?);
    Ok(provider_service_log_file_of_key(
        logs_folder,
        provider_id,
        &key,
    ))
}

/// The log of `provider_id`'s lasting service on the home whose key is `home_key`, in the daemon's
/// `logs_folder`.
pub fn provider_service_log_file_of_key(
    logs_folder: &Path,
    provider_id: &ProviderId,
    home_key: &str,
) -> PathBuf {
    let provider_id = provider_id.as_str();
    logs_folder.join(format!(
        "{provider_id}{SERVICE_LOG_NAME_INFIX}{home_key}.log"
    ))
}

/// Whether `file_name` names a provider service's log or the tail kept beside it.
pub fn is_provider_service_log_file_name(file_name: &str) -> bool {
    let Some(stem) = SERVICE_LOG_ENDINGS
        .iter()
        .find_map(|ending| file_name.strip_suffix(ending))
    else {
        return false;
    };
    stem.rsplit_once(SERVICE_LOG_NAME_INFIX)
        .is_some_and(|(provider_id, key)| is_provider_id(provider_id) && is_provider_home_key(key))
}

/// Whether a record directory has the exact spelling produced by [`provider_home_key`].
pub fn is_provider_home_key(key: &str) -> bool {
    key.len() == HOME_KEY_HEX_DIGITS
        && key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Serialize the expiry pass's final live check and cap or removal with starts and rotation.
/// Blocks. Do not reacquire this guard from the operation.
pub fn with_provider_service_log<T>(operation: impl FnOnce() -> T) -> T {
    let _access = lock(&SERVICE_LOG_ACCESS);
    operation()
}

/// Save the former start's tail and open an append-only writer on the emptied log.
/// A failed save warns, but a failed open or cut prevents startup.
pub async fn open_provider_service_log(
    running: &RunningServiceLog,
) -> io::Result<(Arc<ServiceLog>, File)> {
    let start = running.clone();
    let (opened, failure) = run_log_operation(move || {
        let launch = start.launch.ok_or(io::ErrorKind::InvalidInput)?;
        if launch.get().is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let log = Arc::new(ServiceLog::open(&start.path, true)?);
        // Open the same entry for append before cutting. On Windows the
        // append-only writer itself does not have the right to cut.
        let writer = log
            .parent
            .open_log_append(&log.folder, &log.name, &log.file)?;
        let failure = log.keep_tail(|| Ok(())).err();
        let opened = log.cut(|| Ok(())).and_then(|()| {
            log.parent
                .verify_log_file(&log.folder, &log.name, &writer)?;
            launch
                .set(Arc::downgrade(&log))
                .expect("service log starts are serialized");
            Ok((log, writer))
        });
        Ok((opened, failure))
    })
    .await?;
    if let Some(error) = failure {
        tracing::warn!(
            error = &error as &(dyn Error + 'static),
            log_file = %running.path().display(),
            "the provider service's previous log tail could not be kept"
        );
    }
    opened
}

/// Cap a selected file under [`with_provider_service_log`] with a fresh live list.
/// Skip inactive or pending names and fail if any local writer uses another file.
pub fn cap_provider_service_log(
    parent: &HeldFolder,
    path: &Path,
    selected: &File,
    live: &[RunningServiceLog],
    cap_bytes: u64,
    verify_folder: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = Path::new(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    let identity = open_file_identity(selected)?;
    let mut recorded = false;
    let mut current = None;
    for running in live.iter().filter(|log| log.names(name.as_os_str())) {
        let Some(launch) = &running.launch else {
            recorded = true;
            continue;
        };
        let Some(log) = launch.get().and_then(Weak::upgrade) else {
            return Ok(());
        };
        log.verify()?;
        if open_file_identity(&log.file)? != identity {
            return Err(io::ErrorKind::InvalidData.into());
        }
        current = Some(log);
    }
    let log = match current {
        Some(log) => log,
        None if recorded => {
            // A former daemon left no handle. Keep the original expiry selection
            // open while obtaining write access to that same file.
            let log = ServiceLog::open(path, false)?;
            if open_file_identity(&log.file)? != identity {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Arc::new(log)
        }
        None => return Ok(()),
    };
    parent.verify_log_file(folder, name, selected)?;
    log.cap(cap_bytes, verify_folder)
}

/// Read the original launch's tail for a failure report, then cut it if over its cap.
/// Fail if the file was displaced or the read or cut fails.
pub async fn read_provider_service_log_tail(
    log: Arc<ServiceLog>,
) -> io::Result<OutputTail<PROVIDER_FAILURE_DETAIL_MAX_LEN>> {
    // At most four bytes a code point, and three more for a character the start cuts into: the
    // bytes read hold the cap's code points where the log's last lines print text, and fewer where
    // those bytes are mostly control sequences, since a sequence shows nothing. A read that starts
    // inside the log starts after its first line break, so no sequence the start cut into shows a
    // piece; with no line break, after the first string terminator (BEL or `ESC \`), which ends
    // any string sequence the start cut into, else at the first byte read.
    let count = u64::try_from(4 * PROVIDER_FAILURE_DETAIL_MAX_LEN + 3)
        .expect("the tail's byte count fits 64 bits");
    let (start, bytes) = run_log_operation(move || {
        let tail = log.read_last_bytes(count)?;
        log.cap(SERVICE_LOG_CAP_BYTES, || Ok(()))?;
        Ok(tail)
    })
    .await?;
    let from = if start > 0 {
        bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|line_break| line_break + 1)
            .or_else(|| {
                bytes
                    .iter()
                    .enumerate()
                    .find_map(|(index, byte)| match byte {
                        0x07 => Some(index + 1),
                        0x1b if bytes.get(index + 1) == Some(&b'\\') => Some(index + 2),
                        _ => None,
                    })
            })
            .unwrap_or(0)
    } else {
        0
    };
    let mut tail = OutputTail::new();
    tail.push(&bytes[from..]);
    Ok(tail)
}

// The tail kept beside the log: `<name>.previous.log`.
fn previous_log_file(log_file: &Path) -> PathBuf {
    log_file.with_extension("previous.log")
}

async fn run_log_operation<T: Send + 'static>(
    operation: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(move || with_provider_service_log(operation))
        .await
        .map_err(io::Error::other)?
}

impl ServiceLog {
    fn open(path: &Path, create: bool) -> io::Result<Self> {
        let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let data = folder.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let name = Path::new(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        let parent = HeldFolder::open_stored(data, folder)?;
        let file = parent
            .open_log_file(folder, name, create)?
            .ok_or(io::ErrorKind::NotFound)?;
        Ok(Self {
            parent,
            folder: folder.to_owned(),
            name: name.to_owned(),
            file,
        })
    }

    /// Require the original launch directory and log before handing the writer
    /// to the child. Fail if the file was displaced or access is unsafe.
    pub fn verify(&self) -> io::Result<()> {
        self.parent
            .verify_log_file(&self.folder, &self.name, &self.file)
    }

    fn cap(&self, cap_bytes: u64, verify_folder: impl Fn() -> io::Result<()>) -> io::Result<()> {
        if self.file.metadata()?.len() > cap_bytes {
            self.keep_tail(&verify_folder)?;
            self.cut(verify_folder)?;
        }
        Ok(())
    }

    // All services, including one still finishing, append at the current end.
    // A write between the tail read and the cut can be lost, but no gap is left.
    fn cut(&self, verify_folder: impl Fn() -> io::Result<()>) -> io::Result<()> {
        self.verify()?;
        verify_folder()?;
        self.file.set_len(0)
    }

    fn keep_tail(&self, verify_folder: impl Fn() -> io::Result<()>) -> io::Result<()> {
        verify_folder()?;
        let (_, bytes) = self.read_last_bytes(PREVIOUS_LOG_TAIL_BYTES)?;
        if bytes.is_empty() {
            return Ok(());
        }
        let name = previous_log_file(&self.name);
        let previous = self.parent.open_isolated_file(&self.folder, &name)?;
        write_file_atomically_while(
            &self.folder.join(&name),
            &bytes,
            &self.parent,
            ConditionalWrite::Private(previous.as_ref().map(|(file, _)| file)),
            || {
                self.verify()?;
                verify_folder()?;
                Ok(true)
            },
            |_| verify_folder().is_ok(),
        )
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("the provider service's previous log changed"))?;
        Ok(())
    }

    fn read_last_bytes(&self, count: u64) -> io::Result<(u64, Vec<u8>)> {
        self.verify()?;
        let mut file = &self.file;
        let start = file.metadata()?.len().saturating_sub(count);
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.take(count).read_to_end(&mut bytes)?;
        self.verify()?;
        Ok((start, bytes))
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::io::Write as _;

    use super::{
        PREVIOUS_LOG_TAIL_BYTES, RunningServiceLog, cap_provider_service_log,
        is_provider_service_log_file_name, open_provider_service_log, previous_log_file,
        with_provider_service_log,
    };

    // Fails when the keep copies the whole log or its first 256 KiB, when the start leaves the
    // former log in place, or when the log opens without append, so a former service's next write
    // lands past a hole of NUL bytes.
    #[tokio::test]
    async fn a_service_log_keeps_only_its_tail_and_appends_after_each_cut() {
        let folder = tempfile::tempdir().expect("a scratch folder is made");
        let log_file = folder.path().join("first-service-0123456789abcdef.log");
        let mut log = String::new();
        let mut line = 0_u32;
        while log.len() < 300 * 1024 {
            writeln!(log, "line {line:06}").expect("a line is written into a string");
            line += 1;
        }
        log.truncate(300 * 1024);
        std::fs::write(&log_file, &log).expect("the log is written");
        let mut former_writer = std::fs::OpenOptions::new()
            .append(true)
            .open(&log_file)
            .expect("the former service's log opens");

        let running = RunningServiceLog::starting(log_file.clone());
        let (opened, mut new_writer) = open_provider_service_log(&running)
            .await
            .expect("the log opens for the new start");
        former_writer
            .write_all(b"former\n")
            .expect("the former service writes");
        new_writer
            .write_all(b"new\n")
            .expect("the new service writes");

        let kept = std::fs::read(previous_log_file(&log_file)).expect("the previous tail is read");
        let kept_len = usize::try_from(PREVIOUS_LOG_TAIL_BYTES).expect("256 KiB fits a usize");
        assert_eq!(kept.as_slice(), &log.as_bytes()[log.len() - kept_len..]);
        assert_eq!(
            std::fs::read_to_string(&log_file).expect("the log is read"),
            "former\nnew\n"
        );

        let bytes = b"former\nnew\n";
        let size = u64::try_from(bytes.len()).expect("the log size fits u64");
        let cap = |limit| {
            with_provider_service_log(|| {
                cap_provider_service_log(
                    &opened.parent,
                    &log_file,
                    &opened.file,
                    std::slice::from_ref(&running),
                    limit,
                    || Ok(()),
                )
            })
        };
        cap(size).expect("a log at its cap is left");
        assert_eq!(std::fs::read(&log_file).expect("the log is read"), bytes);
        cap(size - 1).expect("a log past its cap is cut");
        new_writer
            .write_all(b"next\n")
            .expect("the service writes on");
        assert_eq!(
            std::fs::read(previous_log_file(&log_file)).expect("the kept tail is read"),
            bytes
        );
        assert_eq!(
            std::fs::read(&log_file).expect("the log is read"),
            b"next\n"
        );
    }

    #[test]
    fn provider_log_expiry_stays_within_the_providers_files() {
        for file in [
            "first-service-0123456789abcdef.log",
            "second-provider-service-0123456789abcdef.previous.log",
        ] {
            assert!(is_provider_service_log_file_name(file), "{file}");
        }
        assert!(!is_provider_service_log_file_name(
            "service-2026-10-12T21-05-48-642.log"
        ));
    }
}
