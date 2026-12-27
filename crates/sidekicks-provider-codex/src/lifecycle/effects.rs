//! What the handles built before the session pieces do through them once composed: the frame
//! delivery's effects on the asks and the queue, a session's disposal, and the service events,
//! each reaching the pieces through one weak link, so no piece keeps itself alive.

use std::sync::{Arc, OnceLock, Weak};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::run_control::RunToolBoundary;
use sidekicks_provider::port::plan::{ProviderPlan, mint_plan_id};
use sidekicks_provider::port::question::ProviderQuestion;
use sidekicks_provider::port::session_message_reading_publisher::DeliveryBoundary;

use crate::attachments::compose_codex_text_input;
use crate::delivery::frames::CodexFrameEffects;
use crate::delivery::rows::CodexRowRun;
use crate::lifecycle::CodexDriverParts;
use crate::run::start::record::CodexSessionDisposal;
use crate::run::steer::steer_codex_run;
use crate::run::turn_end_waiters::CodexRecordExit;
use crate::server_requests::CodexAskKind;
use crate::session::lifecycle_call::let_go_codex_session_record;
use crate::session::state::CodexSteerContent;

/// The link to the session pieces, set once they are composed.
#[derive(Default)]
pub(crate) struct CodexDriverLink {
    parts: OnceLock<Weak<CodexDriverParts>>,
}

/// The frame delivery's effects and a session's disposal, through the link.
pub(crate) struct CodexDriverEffects {
    link: Arc<CodexDriverLink>,
}

impl CodexDriverLink {
    /// Links the composed pieces; a second link is ignored, since the first pieces stay.
    pub(crate) fn set(&self, parts: &Arc<CodexDriverParts>) {
        // The driver keeps only the pieces set first, so a second set has nothing to link.
        let _kept = self.parts.set(Arc::downgrade(parts));
    }

    /// The pieces, `None` before they are composed or once the driver is gone.
    pub(crate) fn parts(&self) -> Option<Arc<CodexDriverParts>> {
        self.parts.get().and_then(Weak::upgrade)
    }
}

impl CodexDriverEffects {
    /// Effects reaching the pieces through `link`.
    pub(crate) fn new(link: Arc<CodexDriverLink>) -> Self {
        Self { link }
    }
}

impl CodexFrameEffects for CodexDriverEffects {
    fn withdraw_ask(
        &self,
        session_id: SessionId,
        provider_account_id: &ProviderAccountId,
        request_id: &str,
        ask_kind: CodexAskKind,
    ) {
        if let Some(parts) = self.link.parts() {
            parts.hand_off.withdraw(
                session_id,
                provider_account_id.clone(),
                request_id,
                ask_kind,
            );
        }
    }

    fn forget_turn_asks(&self, session_id: SessionId, turn_id: &str) {
        if let Some(parts) = self.link.parts() {
            parts.hand_off.forget_turn_asks(session_id, turn_id);
        }
    }

    // The frame reader never waits on a steer: its reply arrives through this same reader.
    fn on_tool_boundary(&self, boundary: RunToolBoundary) {
        if let Some(parts) = self.link.parts() {
            parts.steer_delivery_notes(&boundary);
            parts.peer_delivery.steer_held_at(&boundary);
            if let Some(queue) = parts.ports.message_taken.port() {
                queue.on_tool_boundary(boundary);
            }
        }
    }

    fn on_turn_paused(&self, session_id: SessionId) {
        if let Some(parts) = self.link.parts() {
            parts.peer_delivery.give_back_held(session_id);
        }
    }

    // Codex holds no request on a plan, so the plan record takes it with nothing held.
    fn plan_proposed(&self, run: &CodexRowRun, text: &str, turn_id: &str, item_id: &str) {
        let Some(parts) = self.link.parts() else {
            return;
        };
        let Some(plans) = parts.ports.plans.port().cloned() else {
            return;
        };
        let plan = ProviderPlan {
            plan_id: mint_plan_id(),
            session_id: run.session_id,
            run_id: run.run_id,
            text: text.to_owned(),
            plan_file_path: None,
            request_withdrawn: None,
        };
        let turn_id = turn_id.to_owned();
        let item_id = item_id.to_owned();
        parts.tasks.spawn(async move {
            if let Err(error) = plans.take_plan(plan).await {
                tracing::warn!(
                    error = &*error as &(dyn std::error::Error + 'static),
                    turn_id,
                    item_id,
                    "a plan codex proposed could not be recorded"
                );
            }
        });
    }

    // Recorded outside the run's line of questions, since its run does not wait on it.
    fn question_asked(&self, question: ProviderQuestion) {
        let Some(parts) = self.link.parts() else {
            return;
        };
        let Some(questions) = parts.ports.questions.port().cloned() else {
            return;
        };
        let session_id = question.session_id.to_string();
        let item_id = question.request_id.clone();
        parts.tasks.spawn(async move {
            if let Err(error) = questions
                .record_question_in_turn(question, None, true)
                .await
            {
                tracing::warn!(
                    error = &*error as &(dyn std::error::Error + 'static),
                    session_id,
                    item_id,
                    "a question codex asked without waiting could not be recorded"
                );
            }
        });
    }
}

impl CodexSessionDisposal for CodexDriverEffects {
    fn dispose(&self, session_id: SessionId) {
        let Some(parts) = self.link.parts() else {
            return;
        };
        let tasks = parts.tasks.clone();
        tasks.spawn(async move {
            let claim = parts.slots.claim_closing(session_id).await;
            if let Some(inbound) = claim.live() {
                let_go_codex_session_record(&inbound, CodexRecordExit::SessionContinues).await;
                claim.vacate();
            }
            // The queue forgets the session's process, so its next admission resumes the
            // conversation instead of asking a record that is gone.
            if let Some(listener) = parts.ports.process_gone.port() {
                listener.process_gone(session_id);
            }
        });
    }
}

impl CodexDriverParts {
    // An idle session has no boundary. Its next opening prompt takes any outstanding notes.
    fn steer_delivery_notes(&self, boundary: &RunToolBoundary) {
        let RunToolBoundary { session_id, run_id } = *boundary;
        let Some(port) = self.ports.session_message_readings.port() else {
            return;
        };
        if self.independent_agent.is_some() || !port.has_notes(session_id, DeliveryBoundary::Tool) {
            return;
        }
        let port = Arc::clone(port);
        let slots = Arc::clone(&self.slots);
        self.tasks.spawn(async move {
            let send = async {
                let Some(notes) = port.take_notes(session_id, DeliveryBoundary::Tool).await? else {
                    return Ok(());
                };
                let inbound = slots.require_live(session_id)?;
                let id = QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is an id");
                let sent = steer_codex_run(
                    &inbound,
                    run_id,
                    None,
                    id,
                    CodexSteerContent::DeliveryNote,
                    async { Ok(vec![compose_codex_text_input(notes.text)]) },
                )
                .await;
                // A note whose request went unanswered can still have reached the model.
                // The steer waits for the echo in either case.
                if matches!(sent, Ok(_) | Err(DriverError::Unanswered(_))) {
                    notes.acknowledge.await?;
                }
                sent.map(drop)
            };
            if let Err(error) = send.await
                && !matches!(error, DriverError::SteerTurnEnded(_))
            {
                tracing::error!(
                    error = &error as &(dyn std::error::Error + 'static),
                    %session_id,
                    "could not steer delivery notes into the running turn"
                );
            }
        });
    }
}
