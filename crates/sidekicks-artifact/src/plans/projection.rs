//! The plan table as a rebuild writes it from the session's log: each plan from its
//! `plan.proposed`, each verdict from its `plan.accepted`, `plan.kept` or `plan.handedOff`, and
//! each hold's end from its `plan.hold.ended`, by the statement its reason takes. Every row is
//! written at the event's own instant through the live write's own statements and guards, so the
//! rows a rebuild writes are the rows the live writes wrote.

use std::borrow::Cow;

use rusqlite::types::Value;
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::plan::{PlanHoldEndedReason, PlanState};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::events::projection::{
    ProjectionContradiction, SessionProjection, SessionProjectionFold,
};

use crate::plans::store::{hold_end_statements, insert_plan_statement, settle_verdict_statement};
use crate::plans::verdict::pending::hand_off_progress;

const CLEAR_PLANS_SQL: &str = "DELETE FROM plans WHERE session_id = ?";

const PLAN_EVENT_TYPES: [SessionEventType; 7] = [
    SessionEventType::PlanProposed,
    SessionEventType::PlanAccepted,
    SessionEventType::PlanKept,
    SessionEventType::PlanHandedOff,
    SessionEventType::PlanHoldEnded,
    SessionEventType::PlanHandOffFailed,
    SessionEventType::PlanHandOffCompleted,
];

/// The `plans` rows as a rebuild replaces them. Its fold keeps no state, so the projection is its
/// own fold.
#[derive(Clone, Copy, Debug)]
pub struct PlansProjection;

impl SessionProjection for PlansProjection {
    fn name(&self) -> &'static str {
        "plans"
    }

    fn event_types(&self) -> &[SessionEventType] {
        &PLAN_EVENT_TYPES
    }

    fn clear_statements(&self, session_id: &SessionId) -> Vec<WriteStatement> {
        vec![WriteStatement {
            sql: Cow::Borrowed(CLEAR_PLANS_SQL),
            bindings: StatementBindings::Positional(vec![Value::Text(
                session_id.text().as_str().to_owned(),
            )]),
            expected_row_count: None,
        }]
    }

    fn fold(&self, _session_id: &SessionId) -> Box<dyn SessionProjectionFold> {
        Box::new(*self)
    }
}

impl SessionProjectionFold for PlansProjection {
    fn apply(
        &mut self,
        envelope: &EventEnvelope,
        event: &SessionEvent,
        statements: &mut Vec<WriteStatement>,
    ) -> Result<(), ProjectionContradiction> {
        let occurred_at =
            WireInstant::try_from(envelope.occurred_at.as_str().to_owned()).map_err(|refusal| {
                ProjectionContradiction(format!("the event's instant does not read: {refusal}"))
            })?;
        if let SessionEvent::PlanProposed(proposed) = event {
            if proposed.session_id != envelope.session_id {
                return Err(ProjectionContradiction(
                    "the proposal belongs to a different session".to_owned(),
                ));
            }
            statements.push(insert_plan_statement(proposed, &occurred_at));
        } else if let SessionEvent::PlanAccepted(accepted) = event {
            statements.push(settle_verdict_statement(
                envelope.session_id,
                &accepted.plan_id,
                PlanState::Accepted,
                None,
                &accepted.device_id,
                &occurred_at,
            ));
        } else if let SessionEvent::PlanKept(kept) = event {
            statements.push(settle_verdict_statement(
                envelope.session_id,
                &kept.plan_id,
                PlanState::Open,
                None,
                &kept.device_id,
                &occurred_at,
            ));
        } else if let SessionEvent::PlanHandedOff(handed_off) = event {
            statements.push(settle_verdict_statement(
                envelope.session_id,
                &handed_off.plan_id,
                PlanState::HandedOff,
                Some(&handed_off.fresh_session_id),
                &handed_off.device_id,
                &occurred_at,
            ));
        } else if let SessionEvent::PlanHandOffFailed(failure) = event {
            statements.push(hand_off_progress(
                envelope.session_id,
                failure.plan_id,
                failure.fresh_session_id,
                Some(failure),
            ));
        } else if let SessionEvent::PlanHandOffCompleted(completed) = event {
            statements.push(hand_off_progress(
                envelope.session_id,
                completed.plan_id,
                completed.fresh_session_id,
                None,
            ));
        } else if let SessionEvent::PlanHoldEnded(hold_ended) = event {
            if hold_ended.session_id != envelope.session_id {
                return Err(ProjectionContradiction(
                    "the hold belongs to a different session".to_owned(),
                ));
            }
            if hold_ended.restored_run_id.is_some()
                && hold_ended.reason != PlanHoldEndedReason::FreshSessionGone
            {
                return Err(ProjectionContradiction(
                    "only an ended hand-off can restore a plan card".to_owned(),
                ));
            }
            statements.extend(hold_end_statements(hold_ended, envelope.sequence.into()));
        }
        Ok(())
    }
}
