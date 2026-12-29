//! A person's controls on a run: an intervention, a pause and a resume, and the answers to the
//! choices a provider holds a run on. A pause or a resume is refused by the run, then its version,
//! then its state, and only then by its driver; an answer by the run, then the choice it waits on,
//! then its driver. An intervention is refused only for an unknown run or a reused key: a guard it
//! fails ends it expired or rejected, and a dispatch that throws ends it failed. An intervention
//! and each answer record the device the call came from, and a pause or a resume records none.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::run::control::{
    AgentRunIntervene, AgentRunPause, AgentRunRecoveryPreview, AgentRunRecoveryResolve,
    AgentRunRefusalChoiceResolve, AgentRunResume, AgentRunUsageCreditsChoiceResolve,
};
use sidekicks_contracts::run::events::InterventionActor;
use sidekicks_contracts::run::intervention::{
    AgentRunInterveneRequest, InterventionInterruptRequest,
};
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};
use sidekicks_provider::port::run_pause::ContinuedMessages;
use sidekicks_session::interventions::service::InterventionService;
use sidekicks_session::run::pause::RunPauseControl;
use sidekicks_session::run::provider_choice::{ProviderChoiceAnswerOrigin, ProviderChoiceResolver};

use super::calling_person;
use crate::orchestration::session_messages::SessionMessageService;

/// What the run control methods act through.
pub(crate) struct RunControlServices {
    /// Follows a person's interrupt to the current exchange peer.
    pub(crate) messages: Arc<SessionMessageService>,
    /// Resolves the question raised by a resumed conversation.
    pub(crate) recovery: Arc<super::recovery::RunRecovery>,
    /// Records, accepts and dispatches interventions.
    pub(crate) interventions: Arc<InterventionService>,
    /// Continues a run interrupted at a step limit, using the person's waiting messages.
    pub(crate) queue: Arc<sidekicks_queue::service::RunQueue>,
    /// Pauses and resumes runs.
    pub(crate) pauses: Arc<RunPauseControl>,
    /// Answers the choices a provider holds runs on.
    pub(crate) choices: Arc<ProviderChoiceResolver>,
    /// The messages waiting for a paused run, which its resume delivers.
    pub(crate) continued: Arc<dyn ContinuedMessages>,
}

/// Registers `agent.run.intervene`, `agent.run.pause`, `agent.run.resume`,
/// `agent.run.refusalChoice.resolve` and `agent.run.usageCreditsChoice.resolve` over `services`.
/// Fails the start when one is already registered.
pub(crate) fn register_run_control(
    registry: &mut MethodRegistryBuilder,
    services: &RunControlServices,
) -> Result<(), RegistrationError> {
    let recovery = Arc::clone(&services.recovery);
    registry.register::<AgentRunRecoveryPreview, _>(move |request, context: HandlerContext| {
        let recovery = Arc::clone(&recovery);
        async move {
            context.calling_device(AgentRunRecoveryPreview::DESCRIPTOR.method)?;
            Ok(recovery.preview(request).await?)
        }
        .boxed()
    })?;
    let recovery = Arc::clone(&services.recovery);
    registry.register::<AgentRunRecoveryResolve, _>(move |request, context: HandlerContext| {
        let recovery = Arc::clone(&recovery);
        async move {
            let device = context.calling_device(AgentRunRecoveryResolve::DESCRIPTOR.method)?;
            Ok(Box::pin(recovery.resolve(request, device)).await?)
        }
        .boxed()
    })?;
    let interventions = Arc::clone(&services.interventions);
    let messages = Arc::clone(&services.messages);
    let recovery = Arc::clone(&services.recovery);
    registry.register::<AgentRunIntervene, _>(move |request, context: HandlerContext| {
        let interventions = Arc::clone(&interventions);
        let messages = Arc::clone(&messages);
        let recovery = Arc::clone(&recovery);
        async move {
            let actor = calling_person(&context, AgentRunIntervene::DESCRIPTOR.method)?;
            // Send now, an exchange, a retry and Interrupt everything keep their own
            // delivery rules. Only a plain Stop can return an interrupted prompt.
            let stop = match &request {
                AgentRunInterveneRequest::Interrupt(InterventionInterruptRequest::NextTurn {
                    target_run_id,
                    deliver_first: None,
                    exchange_event_id: None,
                    reason: None,
                    ..
                }) => Some((*target_run_id, actor.device_id().clone())),
                AgentRunInterveneRequest::Interrupt(_)
                | AgentRunInterveneRequest::FasterModelRetry { .. } => None,
            };
            let mut receipt = messages
                .intervene(&interventions, request, InterventionActor::Device(actor))
                .await?;
            if let Some((run, device)) = stop {
                recovery
                    .undo
                    .unsend(run, device, &mut receipt, Arc::clone(&recovery.files))
                    .await;
            }
            Ok(receipt.answer)
        }
        .boxed()
    })?;
    let pauses = Arc::clone(&services.pauses);
    registry.register::<AgentRunPause, _>(move |request, _context: HandlerContext| {
        let pauses = Arc::clone(&pauses);
        async move { Ok(pauses.pause(&request).await?) }.boxed()
    })?;
    let pauses = Arc::clone(&services.pauses);
    let continued = Arc::clone(&services.continued);
    let queue = Arc::clone(&services.queue);
    registry.register::<AgentRunResume, _>(move |request, context: HandlerContext| {
        let queue = Arc::clone(&queue);
        let pauses = Arc::clone(&pauses);
        let continued = Arc::clone(&continued);
        async move {
            let device_id = context.calling_device(AgentRunResume::DESCRIPTOR.method)?;
            if let Some(response) = queue.continue_step_limited_run(&request, device_id).await? {
                return Ok(response);
            }
            Ok(pauses.resume(&request, continued.as_ref()).await?)
        }
        .boxed()
    })?;
    let choices = Arc::clone(&services.choices);
    registry.register::<AgentRunRefusalChoiceResolve, _>(
        move |request, context: HandlerContext| {
            let choices = Arc::clone(&choices);
            async move {
                let origin = ProviderChoiceAnswerOrigin {
                    device_id: context
                        .calling_device(AgentRunRefusalChoiceResolve::DESCRIPTOR.method)?,
                };
                Ok(choices.resolve_refusal_choice(&request, origin).await?)
            }
            .boxed()
        },
    )?;
    let choices = Arc::clone(&services.choices);
    registry.register::<AgentRunUsageCreditsChoiceResolve, _>(
        move |request, context: HandlerContext| {
            let choices = Arc::clone(&choices);
            async move {
                let origin = ProviderChoiceAnswerOrigin {
                    device_id: context
                        .calling_device(AgentRunUsageCreditsChoiceResolve::DESCRIPTOR.method)?,
                };
                Ok(choices
                    .resolve_usage_credits_choice(&request, origin)
                    .await?)
            }
            .boxed()
        },
    )
}
