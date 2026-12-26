//! Recording a fresh destination before its first write and retrying that exact destination.

use std::borrow::Cow;

use sidekicks_artifact::plans::service::PlanError;
use sidekicks_artifact::plans::verdict::{
    FIRST_CALLER_STATEMENT_INDEX, PlanSettleOutcome, PlanSettleVerdict,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::plan::{PlanFreshSession, PlanId, PlanResolveResponse};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_session::create::hand_off::{SessionHandOff, record_hand_off_statement};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_workspace::repo::mount::service::managed_folder_hold_statement;

use super::{HeldPlan, PlanResolution, PlanResolveError, answer_settle, plan_not_found};
use crate::plan_verdict::hand_off::PlanHandOff;

impl PlanResolution {
    /// Records the verdict and its destination together, then runs the remaining steps.
    /// A retry uses the stored destination and never starts a second concurrent attempt.
    pub(crate) async fn fresh(
        &self,
        session_id: SessionId,
        plan_id: PlanId,
        fresh: PlanFreshSession,
        device_id: DeviceId,
        hand_off: &PlanHandOff,
    ) -> Result<PlanResolveResponse, PlanResolveError> {
        let (hold, plan) = match self.hold_waiting(session_id, plan_id, true).await? {
            HeldPlan::Settled(answer) => {
                if let PlanResolveResponse::HandedOff {
                    fresh_session_id, ..
                } = answer
                    && let Ok(hold) = self.verdicts.plan_lock().try_acquire(plan_id)
                {
                    hand_off
                        .finish_for_press(&hold, session_id, fresh_session_id)
                        .await?;
                }
                return Ok(answer);
            }
            HeldPlan::Waiting { hold, plan } => (hold, plan),
        };
        let bound = session_read_bound(self.read_damaged_from_sequence.as_ref(), &session_id, None);
        let destination = hand_off
            .creation
            .hand_off_destination(session_id, bound, &fresh.provider_name)
            .await?;
        let mut statements = destination.guards(&fresh)?;
        let guarded = FIRST_CALLER_STATEMENT_INDEX..FIRST_CALLER_STATEMENT_INDEX + statements.len();
        let fresh_session_id =
            SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is a session id");
        let record = SessionHandOff {
            session_id: fresh_session_id,
            client_idempotency_key: ClientUuid::new(fresh_session_id.to_string())
                .expect("a session id is a client UUID"),
            plan_id,
            planning_session_id: session_id,
            lead: destination.lead,
            permission_level: fresh.level,
            title: plan.title,
            device_id: device_id.clone(),
        };
        statements.extend([
            record_hand_off_statement(&record),
            WriteStatement {
                sql: Cow::Borrowed(
                    "SELECT 1 FROM sessions WHERE id = @sessionId AND state <> @purging",
                ),
                bindings: StatementBindings::Named(vec![
                    text_binding("@sessionId", session_id.text().as_str()),
                    text_binding("@purging", SessionState::PurgeRequested.into()),
                ]),
                expected_row_count: Some(1),
            },
        ]);
        if let Some(mount) = destination.chat_mount {
            statements.push(managed_folder_hold_statement(
                mount,
                session_id,
                fresh_session_id,
            ));
        }
        let outcome = match self
            .verdicts
            .settle(
                &hold,
                session_id,
                PlanSettleVerdict::HandOff { fresh_session_id },
                device_id,
                statements,
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(PlanError::Append(error))
                if error
                    .refused_statement_index()
                    .is_some_and(|index| guarded.contains(&index)) =>
            {
                return Err(DomainError::new(
                    "The session settings changed. Choose the fresh session again.",
                    RefusalCode::SessionChangeRefused,
                )
                .into());
            }
            Err(PlanError::Append(error)) if error.refused_statement_index().is_some() => {
                return Err(plan_not_found(plan_id).into());
            }
            Err(error) => return Err(error.into()),
        };
        if outcome == PlanSettleOutcome::Settled {
            hand_off
                .finish_for_press(&hold, session_id, fresh_session_id)
                .await?;
        }
        answer_settle(
            plan_id,
            outcome,
            PlanResolveResponse::HandedOff {
                plan_id,
                fresh_session_id,
            },
        )
    }
}
