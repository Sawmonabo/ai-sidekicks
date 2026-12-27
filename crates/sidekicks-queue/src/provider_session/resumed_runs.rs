//! The provider reports each live run before the resumed binding is recorded.
//! Confirmation of a held answer can arrive with that report or later.

use std::error::Error;
use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::session_control::ResumedRunAnswer;

/// A session the provider resumed, and the provider's answer for each run its resume named.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumedRuns {
    /// The session.
    pub session_id: SessionId,
    /// The returned binding. A deferred resume leaves no running conversation to compare.
    pub binding_id: Option<RuntimeBindingId>,
    /// The provider's answer for each run the resume named, lead and children alike, in the
    /// provider's order.
    pub runs: Vec<ResumedRunAnswer>,
}

/// Settles resumed runs and confirmed answers under the caller's session transition lock.
/// Implementations must not take the session lock again.
pub trait ResumedRunsIngress: Send + Sync {
    /// Compare an idle leg with its durable history before another writer resumes.
    fn return_history<'read>(
        &'read self,
        session_id: sidekicks_contracts::session::id::SessionId,
        leg: &'read sidekicks_provider::runtime_binding::store::RuntimeBinding,
        driver: Arc<dyn ProviderDriver>,
    ) -> BoxFuture<'read, sidekicks_contracts::session::ownership::ConversationWriter>;

    /// Settles each run of `resumed` as the provider's answer for it says, reading what the
    /// provider holds through `driver`. An error leaves the resumed binding unrecorded.
    fn take_resumed_runs(
        &self,
        driver: Arc<dyn ProviderDriver>,
        resumed: ResumedRuns,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;

    /// Moves each answered run to running only at the waiting state and version captured
    /// before dispatch. A retry skips runs that moved and returns any other write failure.
    fn continue_answered_runs(
        &self,
        runs: Vec<(RunId, RunState, i64)>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;
}
