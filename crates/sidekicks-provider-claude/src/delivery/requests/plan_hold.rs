//! The plan Claude Code proposes as it asks to leave plan mode, held for the person's verdict: its
//! request is admitted under its own id like a question, the plan handed to the plan record on a
//! task of its own under the id minted here, and the request kept open until a verdict answers it
//! or Claude Code withdraws it. A withdrawal while the record is written is reported once it is. A
//! plan that cannot be recorded is refused at once, and once a newer plan is recorded the held
//! requests of the older plans its record set aside are answered to wait for the person.

use std::sync::{Arc, LazyLock, Mutex};

use futures::FutureExt as _;
use serde_json::{Map, Value};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::plan::{PlanHoldEndedReason, PlanId};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, bound_diagnostic_token, emit_driver_diagnostic,
};
use sidekicks_provider::port::plan::{PlanIntake, ProviderPlan, ProviderPlanHoldEnd, mint_plan_id};
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use uuid::Uuid;

use super::answers::{UNADMITTED_ASK_REASON, compose_claude_ask_deny};
use super::pending::{HeldRequest, RequestTables, UnsentAnswer, write_answer};
use super::{
    AdmitRefusal, ClaudeInboundRequests, ClaudeRequestAnswerError, ClaudeRequestSession,
    record_hand_off_failure,
};
use crate::DESCRIPTOR;
use crate::run::routes::ClaudeBoundRun;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::inbound::ClaudeInboundRequestId;

mod verdict;

// A replacement under the same wire id must follow any earlier take through its commit.
// Unrelated plans still supersede one another in the order their records land.
static PLAN_WRITES: LazyLock<KeyedLock<(SessionId, String)>> = LazyLock::new(KeyedLock::new);

// The wire a plan request arrives on.
const PLAN_REQUEST_WIRE: &str = "control_request/can_use_tool";

// Why a plan that could not be put to the person is refused, which the agent reads in place of a
// verdict.
const PLAN_UNSHOWN_REASON: &str =
    "The plan could not be put to the person, so it was not answered.";

// What a plan the person is still reviewing is answered, so the agent stays in plan mode and waits.
const PLAN_KEPT_REASON: &str =
    "The person is still reviewing the plan. Stop and wait for their next message.";

impl ClaudeInboundRequests {
    /// The id and the recording of the request the session holds open for the plan `plan_id`, from
    /// the moment it is registered with the plan record.
    pub(crate) fn held_plan_request(
        &self,
        session_id: SessionId,
        plan_id: PlanId,
    ) -> Option<(String, Uuid)> {
        self.lock()
            .held_plan(session_id, plan_id)
            .map(|(request_id, admission)| (request_id.to_owned(), admission))
    }

