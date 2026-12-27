//! A new session's independent copy of a conversation and a cut that moves an existing session.

use std::collections::BTreeMap;
use std::path::PathBuf;

use futures::future::BoxFuture;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FALLBACK_ACTION_MAX_LEN;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;

use super::{ProviderSessionHandle, ResumeSessionParams};
use crate::driver::contract::error::DriverError;
use crate::driver::contract::params_and_results::SpawnedVersionBindingCarriers;

/// Physical prompt ids that the provider renamed in a verified copy, keyed
/// by the id it used in the original. Merged and unchanged members are omitted.
pub type CopiedPrompts = BTreeMap<QueueItemId, QueueItemId>;

/// A new conversation and its provider's cleanup decision. Only a fully independent
/// conversation may be purged if recording the fork fails.
pub struct ForkedSession {
    /// Identity to bind to the new session.
    pub handle: ProviderSessionHandle,
    /// The copied conversation's physical prompt ids.
    pub prompts: CopiedPrompts,
    /// What to do once the binding transaction finishes.
    pub settlement: ForkSettlement,
}

/// Staged copies can reference files that still belong to the original.
pub enum ForkSettlement {
    /// The driver created an independent conversation.
    PurgeOnFailure,
    /// Settle just the published copy, passing whether the new binding committed.
    Staged(Box<dyn FnOnce(bool) -> BoxFuture<'static, Result<(), DriverError>> + Send>),
}

impl ForkedSession {
    /// A fork with no shared files or staging work.
    pub fn independent(handle: ProviderSessionHandle) -> Self {
        Self {
            handle,
            prompts: CopiedPrompts::new(),
            settlement: ForkSettlement::PurgeOnFailure,
        }
    }
}

/// The inclusive boundary and destination of a fork that leaves its source running.
#[derive(Clone)]
pub struct ForkSessionParams {
    /// The new session.
    pub session_id: SessionId,
    /// The source conversation and the account and settings it runs under.
    pub source: ResumeSessionParams,
    /// The source snapshot's Auto memory choice or the current app default for its provider.
    pub auto_memory: Option<bool>,
    /// The build the source binding recorded, retained when copying without a new process.
    pub source_version: SpawnedVersionBindingCarriers,
    /// The new session's working directory.
    pub working_folder: PathBuf,
    /// The provider's id of the last turn to include, when the transcript records it.
    pub target_turn_id: Option<ProviderTurnId>,
    /// The person's selected message or the prompt that led to the selected reply.
    pub target_message_id: String,
    /// Whether the fork ends at the person's message itself.
    pub is_user_message: bool,
    /// The name chosen for the new session, if any.
    pub name: Option<String>,
}

/// Params of `move_session_to_fork` (gated on `sessionFork`): fork the conversation at
/// `position` and move the session onto the fork. A run has many bindings, so `binding_id` names
/// the leg, resolved by the daemon at dispatch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveSessionToForkParams {
    /// The session.
    pub session_id: SessionId,
    /// The driver's monotonic session position to fork at.
    pub position: SafeInt<0>,
    /// The leg to fork.
    pub binding_id: RuntimeBindingId,
}

/// What a fork did, built by the driver from provider output. An applied fork has already moved
/// the session's binding onto the new conversation; a fork with no confirmed position cannot be
/// written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MoveSessionToForkResult {
    /// The session moved onto the fork.
    Applied {
        /// The fork's session position.
        session_position: SafeInt<0>,
    },
    /// The driver took a fallback instead.
    Degraded {
        /// The fallback it took.
        fallback_action: Option<FreeFormText<PROVIDER_FALLBACK_ACTION_MAX_LEN>>,
    },
}
