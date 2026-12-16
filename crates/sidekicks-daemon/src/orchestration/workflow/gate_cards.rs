//! A workflow's approval waits as approval cards: each wait's card raised once in its run's session
//! under its workflow's name, withdrawn once its wait ends unanswered, and the card's answer made
//! the gate's answer, which the engine settles with the card in the step's own write.

use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::json;
use sidekicks_approval::service::ApprovalService;
use sidekicks_approval::workflow_gate::{
    ApprovalWaitAnswer, ApprovalWaitOutcome, ApprovalWaits, WorkflowGateCardAsk,
};
use sidekicks_contracts::approval::{ApprovalCategory, ApprovalDecision};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::{UuidTextForm, mint_uuid_v7};
use sidekicks_contracts::wire::text::{FreeFormText, NonEmptyText};
use sidekicks_contracts::workflow::definition::document::WorkflowNodeId;
use sidekicks_contracts::workflow::run::gate_resolution::{
    WorkflowGateApprovalCategory, WorkflowGateKind, WorkflowGateResolutionId,
};
use sidekicks_workflow::engine::ports::{
    ApprovalCardRaiser, PortError, WorkflowApprovalCardRequest,
};
use sidekicks_workflow::engine::waits::PersonWaitRefusal;
use sidekicks_workflow::engine::waits::answers::WaitAnswerError;
use sidekicks_workflow::runs::gate_resolution::{ApprovalCardAnswer, WorkflowGateAnswer};

use super::WorkflowAnswers;
use rusqlite::OptionalExtension as _;
use sidekicks_approval::permission_asks::PermissionAsks;
use sidekicks_contracts::approval::{ApprovalRequestId, ApprovalResolveRequest, ApprovalState};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::run::step::methods::{
    WorkflowGateResolve, WorkflowGateResolveResponse,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::workflow_run::workflow_run_not_found;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::text_column;

/// Raises and withdraws workflow approval cards.
pub(super) struct WorkflowGateCards {
    pub(super) approvals: Arc<ApprovalService>,
}

impl ApprovalCardRaiser for WorkflowGateCards {
    fn raise(&self, request: WorkflowApprovalCardRequest) -> BoxFuture<'_, Result<(), PortError>> {
        async move {
            let ask = WorkflowGateCardAsk {
                session_id: request.session_id,
                workflow_run_id: request.run_id,
                wait_id: request.wait_id,
                node_id: request.step.map(|step| step.node_id),
                workflow_name: FreeFormText::new(request.workflow_name.into_string())?,
                prompt: NonEmptyText::new(request.prompt.as_str().to_owned())
                    .expect("composed text holds a code point"),
            };
            self.approvals.raise_workflow_gate(ask).await?;
            Ok(())
        }
        .boxed()
    }

    fn withdraw(
        &self,
        session_id: SessionId,
        wait_ids: Vec<UuidTextForm>,
    ) -> BoxFuture<'_, Result<Vec<Result<(), PortError>>, PortError>> {
        async move {
            let withdrawn = self
                .approvals
                .withdraw_workflow_gates(session_id, wait_ids)
                .await?;
            Ok(withdrawn
                .into_iter()
                .map(|card| card.map_err(PortError::from))
                .collect())
        }
        .boxed()
    }
}

impl ApprovalWaits for WorkflowAnswers {
    fn answer_wait(
        &self,
        answer: ApprovalWaitAnswer,
    ) -> BoxFuture<'_, Result<ApprovalWaitOutcome, Box<dyn Error + Send + Sync>>> {
        async move {
            let engine = self.0.upgrade().ok_or(WaitAnswerError::Closed)?;
            let wait_id = answer.wait_id;
            let (gate, card) = gate_answer(answer);
            let answered = match (gate.gate, gate.outcome) {
                (WorkflowGateKind::HumanApproval, _) => {
                    engine.answers.answer_gate(wait_id, gate, card).await
                }
                (WorkflowGateKind::Chain, ApprovalDecision::Approved) => {
                    engine.answers.keep_going(gate, card).await
                }
                (WorkflowGateKind::Chain, ApprovalDecision::Rejected) => {
                    return Ok(if engine.decline_chain(gate, card).await? {
                        ApprovalWaitOutcome::Settled
                    } else {
                        ApprovalWaitOutcome::NotWaiting
                    });
                }
            };
            wait_outcome(answered)
        }
        .boxed()
    }
}

