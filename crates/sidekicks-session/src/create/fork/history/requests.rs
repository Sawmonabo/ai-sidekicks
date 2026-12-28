//! Apply requests in the same order as a rebuild. Only a local fork can select a
//! point inside a provider hold. End those holds in the child before ending its runs.

use std::collections::BTreeMap;

use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::plan::{PlanHoldEndedPayload, PlanHoldEndedReason, PlanId};
use sidekicks_contracts::question::{
    QuestionAskedPayload, QuestionCanceledPayload, QuestionCanceledReason, QuestionId,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::UuidTextForm;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::projection::{SessionProjection, SessionProjectionFold};
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};

use super::{ForkError, Prefix, TransferAttachments};
use crate::questions::projection::QuestionsProjection;
use crate::questions::{QuestionSettledState, store::settle_question_statement};

pub(in crate::create) struct Requests {
    plans: Box<dyn SessionProjectionFold>,
    questions: Box<dyn SessionProjectionFold>,
    held_plans: BTreeMap<PlanId, EventEnvelope>,
    held_questions: BTreeMap<QuestionId, Option<UuidTextForm>>,
}

impl Requests {
    pub(in crate::create) fn new(
        session: SessionId,
        attachments: &dyn TransferAttachments,
    ) -> Self {
        Self {
            plans: attachments.plans(session),
            questions: QuestionsProjection.fold(&session),
            held_plans: BTreeMap::new(),
            held_questions: BTreeMap::new(),
        }
    }

    pub(in crate::create) fn has_holds(&self) -> bool {
        !self.held_plans.is_empty() || !self.held_questions.is_empty()
    }

    pub(in crate::create) fn apply(
        &mut self,
        envelope: &EventEnvelope,
        event: &SessionEvent,
        statements: &mut Vec<WriteStatement>,
    ) -> Result<(), ForkError> {
        self.plans.apply(envelope, event, statements)?;
        self.questions.apply(envelope, event, statements)?;
        if let SessionEvent::PlanProposed(plan) = event
            && plan.holds_request
        {
            self.held_plans.insert(plan.plan_id, envelope.clone());
        } else if let SessionEvent::PlanAccepted(plan) = event {
            self.held_plans.remove(&plan.plan_id);
        } else if let SessionEvent::PlanKept(plan) = event {
            self.held_plans.remove(&plan.plan_id);
        } else if let SessionEvent::PlanHandedOff(plan) = event {
            self.held_plans.remove(&plan.plan_id);
        } else if let SessionEvent::PlanHoldEnded(plan) = event {
            self.held_plans.remove(&plan.plan_id);
        } else if let SessionEvent::QuestionAsked(QuestionAskedPayload::Run(asked)) = event
            && asked.is_agent_waiting
        {
            self.held_questions.insert(asked.question_id, None);
        } else if let SessionEvent::QuestionAsked(QuestionAskedPayload::Wait(asked)) = event {
            self.held_questions
                .insert(asked.question_id, Some(asked.wait_id));
        } else if let SessionEvent::QuestionCanceled(canceled) = event {
            self.held_questions.remove(&canceled.question_id);
        } else if let SessionEvent::QuestionWaitSettled(settled) = event {
            self.held_questions
                .retain(|_, wait| *wait != Some(settled.wait_id));
        } else if let SessionEvent::UserMessageSent(sent) = event
            && sent.queue_item_id.is_none()
            && let Some(question) = sent.answers_question_id
        {
            self.held_questions.remove(&question);
        }
        Ok(())
    }
}

impl Prefix {
    pub(super) fn end_holds(&mut self) -> Result<(), ForkError> {
        let session_id = self.session_id;
        for &question_id in self.requests.held_questions.keys() {
            let event = SessionEvent::QuestionCanceled(QuestionCanceledPayload {
                session_id,
                question_id,
                reason: QuestionCanceledReason::RunEnded,
                device_id: None,
            });
            self.statements.push(settle_question_statement(
                session_id,
                &question_id,
                QuestionSettledState::Canceled,
            ));
            self.appends.push((
                SessionEventDraft::copied(session_id, None, &event)?,
                SessionEventLinkage::default(),
            ));
        }
        for (&plan_id, proposal) in &self.requests.held_plans {
            let event = SessionEvent::PlanHoldEnded(PlanHoldEndedPayload {
                session_id,
                plan_id,
                reason: PlanHoldEndedReason::RunEnded,
                restored_run_id: None,
            });
            self.requests
                .plans
                .apply(proposal, &event, &mut self.statements)?;
            self.appends.push((
                SessionEventDraft::copied(session_id, None, &event)?,
                SessionEventLinkage::default(),
            ));
        }
        Ok(())
    }
}
