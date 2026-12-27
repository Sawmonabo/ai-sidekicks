//! The requests each session holds pending: recorded before they are attributed, so a withdrawal
//! that comes first finds them, marked once handed on to their service, and closed by an answer or
//! a withdrawal. The last close tells all waiters. Withdrawal and supersession cancel a card
//! still opening. A plan's take reports withdrawal once it has recorded the plan.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};
use sidekicks_contracts::plan::{PlanHoldEndedReason, PlanId};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, bound_diagnostic_token, emit_driver_diagnostic,
};
use sidekicks_provider::driver::session_control::ResumedRequests;
use sidekicks_provider::port::permission_ask::{AgentNoteGrant, ProviderRuleNotKeptError};
use sidekicks_provider::port::plan::PlanRegistration;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::answers::compose_claude_ask_deny;
use super::tool_server_form::ClaudeHeldForm;
use super::{ClaudeHeldAsk, ClaudeHeldQuestion, ClaudeRequestAnswerError, ClaudeRequestSession};
use crate::DESCRIPTOR;
use crate::session::errors::ClaudeSessionError;
use crate::session::transport::channel::{ClaudeControlGuard, ClaudeProcessChannel};
use crate::session::transport::inbound::{ClaudeInboundRequestId, raw_answer};
use crate::session::transport::user_message::{ClaudeWriteAttempt, ClaudeWriteDelivery};

/// What a pending request holds the person's answer for.
#[derive(Clone, Debug)]
pub(super) enum HeldRequest {
    /// A tool ask.
    Ask(ClaudeHeldAsk),
    /// A question.
    Question(ClaudeHeldQuestion),
    /// A tool server's form.
    Form(ClaudeHeldForm),
    /// A plan, held for its verdict under the id its record is written under.
    Plan {
        /// The plan's id.
        plan_id: PlanId,
    },
}

/// A request recorded before it is attributed; `admission` tells this recording from a later one
/// under the same id, and `is_handed_on` says its service has it, so a withdrawal is handed on too.
pub(super) struct PendingRequest {
    /// What it holds the answer for.
    pub(super) held: HeldRequest,
    /// The run that admitted the request.
    run_id: RunId,
    /// Unique service key, independent of the id Claude Code can reuse.
    pub(super) admission: Uuid,
    /// Whether its service has it: an ask, a question or a form once admitted, a plan once its take
    /// recorded it.
    pub(super) is_handed_on: bool,
    /// Withdraw a card still opening when Claude Code withdraws or replaces this request.
    let_go: CancellationToken,
    // A service refusal must wait for any answer already on its way to the same request.
    answer: Arc<tokio::sync::Mutex<AnswerState>>,
    // A newer plan can come from another process. Keep the registration only until close.
    plan: Option<Arc<PlanRegistration>>,
}

#[derive(Default)]
enum AnswerState {
    #[default]
    Ready,
    // If the writer's future was dropped, the next caller cannot assume the write was unsent.
    Unconfirmed,
}

/// What to do when no part of the answer reached Claude Code.
pub(super) enum UnsentAnswer {
    /// The caller can retry the same answer.
    KeepPending,
    /// Keep the ask pending for intake's refusal if the grant expires before writing.
    AgentNote(Arc<AgentNoteGrant>),
    /// Deny on the same request if its tool changed before the first byte.
    Mcp {
        /// Whether this approval still belongs to the original call.
        current: ClaudeControlGuard,
        /// A substituted answer cannot commit a standing rule.
        saving: bool,
    },
    /// A failed hand-off left nobody to retry the refusal.
    StopProcess,
}

// Where a held plan's take stands while it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlanTake {
    Running,
    // Claude Code withdrew the request meanwhile, which the take reports once it recorded the plan.
    Withdrawn,
}

// One session's pending requests, the waiters told when the last one closes, and the plan takes
// still running, by their recording's admission.
#[derive(Default)]
struct SessionRequests {
    pending: HashMap<String, PendingRequest>,
    on_closed: Vec<oneshot::Sender<()>>,
    plan_takes: HashMap<Uuid, PlanTake>,
}

