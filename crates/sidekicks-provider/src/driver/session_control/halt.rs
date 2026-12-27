//! Ownership of a conflicting resumed turn and the cards its live requests still hold.

use std::collections::HashSet;

use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::question::QuestionId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::wire::text::NonEmptyText;

use super::ResumedBinding;

/// The actor and run that a resume actually returned. A helper must match its own route.
pub struct ResumedRunHalt {
    /// The process being compared.
    pub binding: ResumedBinding,
    /// An in-place resume can leave an existing turn on its original recorded leg.
    pub recorded_binding: RuntimeBindingId,
    /// The conflicting run.
    pub run_id: RunId,
    /// The provider's helper identity, absent for the lead.
    pub subagent_id: Option<SubagentId>,
    /// Whether the provider reported an active turn to interrupt.
    pub interrupt: bool,
}

/// Existing card identities still attached to a live delivery after the halt.
#[derive(Default)]
pub struct ResumedRequests {
    /// A stop was accepted. A turn already ended keeps its own end reason.
    pub interrupted: bool,
    /// Questions identified by the question owner after any reattachment.
    pub questions: HashSet<QuestionId>,
    /// The approval owner's per-run ask ids, independent of transport request ids.
    pub approvals: HashSet<NonEmptyText>,
}
