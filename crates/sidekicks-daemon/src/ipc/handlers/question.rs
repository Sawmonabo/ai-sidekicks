//! The open questions and the person's answers to every page of a record, or a tool server's
//! form closed unanswered, from the calling device, an orphaned reply continuing its held lead.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::question::{QuestionList, QuestionResolve};
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_queue::service::RunQueue;
use sidekicks_session::questions::service::QuestionsService;

/// Registers the question list and resolution, with orphaned answers continuing through
/// the lead's queue. Fails if either method is already registered.
pub(crate) fn register_questions(
    registry: &mut MethodRegistryBuilder,
    questions: Arc<QuestionsService>,
    queue: Arc<RunQueue>,
) -> Result<(), RegistrationError> {
    let records = Arc::clone(&questions);
    registry.register::<QuestionList, _>(move |request, _| {
        let records = Arc::clone(&records);
        async move { Ok(records.list(request.session_id).await?) }.boxed()
    })?;
    registry.register::<QuestionResolve, _>(move |request, context: HandlerContext| {
        let (questions, queue) = (Arc::clone(&questions), Arc::clone(&queue));
        async move {
            let device_id = context.calling_device(QuestionResolve::DESCRIPTOR.method)?;
            let resolved = questions.resolve_question(request, device_id).await?;
            if let Some((session_id, run_id)) = resolved.orphaned {
                queue.continue_after_answer(session_id, run_id, RunStateEntry::WaitingForInput);
            }
            Ok(resolved.response)
        }
        .boxed()
    })
}
