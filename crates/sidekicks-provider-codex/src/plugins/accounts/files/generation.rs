//! A service and any replacements on the same home share one admission
//! decision. A failed refresh leaves the home unreadable until a full pass
//! succeeds. Guest keys use the host spelling, including the distribution.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock, Weak};

use sidekicks_std::keyed_lock::handles::{KeyHandle, KeyHandles};
use sidekicks_std::keyed_lock::read_write::KeyedReadWriteLock;
use tokio::sync::{OwnedRwLockReadGuard, RwLock, RwLockMappedWriteGuard, RwLockWriteGuard};
use tokio::time::{Instant, timeout, timeout_at};

use crate::plugins::accounts::managed;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::CODEX_REQUEST_TIMEOUT;

// Same-source launches share one lease. The home lock itself must not
// extend ownership past the last launch on this source.
#[derive(Default)]
struct Published {
    live: Weak<PathBuf>,
    ready: bool,
}
type Home = Arc<KeyHandle<'static, PathBuf, RwLock<Published>>>;

/// The local worker and listing lock, keyed on the actual disk. A guest
/// worker can survive cancellation of the host-side RPC.
pub(crate) static DISK: LazyLock<KeyedReadWriteLock<PathBuf>> =
    LazyLock::new(KeyedReadWriteLock::new);

/// A withdrawn request may still have a worker on this disk. Bound the wait
/// for it by the same ceiling as an ordinary settings read.
pub(crate) async fn disk_access<T>(access: impl Future<Output = T>) -> io::Result<T> {
    timeout(sidekicks_std::file::bounded_read::FILE_READ_CEILING, access)
        .await
        .map_err(|_| io::ErrorKind::TimedOut.into())
}

static HOMES: LazyLock<KeyHandles<PathBuf, RwLock<Published>>> = LazyLock::new(KeyHandles::new);

/// One launch can use only a complete publication from its own source.
pub(crate) struct FileGeneration {
    home: Home,
    personal: PathBuf,
    lease: OnceLock<Arc<PathBuf>>,
}

/// Retained on the request through the provider's reply, even if its caller leaves.
pub(crate) struct ThreadInputs {
    /// The original request deadline. Cancellation does not extend it.
    pub(crate) deadline: Instant,
    _read: OwnedRwLockReadGuard<Published>,
    _home: Home,
}

impl FileGeneration {
    /// Bind a managed launch to the home it shares with other services.
    pub(crate) fn selected(service: &CodexService, personal: &Path) -> Option<Self> {
        managed(service, personal).then(|| Self {
            home: Arc::new(HOMES.join(service.home().codex_home.clone())),
            personal: personal.to_owned(),
            lease: OnceLock::new(),
        })
    }

    /// Invalidate before any mutation. No socket requests are issued under
    /// this write lock. A missing thread reply cannot stall a refresh forever.
    pub(crate) async fn begin(&self) -> Result<RwLockMappedWriteGuard<'_, bool>, CodexError> {
        let mut write = timeout(CODEX_REQUEST_TIMEOUT, self.home.lock_ref().write())
            .await
            .map_err(|_| unavailable())?;
        let active = write.live.upgrade();
        if active
            .as_ref()
            .is_some_and(|path| path.as_os_str() != self.personal.as_os_str())
        {
            return Err(unavailable());
        }
        let lease = self
            .lease
            .get_or_init(|| active.unwrap_or_else(|| Arc::new(self.personal.clone())));
        write.live = Arc::downgrade(lease);
        write.ready = false;
        Ok(RwLockWriteGuard::map(write, |state| &mut state.ready))
    }

    /// Hold only across actual thread loads. All readers can run together.
    pub(crate) async fn read(
        launch: &Weak<Self>,
        deadline: Instant,
    ) -> Result<ThreadInputs, CodexError> {
        let files = launch.upgrade().ok_or_else(unavailable)?;
        let read = timeout_at(deadline, files.home.key_lock().read_owned())
            .await
            .map_err(|_| unavailable())?;
        if !read.ready || files.lease.get().is_none() {
            return Err(unavailable());
        }
        Ok(ThreadInputs {
            deadline,
            _read: read,
            _home: Arc::clone(&files.home),
        })
    }
}

fn unavailable() -> CodexError {
    CodexError::Transport {
        detail: "Codex's personal instructions and rules aren't ready.".to_owned(),
        cause: None,
    }
}