/// How the card reads the engine's answer `answered` to its wait: settled when the step's write
/// committed, not waiting when its held run's step had left the wait; a wait no held run waits on
/// and a closed engine are errors, the card left pending.
fn wait_outcome(
    answered: Result<(), WaitAnswerError>,
) -> Result<ApprovalWaitOutcome, Box<dyn Error + Send + Sync>> {
    match answered {
        Ok(()) => Ok(ApprovalWaitOutcome::Settled),
        Err(WaitAnswerError::Refused(PersonWaitRefusal::NotWaiting)) => {
            Ok(ApprovalWaitOutcome::NotWaiting)
        }
        Err(refused @ WaitAnswerError::Refused(PersonWaitRefusal::NotHeld)) => Err(refused.into()),
        Err(closed @ WaitAnswerError::Closed) => Err(closed.into()),
    }
}

/// The gate's answer and the card's own that `answer` makes: a step's card answers its
/// `human.approval` gate naming its node, and a chain's card its chain gate naming none, under a
/// freshly minted resolution id; the decision's context holds the card's scope, its resource and
/// the person's decline words where they typed some.
fn gate_answer(answer: ApprovalWaitAnswer) -> (WorkflowGateAnswer, ApprovalCardAnswer) {
    let ApprovalWaitAnswer {
        approval_request_id,
        workflow_run_id,
        node_id,
        category,
        scope,
        resource_descriptor,
        decision,
        decline_reason,
        device_id,
        resolved_at,
        statements,
        event,
        ..
    } = answer;
    let mut decision_context = json!({ "scope": scope, "resourceDescriptor": resource_descriptor });
    if let Some(words) = decline_reason {
        decision_context["declineReason"] = json!(words);
    }
    let gate = WorkflowGateAnswer {
        gate_resolution_id: WorkflowGateResolutionId::try_from(mint_uuid_v7())
            .expect("a minted UUID is an answer's id"),
        workflow_run_id,
        gate: match node_id {
            Some(_) => WorkflowGateKind::HumanApproval,
            None => WorkflowGateKind::Chain,
        },
        node_id,
        approval_category: Some(gate_category(category)),
        approval_request_id,
        outcome: decision,
        device_id,
        resolved_at,
        decision_context: serde_json::from_value(decision_context)
            .expect("the decision's context is a record"),
    };
    (gate, ApprovalCardAnswer { statements, event })
}

/// The gate row's word for the card's category.
fn gate_category(category: ApprovalCategory) -> WorkflowGateApprovalCategory {
    match category {
        ApprovalCategory::ToolExecution => WorkflowGateApprovalCategory::ToolExecution,
        ApprovalCategory::FileWrite => WorkflowGateApprovalCategory::FileWrite,
        ApprovalCategory::NetworkAccess => WorkflowGateApprovalCategory::NetworkAccess,
        ApprovalCategory::DestructiveGit => WorkflowGateApprovalCategory::DestructiveGit,
        ApprovalCategory::Gate => WorkflowGateApprovalCategory::Gate,
    }
}

#[cfg(test)]
mod tests;