impl SessionRequests {
    fn cancel(&mut self, request: &PendingRequest) {
        request.let_go.cancel();
        if let Some(take) = self.plan_takes.get_mut(&request.admission) {
            *take = PlanTake::Withdrawn;
        }
    }
}

/// Every session's pending requests.
#[derive(Default)]
pub(super) struct RequestTables {
    by_session: HashMap<SessionId, SessionRequests>,
}

impl HeldRequest {
    /// The kind a failed hand-off is recorded under.
    pub(super) fn kind(&self) -> &'static str {
        match self {
            Self::Ask(_) => "permissionAsk",
            Self::Question(_) | Self::Form(_) => "question",
            Self::Plan { .. } => "plan",
        }
    }
}

impl super::ClaudeInboundRequests {
    /// Only the current admission can continue holding its question or approval.
    pub(crate) fn retained_requests(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> ResumedRequests {
        let mut retained = ResumedRequests::default();
        let tables = self.lock();
        let Some(requests) = tables.by_session.get(&session_id) else {
            return retained;
        };
        for pending in requests.pending.values() {
            if pending.run_id != run_id || !pending.is_handed_on || pending.let_go.is_cancelled() {
                continue;
            }
            let key = pending.admission.to_string();
            match &pending.held {
                HeldRequest::Ask(_) => {
                    if let Some(port) = self.dependencies.permission_asks.port()
                        && let Some(id) = port.held_ask(run_id, &key)
                    {
                        retained.approvals.insert(id);
                    }
                }
                HeldRequest::Question(_) | HeldRequest::Form(_) => {
                    if let Some(port) = self.dependencies.questions.port()
                        && let Some(id) = port.held_question(session_id, run_id, &key)
                    {
                        retained.questions.insert(id);
                    }
                }
                HeldRequest::Plan { .. } => {}
            }
        }
        retained
    }
}

impl RequestTables {
    /// A repeated wire id replaces a request. The old service must only withdraw its own card.
    pub(super) fn record(
        &mut self,
        session_id: SessionId,
        run_id: RunId,
        request_id: &ClaudeInboundRequestId,
        held: HeldRequest,
    ) -> (Uuid, Option<PendingRequest>) {
        let admission = mint_uuid_v7();
        let requests = self.by_session.entry(session_id).or_default();
        let prior = requests.pending.insert(
            request_id.wire.clone(),
            PendingRequest {
                held,
                run_id,
                admission,
                is_handed_on: false,
                let_go: request_id.withdrawn.clone(),
                answer: Arc::default(),
                plan: None,
            },
        );
        if let Some(prior) = &prior {
            requests.cancel(prior);
        }
        (admission, prior)
    }

    /// Resolve a card's service key to its original wire request on the admitting run.
    pub(super) fn delivery(
        &self,
        session_id: SessionId,
        run_id: RunId,
        key: &str,
    ) -> Option<(ClaudeInboundRequestId, HeldRequest, Uuid)> {
        let admission = Uuid::parse_str(key).ok()?;
        self.by_session
            .get(&session_id)?
            .pending
            .iter()
            .find(|(_, request)| {
                request.is_handed_on
                    && !request.let_go.is_cancelled()
                    && request.run_id == run_id
                    && request.admission == admission
            })
            .map(|(id, request)| {
                (
                    ClaudeInboundRequestId::held(id.clone(), request.let_go.clone()),
                    request.held.clone(),
                    admission,
                )
            })
    }

