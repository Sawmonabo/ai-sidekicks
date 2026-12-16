//! Previewing and copying a session at a selected message.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::directory::{SessionFork, SessionForkPreview};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};
use sidekicks_provider::driver::session_control::ResumeSessionParams;
use sidekicks_provider::runtime_binding::store::{RuntimeBinding, mint_runtime_binding_id};
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_session::create::fork::{ForkResume, SessionForks};
use sidekicks_session::run::agent::SessionLead;

/// The queue's resume composer reads the source without opening its process.
pub(crate) struct ParentResume(pub(crate) Arc<ProviderSessions>);

impl ForkResume for ParentResume {
    fn compose<'a>(
        &'a self,
        session_id: SessionId,
        binding: &'a RuntimeBinding,
        lead: SessionLead,
    ) -> BoxFuture<'a, Result<ResumeSessionParams, DomainError>> {
        async move {
            self.0
                .compose_resume(session_id, binding, mint_runtime_binding_id(), Some(lead))
                .await
                .map(|resume| resume.params)
                .map_err(|error| {
                    DomainError::new(error.to_string(), RefusalCode::SessionChangeRefused)
                        .with_source(error)
                })
        }
        .boxed()
    }
}

/// Registers both fork calls. A duplicate method fails the start.
pub(crate) fn register_fork(
    builder: &mut MethodRegistryBuilder,
    service: Arc<SessionForks>,
) -> Result<(), RegistrationError> {
    let preview = Arc::clone(&service);
    builder.register::<SessionForkPreview, _>(move |request, _: HandlerContext| {
        let preview = Arc::clone(&preview);
        async move { preview.preview(request).await.map_err(Into::into) }.boxed()
    })?;
    builder.register::<SessionFork, _>(move |request, _: HandlerContext| {
        let service = Arc::clone(&service);
        async move { service.fork(request, None).await.map_err(Into::into) }.boxed()
    })
}