/// Routes the step panel through the same pending approval card as a session answer.
pub(super) fn register(
    builder: &mut MethodRegistryBuilder,
    asks: Arc<PermissionAsks>,
    pool: Arc<DatabaseReadPool>,
) -> Result<(), RegistrationError> {
    builder.register::<WorkflowGateResolve, _>(move |request, context: HandlerContext| {
        let pool = Arc::clone(&pool);
        let asks = Arc::clone(&asks);
        async move {
            let device = context.calling_device(WorkflowGateResolve::DESCRIPTOR.method)?;
            let run_id = request.workflow_run_id;
            let node = request.node_id;
            let (exists, card) = pool.read(ReadLength::Short, move |connection| {
                let node = node.as_ref().map(WorkflowNodeId::as_str);
                Ok::<_, PortError>(connection.prepare_cached(
                    "SELECT (?2 IS NULL OR EXISTS (
                        SELECT 1 FROM workflow_steps WHERE workflow_run_id = run.id AND node_id = ?2
                    )), (
                        SELECT id FROM approval_requests WHERE workflow_run_id = run.id
                          AND node_id IS ?2 AND state = ?3 ORDER BY created_at LIMIT 1
                    ) FROM workflow_runs AS run WHERE run.id = ?1",
                )?.query_row(
                    rusqlite::params![run_id.text().as_str(), node, <&'static str>::from(ApprovalState::Pending)],
                    |row| Ok((row.get::<_,bool>(0)?, row.get::<_,Option<String>>(1)?)),
                ).optional()?)
            }).await.map_err(HandlerError::Internal)?
                .ok_or_else(|| workflow_run_not_found(&run_id))?;
            if !exists {
                return Err(DomainError::new("This workflow step does not exist.", RefusalCode::WorkflowStepNotFound).into());
            }
            let not_waiting = || HandlerError::Refused(DomainError::new(
                "This step is no longer waiting for approval.", RefusalCode::WorkflowStepNotWaiting,
            ));
            let approval_request_id = ApprovalRequestId::new(&card.ok_or_else(not_waiting)?)
                .map_err(|error| HandlerError::Internal(Box::new(error)))?;
            let client_resolution_id = ClientUuid::new(mint_uuid_v7().to_string())
                .expect("a minted id is a UUID");
            let answer = match request.decision {
                ApprovalDecision::Approved => ApprovalResolveRequest::Approved {
                    approval_request_id,
                    client_resolution_id,
                    effective_scope: None,
                    audit_metadata: request.feedback.map(|feedback| {
                        serde_json::from_value(json!({"feedback":feedback})).expect("feedback is text")
                    }),
                    edited_action: None, decline_reason: None, remembered_scope: None,
                },
                ApprovalDecision::Rejected => ApprovalResolveRequest::Rejected {
                    approval_request_id,
                    client_resolution_id,
                    effective_scope: None,
                    audit_metadata: None,
                    edited_action: None, decline_reason: request.feedback, remembered_scope: None,
                },
            };
            if let Err(error) = asks.resolve(&answer, device).await {
                return match HandlerError::from(error) {
                    HandlerError::Refused(refusal) if matches!(
                        refusal.code, RefusalCode::ApprovalAlreadyResolved | RefusalCode::ApprovalRequestCanceled | RefusalCode::ApprovalNotFound
                    ) => Err(not_waiting()),
                    other @ (HandlerError::Refused(_)
                    | HandlerError::Internal(_)
                    | HandlerError::Canceled) => Err(other),
                };
            }
            pool.read(ReadLength::Short, move |connection| {
                Ok::<_, PortError>(connection.prepare_cached(
                    "SELECT id, resolved_at FROM workflow_gate_resolutions WHERE approval_request_id = ?1",
                )?.query_row([approval_request_id.text().as_str()], |row| {
                    Ok(WorkflowGateResolveResponse {
                        gate_resolution_id: text_column(row, 0, |text| WorkflowGateResolutionId::new(&text))?,
                        decided_at: text_column(row, 1, WireInstant::try_from)?,
                    })
                })?)
            }).await.map_err(HandlerError::Internal)
        }.boxed()
    })
}