    // Holds the plan the request carries, Claude Code's `plan` text and the plan file it wrote
    // beside it, under a plan id minted before the take, so a verdict finds it once admitted. One
    // with no plan text, no plan record registered, no admission on its run or a take that fails is
    // refused, unless Claude Code let it go meanwhile. The plan record releases superseded
    // requests through the process that admitted each of them.
    pub(super) async fn hold_plan(
        &self,
        session: &ClaudeRequestSession<'_>,
        request_id: ClaudeInboundRequestId,
        run: &ClaudeBoundRun,
        tool_call_id: Option<&str>,
        input: Map<String, Value>,
    ) {
        let session_id = session.stream.session_id();
        let account_id = session.stream.provider_account_id().clone();
        let plan_id = mint_plan_id();
        let held = HeldRequest::Plan { plan_id };
        let (admitted, admission, withdrawn) = match self
            .admit(
                session,
                &request_id,
                run,
                tool_call_id,
                held,
                PLAN_REQUEST_WIRE,
            )
            .await
        {
            Ok(admitted) => admitted,
            // Its run did not take it, yet Claude Code still waits on it, so the plan is denied.
            Err(AdmitRefusal::Refused) => {
                self.answer(
                    session,
                    request_id,
                    &compose_claude_ask_deny(UNADMITTED_ASK_REASON),
                )
                .await;
                return;
            }
            Err(AdmitRefusal::LetGo) => return,
        };
        let request_id = request_id.wire;
        let text = input
            .get("plan")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty());
        let (Some(text), Some(port)) = (text, self.dependencies.plans.port().cloned()) else {
            let cause = if text.is_none() {
                "the request carried no plan text"
            } else {
                "no plan record is registered"
            };
            // The take that never starts ends here, so the session keeps no mark of it.
            let _unrecorded = self
                .lock()
                .end_plan_take(session_id, &request_id, admission, false);
            record_plan_not_recorded(session_id, &account_id, &request_id, cause.to_owned());
            deny_plan_request(
                &self.tables,
                &*session.channel,
                session_id,
                &request_id,
                admission,
                PLAN_UNSHOWN_REASON,
            )
            .await;
            return;
        };
        let plan = ProviderPlan {
            plan_id,
            session_id,
            run_id: run.run_id,
            text: text.to_owned(),
            plan_file_path: read_non_empty_string(&input, "planFilePath")
                .and_then(|path| FilesystemPath::new(path.to_owned()).ok()),
            request_withdrawn: Some(withdrawn),
        };
        let (tables, channel) = (Arc::clone(&self.tables), Arc::clone(&session.channel));
        let line = PLAN_WRITES.try_acquire((session_id, request_id.clone()));
        tokio::spawn(async move {
            let _held = match line {
                Ok(hold) => hold,
                Err(wait) => wait.await,
            };
            let refusal = {
                let tables = Arc::downgrade(&tables);
                let channel = Arc::downgrade(&channel);
                let request_id = request_id.clone();
                async move {
                    if let (Some(tables), Some(channel)) = (tables.upgrade(), channel.upgrade()) {
                        deny_plan_request(
                            &tables,
                            &*channel,
                            session_id,
                            &request_id,
                            admission,
                            PLAN_KEPT_REASON,
                        )
                        .await;
                    }
                }
                .boxed()
            };
            let taken = if let Some(registration) =
                port.requests().register(session_id, plan_id, refusal)
            {
                if !lock(&tables).register_plan(session_id, &request_id, admission, registration) {
                    let _unrecorded =
                        lock(&tables).end_plan_take(session_id, &request_id, admission, false);
                    return;
                }
                port.take_plan(plan).await
            } else {
                Err("another request already holds this plan".into())
            };
            let (ended, is_held) = {
                let mut tables = lock(&tables);
                let ended = tables.end_plan_take(
                    session_id,
                    &request_id,
                    admission,
                    matches!(taken, Ok(PlanIntake::Recorded)),
                );
                let is_held = tables.is_pending(session_id, &request_id, admission);
                (ended, is_held)
            };
            if let Err(error) = taken {
                record_plan_not_recorded(
                    session_id,
                    &account_id,
                    &request_id,
                    describe_error(error.as_ref()),
                );
                // One Claude Code let go of meanwhile is not answered, since its id may already
                // name a new request.
                if is_held {
                    deny_plan_request(
                        &tables,
                        &*channel,
                        session_id,
                        &request_id,
                        admission,
                        PLAN_UNSHOWN_REASON,
                    )
                    .await;
                }
                return;
            }
            if let Some(reason) = ended
                && let Err(error) = port
                    .end_plan_hold(ProviderPlanHoldEnd {
                        session_id,
                        plan_id,
                        reason,
                    })
                    .await
            {
                record_hand_off_failure(session_id, admitted, error.as_ref());
            }
        });
    }
}

/// The end of the hold on the plan `plan_id` whose request Claude Code withdrew.
pub(super) fn withdrawn_hold_end(session_id: SessionId, plan_id: PlanId) -> ProviderPlanHoldEnd {
    ProviderPlanHoldEnd {
        session_id,
        plan_id,
        reason: PlanHoldEndedReason::Withdrawn,
    }
}

// Answers the plan request recorded as `admission` `deny` with `message` and lets it go; one whose
// answer could not be written is let go too, since nothing else will answer it.
async fn deny_plan_request(
    tables: &Mutex<RequestTables>,
    channel: &dyn ClaudeProcessChannel,
    session_id: SessionId,
    request_id: &str,
    admission: Uuid,
    message: &str,
) {
    let denial = compose_claude_ask_deny(message);
    if let Err(error) = write_answer(
        tables,
        channel,
        session_id,
        request_id,
        admission,
        &denial,
        UnsentAnswer::StopProcess,
    )
    .await
        && !matches!(error, ClaudeRequestAnswerError::NotHeld { .. })
    {
        record_hand_off_failure(session_id, "plan", &error);
    }
}

// Records a plan request refused because its plan could not be recorded, and why.
fn record_plan_not_recorded(
    session_id: SessionId,
    account_id: &ProviderAccountId,
    request_id: &str,
    cause: String,
) {
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: Some(account_id.clone()),
        kind: DriverDiagnosticKind::PlanNotRecorded,
        raw_wire_type: Some(PLAN_REQUEST_WIRE.to_owned()),
        disposition_reason: cause,
        details: Map::from_iter([
            ("sessionId".to_owned(), Value::from(session_id.to_string())),
            (
                "requestId".to_owned(),
                Value::from(bound_diagnostic_token(request_id)),
            ),
        ]),
    });
}

#[cfg(test)]
mod tests;
