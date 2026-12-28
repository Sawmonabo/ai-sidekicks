//! `session.create`: starts a session where the request binds it, led by the lead it names, and
//! keeps that lead's model and effort as the person's last pick.

use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::session::directory::{
    SessionCreate, SessionCreateRead, SessionCreateReadRequest, SessionCreateReadResponse,
    SessionCreateRequest,
};
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};
use sidekicks_session::create::scratch::{CreationClient, ScratchUpdates};
use sidekicks_session::create::{KeepLeadPick, SessionCreation};

use crate::daemon::machine_settings::file::MachineSettingsFile;
use crate::ipc::handlers::run::calling_person;

/// Registers creation and lookup by draft key. Only a new session updates the remembered
/// pick, so a late retry cannot replace a newer choice. Fails on duplicate registration.
pub(crate) fn register_session_create(
    registry: &mut MethodRegistryBuilder,
    creation: Arc<SessionCreation>,
    settings_file: Arc<MachineSettingsFile>,
    updates: Arc<dyn ScratchUpdates>,
) -> Result<(), RegistrationError> {
    let lookup = Arc::clone(&creation);
    registry.register::<SessionCreateRead, _>(
        move |request: SessionCreateReadRequest, _context: HandlerContext| {
            let lookup = Arc::clone(&lookup);
            async move {
                let session = lookup.read_creation(request.client_idempotency_key).await?;
                Ok(SessionCreateReadResponse { session })
            }
            .boxed()
        },
    )?;
    let keep_pick: Arc<KeepLeadPick> = Arc::new(move |session_id, pick, preview| {
        let file = Arc::clone(&settings_file);
        async move {
            if let Err(error) = file.keep_lead_pick(session_id, pick, preview).await {
                tracing::warn!(
                    %session_id,
                    error = &error as &(dyn Error + 'static),
                    "the session's lead choice could not be remembered"
                );
            }
        }
        .boxed()
    });
    registry.register::<SessionCreate, _>(
        move |request: SessionCreateRequest, context: HandlerContext| {
            let creation = Arc::clone(&creation);
            let keep_pick = Arc::clone(&keep_pick);
            let updates = Arc::clone(&updates);
            async move {
                let scratch = match &request {
                    SessionCreateRequest::Definition(start) if start.scratch.is_some() => {
                        let person = calling_person(&context, SessionCreate::DESCRIPTOR.method)?;
                        Some((person.device_id().clone(), updates))
                    }
                    SessionCreateRequest::Project(_)
                    | SessionCreateRequest::Chat(_)
                    | SessionCreateRequest::Definition(_) => None,
                };
                creation
                    .create(request, Some(CreationClient { keep_pick, scratch }))
                    .await
                    .map_err(Into::into)
            }
            .boxed()
        },
    )
}
