//! What the daemon hands a driver to read a session's inspector sections, its memory and its
//! hooks, and to apply the session's `Auto memory` switch.

use std::path::PathBuf;

use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::SessionAutoMemoryUpdateResponse;
use tokio_util::sync::CancellationToken;

use crate::driver::contract::error::DriverError;
use crate::driver::session_control::{SessionAccountPin, SessionConversation};

/// The session a driver reads its memory and hooks for, or applies the `Auto memory` switch to,
/// with the account, folder and stored switch those reads depend on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectedSession {
    /// The session.
    pub session_id: SessionId,
    /// The account the session's latest binding on this provider ran on, else the account its next
    /// run would be admitted against.
    pub provider_account_id: ProviderAccountId,
    /// Whether the session moves with the provider's current account or stays on its own, which
    /// picks the home a session with no binding yet would open in.
    pub account_pin: SessionAccountPin,
    /// The provider's own recovery data the session's latest binding on this provider kept, as
    /// stored; `None` before its first binding.
    pub runtime_metadata: Option<Map<String, Value>>,
    /// The session's working folder, absolute.
    pub working_folder: PathBuf,
    /// The session's Auto memory choice or its provider default. Neither is a native reading.
    pub auto_memory: Option<bool>,
}

/// What the daemon hands a driver to turn the session's `Auto memory` switch on or off.
#[derive(Debug)]
pub struct UpdateAutoMemoryParams {
    /// The session the switch belongs to.
    pub session: InspectedSession,
    /// The switch the person requested.
    pub is_enabled: bool,
    /// The inspected lead binding's handle, if any. A live conversation supersedes it.
    pub current_handle: Option<String>,
    /// Each conversation the session opened on this provider, newest first, with its home.
    pub conversations: Vec<SessionConversation>,
    /// A canceled caller can stop the press before the first native mutation.
    pub cancel: CancellationToken,
    /// The daemon's stop has the same boundary.
    pub stop: CancellationToken,
}

/// Persistence decides which side of a provider change may become visible.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AutoMemoryStore {
    /// The choice was saved. Publish it on the live session.
    Saved,
    /// The choice was not saved. Reconcile provider writes on the original conversations.
    Failed,
}

/// Keep the same provider authority until the write is settled exactly once.
pub type FinishAutoMemory<'driver> = Box<
    dyn FnOnce(AutoMemoryStore) -> BoxFuture<'driver, Result<(), DriverError>> + Send + 'driver,
>;

/// The provider's part of a press. The live launch choice still awaits persistence.
pub enum AppliedAutoMemory<'driver> {
    /// The caller or daemon stopped before the first provider mutation.
    Canceled,
    /// The provider's answer and its pending settlement.
    Ready {
        /// The preference and when the provider can apply it.
        response: SessionAutoMemoryUpdateResponse,
        /// Settle an active session or a provider write after storage.
        finish: Option<FinishAutoMemory<'driver>>,
        /// Once a provider mutation begins, finish the save or compensation despite cancellation.
        wrote_provider: bool,
    },
}