    /// Marks the recording `admission` handed on and answers its letting go, which a question's
    /// take waits on; `None` when it was closed or recorded again. A plan is marked as its take
    /// starting instead, since its service has it only once the take recorded it.
    pub(super) fn mark_handed_on(
        &mut self,
        session_id: SessionId,
        request_id: &str,
        admission: Uuid,
    ) -> Option<CancellationToken> {
        let requests = self.by_session.get_mut(&session_id)?;
        let pending = requests
            .pending
            .get_mut(request_id)
            .filter(|pending| pending.admission == admission)?;
        match pending.held {
            HeldRequest::Ask(_) | HeldRequest::Question(_) | HeldRequest::Form(_) => {
                pending.is_handed_on = true;
            }
            HeldRequest::Plan { .. } => {
                requests.plan_takes.insert(admission, PlanTake::Running);
            }
        }
        Some(pending.let_go.clone())
    }

    /// Attach a refusal only to the request that started this take.
    pub(super) fn register_plan(
        &mut self,
        session_id: SessionId,
        request_id: &str,
        admission: Uuid,
        registration: PlanRegistration,
    ) -> bool {
        let Some(pending) = self
            .by_session
            .get_mut(&session_id)
            .and_then(|requests| requests.pending.get_mut(request_id))
            .filter(|pending| pending.admission == admission && !pending.let_go.is_cancelled())
        else {
            return false;
        };
        pending.plan = Some(Arc::new(registration));
        true
    }

    /// Marks a recorded plan handed on. Report withdrawal during the take or a process
    /// that ended before its run could see the recorded plan.
    pub(super) fn end_plan_take(
        &mut self,
        session_id: SessionId,
        request_id: &str,
        admission: Uuid,
        is_recorded: bool,
    ) -> Option<PlanHoldEndedReason> {
        let Some(requests) = self.by_session.get_mut(&session_id) else {
            return is_recorded.then_some(PlanHoldEndedReason::RunEnded);
        };
        let take = requests.plan_takes.remove(&admission);
        if !is_recorded {
            return None;
        }
        if let Some(pending) = requests
            .pending
            .get_mut(request_id)
            .filter(|pending| pending.admission == admission)
        {
            pending.is_handed_on = true;
        }
        match take {
            Some(PlanTake::Running) => None,
            Some(PlanTake::Withdrawn) => Some(PlanHoldEndedReason::Withdrawn),
            None => Some(PlanHoldEndedReason::RunEnded),
        }
    }

    /// The id and the recording of the request held for the plan `plan_id`.
    pub(super) fn held_plan(&self, session_id: SessionId, plan_id: PlanId) -> Option<(&str, Uuid)> {
        self.by_session
            .get(&session_id)?
            .pending
            .iter()
            .filter(|(_, pending)| pending.plan.is_some())
            .find(|(_, pending)| {
                matches!(pending.held, HeldRequest::Plan { plan_id: held } if held == plan_id)
            })
            .map(|(request_id, pending)| (request_id.as_str(), pending.admission))
    }

    /// Whether the recording `admission` is still pending.
    pub(super) fn is_pending(
        &self,
        session_id: SessionId,
        request_id: &str,
        admission: Uuid,
    ) -> bool {
        self.by_session
            .get(&session_id)
            .and_then(|requests| requests.pending.get(request_id))
            .is_some_and(|pending| pending.admission == admission)
    }

    /// Remove the pending entry. The last close tells every waiter.
    pub(super) fn close(
        &mut self,
        session_id: SessionId,
        request_id: &str,
    ) -> Option<PendingRequest> {
        let requests = self.by_session.get_mut(&session_id)?;
        let closed = requests.pending.remove(request_id)?;
        // An automatic answer can close an ask while the approval service still takes it.
        // It must not be withdrawn as a side effect of its own answer.
        // A refused admission still needs the wire id for a direct denial.
        if closed.is_handed_on && !matches!(closed.held, HeldRequest::Ask(_)) {
            closed.let_go.cancel();
        }
        if requests.pending.is_empty() {
            for waiter in requests.on_closed.drain(..) {
                // A waiter that stopped waiting needs no word.
                waiter.send(()).unwrap_or(());
            }
        }
        Some(closed)
    }

