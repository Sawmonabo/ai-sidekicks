//! A service and any replacements on the same home share one admission
//! decision. A failed refresh leaves the home unreadable until a full pass
//! succeeds. Guest keys use the host spelling, including the distribution.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock, Weak};

use sidekicks_std::keyed_lock::handles::{KeyHandle, KeyHandles};
use sidekicks_std::keyed_lock::read_write::KeyedReadWriteLock;
use tokio::sync::{OwnedRwLockReadGuard, RwLock, RwLockWriteGuard};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_util::sync::CancellationToken;

use super::HookFiles;
use crate::plugins::accounts::managed;
use crate::privacy::{HookChoice, LaunchSettings};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::CODEX_REQUEST_TIMEOUT;

// Same-source launches share one lease. The home lock itself must not
// extend ownership past the last launch on this source.
#[derive(Default)]
pub(in crate::plugins::accounts) struct Published {
    live: Weak<PathBuf>,
    ready: bool,
    hooks: Option<Arc<HookSelection>>,
    changed: CancellationToken,
}

/// Only the originals and choices that belong to this publication. The
/// managed user's hook keys are obtained separately from the actual service.
#[derive(PartialEq)]
pub(crate) struct HookSelection {
    /// The original home and the published JSON identity.
    pub(crate) files: HookFiles,
    /// The original file keys, never project or plugin overrides.
    pub(crate) choices: BTreeMap<String, HookChoice>,
    /// Identity of the published TOML declarations.
    pub(crate) declarations: Option<[u8; 32]>,
    /// No approval from a user layer that was unreadable or has yet to be synchronized.
    pub(crate) unverified: bool,
    /// An explicit personal master opt-out.
    pub(crate) disabled: bool,
}

impl Published {
    pub(in crate::plugins::accounts) fn accept(
        &mut self,
        settings: &LaunchSettings,
        files: HookFiles,
        synchronized: bool,
    ) {
        // Rejoining can refresh files before the retained service is ready
        // to edit its user layer. Only the synchronized layer can grant trust.
        let hooks = HookSelection {
            files,
            choices: settings.hook_choices.clone(),
            declarations: settings.preferences.hook_declarations(),
            unverified: !synchronized || !settings.preferences.is_selected(),
            disabled: settings.preferences.hooks_disabled(),
        };
        if self.hooks.as_deref() != Some(&hooks) {
            self.changed.cancel();
            self.changed = CancellationToken::new();
            self.hooks = Some(Arc::new(hooks));
        }
        self.ready = true;
    }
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
        .map_err(|elapsed| io::Error::new(io::ErrorKind::TimedOut, elapsed))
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

    /// Invalidate before publication. Config edits can finish under this
    /// lock because only thread loads require a generation on the writer.
    pub(in crate::plugins::accounts) async fn begin(
        &self,
    ) -> Result<RwLockWriteGuard<'_, Published>, CodexError> {
        let mut write = timeout(CODEX_REQUEST_TIMEOUT, self.home.lock_ref().write())
            .await
            .map_err(|elapsed| CodexError::transport_failure(NOT_READY, elapsed))?;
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
        Ok(write)
    }

    /// Snapshot the approved inputs before listing. A changed publication
    /// withdraws pending starts before their actual thread load is queued.
    pub(crate) async fn hooks(
        &self,
    ) -> Result<(Arc<HookSelection>, CancellationToken), CodexError> {
        let read = timeout(CODEX_REQUEST_TIMEOUT, self.home.lock_ref().read())
            .await
            .map_err(|elapsed| CodexError::transport_failure(NOT_READY, elapsed))?;
        if !read.ready || self.lease.get().is_none() {
            return Err(unavailable());
        }
        let selection = read.hooks.clone().ok_or_else(unavailable)?;
        Ok((selection, read.changed.child_token()))
    }

    /// Hold only across actual thread loads. All readers can run together.
    pub(crate) async fn read(
        launch: &Weak<Self>,
        deadline: Instant,
    ) -> Result<ThreadInputs, CodexError> {
        let files = launch.upgrade().ok_or_else(unavailable)?;
        let read = timeout_at(deadline, files.home.key_lock().read_owned())
            .await
            .map_err(|elapsed| CodexError::transport_failure(NOT_READY, elapsed))?;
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

const NOT_READY: &str = "Codex's personal instructions, rules and hooks aren't ready.";

fn unavailable() -> CodexError {
    CodexError::Transport {
        detail: NOT_READY.to_owned(),
        cause: None,
    }
}
