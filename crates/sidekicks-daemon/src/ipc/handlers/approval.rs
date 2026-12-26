//! The `approval.*` methods a client calls: a card's answer, from the calling device, an orphaned
//! answer continuing its held lead; the session's asks; the rules in force on a session and the
//! revoke of one; and `Allow once` on a block by the provider's own reviewer.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_approval::permission_asks::PermissionAsks;
use sidekicks_approval::projection::read::{ApprovalProjectionReadError, read_approval_projection};
use sidekicks_approval::reviewer_denials::{DenialOverrideError, ReviewerDenials};
use sidekicks_approval::rules::ApprovalRules;
use sidekicks_contracts::approval::{
    ApprovalDenialOverride, ApprovalList, ApprovalListRequest, ApprovalListResponse,
    ApprovalResolve, ApprovalRuleList, ApprovalRuleRevoke,
};
use sidekicks_contracts::method::Method as _;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_provider::driver::ports::LeadWake;
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_queue::error::driver_failure_answer;
use sidekicks_queue::service::RunQueue;
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::events::log_service::EventAppendError;
use sidekicks_store::events::session::appender::SessionEventAppendError;

/// The statements `approval.list` prepares on a read connection: whether the session exists, the
/// place of the ask a page continues after, and its asks.
pub(crate) const APPROVAL_METHODS_STATEMENT_CAPACITY: usize = 3;

/// What the approval methods read and act through.
pub(crate) struct ApprovalMethodSources {
    /// The read pool the session's asks are read from.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// Records a card's answer and carries it back to whoever holds the call.
    pub(crate) permission_asks: Arc<PermissionAsks>,
    /// Lists and revokes the rules in force.
    pub(crate) rules: Arc<ApprovalRules>,
    /// Allows a reviewer's block once.
    pub(crate) reviewer_denials: Arc<ReviewerDenials>,
    /// Continues a lead the restart held once its orphaned answers are given, and runs an
    /// `Allow once` outside every hold on the session's lead.
    pub(crate) queue: Arc<RunQueue>,
}

/// A read of the session's asks did not run: a cursor the session does not hold, else a fault in
/// the daemon.
#[derive(Debug, thiserror::Error)]
enum ApprovalListReadError {
    /// SQLite refused the session's read.
    #[error("the session of an approval list could not be read")]
    Read(#[from] rusqlite::Error),
    /// The asks could not be read, or a stored ask does not read as one.
    #[error(transparent)]
    Projection(#[from] ApprovalProjectionReadError),
    /// The read pool did not run the read.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
}

/// Registers `approval.resolve`, `approval.list`, `approval.rule.list`, `approval.rule.revoke` and
/// `approval.denial.override` over `sources`. An answer with no calling device is a fault in the
/// daemon, answered as an internal error; an orphaned answer is answered once it is recorded, its
/// lead's continue run after on the queue's own task. An `Allow once`, which can open the lead's
/// turn, runs outside every undo's and compaction's hold on the session's lead. Fails the start
/// when one is already registered.
pub(crate) fn register_approval_methods(
    registry: &mut MethodRegistryBuilder,
    sources: &Arc<ApprovalMethodSources>,
) -> Result<(), RegistrationError> {
    let resolve_sources = Arc::clone(sources);
    registry.register::<ApprovalResolve, _>(move |request, context: HandlerContext| {
        let sources = Arc::clone(&resolve_sources);
        async move {
            let device_id = context.calling_device(ApprovalResolve::DESCRIPTOR.method)?;
            let resolved = sources.permission_asks.resolve(&request, device_id).await?;
            if let Some((session_id, run_id)) = resolved.orphaned {
                sources.queue.continue_after_answer(
                    session_id,
                    run_id,
                    RunStateEntry::WaitingForApproval,
                );
            }
            Ok(resolved.response)
        }
        .boxed()
    })?;
    let list_sources = Arc::clone(sources);
    registry.register::<ApprovalList, _>(move |request, _context: HandlerContext| {
        let sources = Arc::clone(&list_sources);
        async move { list_approvals(&sources.pool, request).await }.boxed()
    })?;
    let rule_list_sources = Arc::clone(sources);
    registry.register::<ApprovalRuleList, _>(move |request, _context: HandlerContext| {
        let sources = Arc::clone(&rule_list_sources);
        async move { Ok(sources.rules.list(request.session_id).await?) }.boxed()
    })?;
    let revoke_sources = Arc::clone(sources);
    registry.register::<ApprovalRuleRevoke, _>(move |request, _context: HandlerContext| {
        let sources = Arc::clone(&revoke_sources);
        async move { Ok(sources.rules.revoke(request.rule_id).await?) }.boxed()
    })?;
    let override_sources = Arc::clone(sources);
    registry.register::<ApprovalDenialOverride, _>(move |request, _context: HandlerContext| {
        let sources = Arc::clone(&override_sources);
        async move {
            let overridden = sources
                .queue
                .run_with_lead_free(request.session_id, LeadWake::IfNeeded, |_| {
                    sources.reviewer_denials.override_denial(&request)
                })
                .await?;
            overridden.map_err(denial_override_answer)
        }
        .boxed()
    })
}

// What a refused or failed `Allow once` answers: a refusal by its code, the session's refusal of
// the record among them; a driver's failure as `driver_failure_answer` says, a failed wake of the
// session's process among them; the rest are faults in the daemon.
fn denial_override_answer(error: DenialOverrideError) -> HandlerError {
    match error {
        DenialOverrideError::Refused(refusal) => HandlerError::Refused(refusal),
        DenialOverrideError::Append(SessionEventAppendError::Append(
            EventAppendError::SessionWriteRefused(refusal),
        )) => HandlerError::Refused(refusal.into()),
        DenialOverrideError::Driver(driver) => driver_failure_answer(driver),
        fault @ (DenialOverrideError::Read(_)
        | DenialOverrideError::Pool(_)
        | DenialOverrideError::StoredDenial(_)
        | DenialOverrideError::NoBinding { .. }
        | DenialOverrideError::Draft(_)
        | DenialOverrideError::Append(_)) => HandlerError::Internal(Box::new(fault)),
    }
}

impl From<ApprovalListReadError> for HandlerError {
    fn from(error: ApprovalListReadError) -> Self {
        match error {
            ApprovalListReadError::Projection(ApprovalProjectionReadError::Refused(refusal)) => {
                Self::Refused(refusal)
            }
            fault @ (ApprovalListReadError::Read(_)
            | ApprovalListReadError::Projection(
                ApprovalProjectionReadError::Database(_)
                | ApprovalProjectionReadError::Measure(_)
                | ApprovalProjectionReadError::StateAndAnswerDisagree { .. },
            )
            | ApprovalListReadError::Pool(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

// One page of the session's asks, read with the session's existence in one read, so a session the
// daemon does not hold is refused rather than answered with no asks.
async fn list_approvals(
    pool: &DatabaseReadPool,
    request: ApprovalListRequest,
) -> Result<ApprovalListResponse, HandlerError> {
    let session_id = request.session_id;
    let listed = pool
        .read(
            ReadLength::Short,
            move |reader| -> Result<_, ApprovalListReadError> {
                if !session_exists(reader, &request.session_id)? {
                    return Ok(None);
                }
                Ok(Some(read_approval_projection(reader, &request)?))
            },
        )
        .await?;
    listed.ok_or_else(|| session_not_found(&session_id).into())
}