    /// Closes a request Claude Code withdrew, as [`Self::close`] does; a plan whose take still runs
    /// is marked withdrawn, so its take reports it.
    pub(super) fn withdraw(
        &mut self,
        session_id: SessionId,
        request_id: &str,
    ) -> Option<PendingRequest> {
        let withdrawn = self.close(session_id, request_id)?;
        self.by_session.get_mut(&session_id)?.cancel(&withdrawn);
        Some(withdrawn)
    }

    /// How many of the session's requests are open.
    pub(super) fn open_count(&self, session_id: SessionId) -> usize {
        self.by_session
            .get(&session_id)
            .map_or(0, |requests| requests.pending.len())
    }

    /// A receiver told once the session's last open ask closes; `None` when none is open.
    pub(super) fn wait_closed(&mut self, session_id: SessionId) -> Option<oneshot::Receiver<()>> {
        let requests = self.by_session.get_mut(&session_id)?;
        if requests.pending.is_empty() {
            return None;
        }
        let (sender, receiver) = oneshot::channel();
        requests.on_closed.push(sender);
        Some(receiver)
    }

    /// Takes every request the session holds and lets each go, letting its waiters go unanswered;
    /// a plan take still running can detect the lost admission when it commits.
    pub(super) fn take_session(
        &mut self,
        session_id: SessionId,
    ) -> HashMap<String, PendingRequest> {
        let pending = self
            .by_session
            .remove(&session_id)
            .map_or_default(|requests| requests.pending);
        for request in pending.values() {
            request.let_go.cancel();
        }
        pending
    }
}

/// Write at most one answer for this admission. An uncertain write closes the request and
/// stops the process. Only a confirmed write can authorize keeping a rule.
pub(super) async fn write_answer(
    tables: &Mutex<RequestTables>,
    channel: &dyn ClaudeProcessChannel,
    session_id: SessionId,
    request_id: &str,
    admission: Uuid,
    answer: &Value,
    unsent: UnsentAnswer,
) -> Result<(), ClaudeRequestAnswerError> {
    let not_held = |sent| ClaudeRequestAnswerError::NotHeld {
        request_id: bound_diagnostic_token(request_id).to_owned(),
        sent,
    };
    let (withdrawn, writing, plan) = lock(tables)
        .by_session
        .get(&session_id)
        .and_then(|requests| requests.pending.get(request_id))
        .filter(|pending| pending.admission == admission)
        .map(|pending| {
            (
                pending.let_go.clone(),
                Arc::clone(&pending.answer),
                pending.plan.clone(),
            )
        })
        .ok_or_else(|| not_held(false))?;
    let mut state = writing.lock().await;
    // Supersession consumes the registration's refusal. Only verdicts need to check
    // that the original plan can still be answered.
    let verdict = match (&plan, &unsent) {
        (Some(plan), UnsentAnswer::KeepPending) => {
            Some(plan.answer().await.ok_or_else(|| not_held(false))?)
        }
        (None, UnsentAnswer::KeepPending)
        | (_, UnsentAnswer::StopProcess | UnsentAnswer::AgentNote(_) | UnsentAnswer::Mcp { .. }) => {
            None
        }
    };
    if withdrawn.is_cancelled() || !lock(tables).is_pending(session_id, request_id, admission) {
        return Err(not_held(false));
    }
    let mut attempt = match *state {
        AnswerState::Ready => {
            let mut id = ClaudeInboundRequestId::held(request_id.to_owned(), withdrawn.clone());
            match &unsent {
                UnsentAnswer::AgentNote(grant) => id.agent_notes = Some(Arc::clone(grant)),
                UnsentAnswer::Mcp { current, .. } => id.tool = Some(Arc::clone(current)),
                UnsentAnswer::KeepPending | UnsentAnswer::StopProcess => {}
            }
            *state = AnswerState::Unconfirmed;
            channel
                .answer_inbound_request(id, Ok(raw_answer(answer)))
                .await
        }
        AnswerState::Unconfirmed => ClaudeWriteAttempt::Failed {
            delivery: ClaudeWriteDelivery::Indeterminate,
            cause: io::Error::new(
                io::ErrorKind::Interrupted,
                "the previous answer was interrupted before delivery was confirmed",
            ),
        },
    };
    drop(verdict);
    // A tool guard can interrupt an unsent approval. Resolve Claude's original
    // request with a refusal while still holding the one answer slot. A partial
    // reply or a provider withdrawal never takes this path.
    let mut withheld = None;
    if let UnsentAnswer::Mcp { saving, .. } = &unsent
        && let ClaudeWriteAttempt::Failed {
            delivery: ClaudeWriteDelivery::Unsent,
            cause,
        } = &attempt
        && cause.kind() == io::ErrorKind::Interrupted
        && !withdrawn.is_cancelled()
        && lock(tables).is_pending(session_id, request_id, admission)
    {
        let reason = crate::session::mcp_server_readings::ClaudeMcpGrant::WITHHELD;
        withheld = saving.then_some(reason);
        let id = ClaudeInboundRequestId::held(request_id.to_owned(), withdrawn.clone());
        attempt = channel
            .answer_inbound_request(id, Ok(raw_answer(&compose_claude_ask_deny(reason))))
            .await;
    }
    match attempt {
        ClaudeWriteAttempt::Written => {}
        ClaudeWriteAttempt::Failed {
            delivery: ClaudeWriteDelivery::Unsent,
            cause,
        } => {
            if withdrawn.is_cancelled() {
                return Err(not_held(false));
            }
            match unsent {
                UnsentAnswer::KeepPending
                | UnsentAnswer::AgentNote(_)
                | UnsentAnswer::Mcp { .. } => *state = AnswerState::Ready,
                UnsentAnswer::StopProcess => {
                    if close_recording(tables, session_id, request_id, admission) {
                        channel.terminate().await;
                    }
                }
            }
            return Err(ClaudeSessionError::InputUnwritable(cause).into());
        }
        ClaudeWriteAttempt::Failed {
            delivery: ClaudeWriteDelivery::Indeterminate,
            cause,
        } => {
            close_recording(tables, session_id, request_id, admission);
            channel.terminate().await;
            return Err(ClaudeRequestAnswerError::WriteCut(cause));
        }
    }
    if !close_recording(tables, session_id, request_id, admission) {
        return Err(not_held(true));
    }
    if let Some(reason) = withheld {
        return Err(ProviderRuleNotKeptError::Failed(Box::new(io::Error::other(reason))).into());
    }
    Ok(())
}

// Closes the recording `admission` of `request_id`, if it is the one still pending.
fn close_recording(
    tables: &Mutex<RequestTables>,
    session_id: SessionId,
    request_id: &str,
    admission: Uuid,
) -> bool {
    let mut tables = lock(tables);
    // An ordered withdrawal can still be queued. Leave its service key for the listener.
    let pending = tables
        .by_session
        .get(&session_id)
        .and_then(|requests| requests.pending.get(request_id))
        .is_some_and(|pending| pending.admission == admission && !pending.let_go.is_cancelled());
    if pending {
        tables.close(session_id, request_id);
    }
    pending
}

/// A request no run owns must stay pending at Claude Code.
pub(super) fn record_unattributed(
    session: &ClaudeRequestSession<'_>,
    subtype: &str,
    request_id: &str,
) {
    let request_id = bound_diagnostic_token(request_id);
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: Some(session.stream.provider_account_id()),
        kind: DriverDiagnosticKind::UnmappedWireKind,
        raw_wire_type: Some(format!("control_request/{subtype}")),
        disposition_reason: "a request without a matching run stays pending at Claude Code"
            .to_owned(),
        details: Map::from_iter([
            (
                "sessionId".to_owned(),
                Value::from(session.stream.session_id().to_string()),
            ),
            ("requestId".to_owned(), Value::from(request_id)),
        ]),
    });
}
