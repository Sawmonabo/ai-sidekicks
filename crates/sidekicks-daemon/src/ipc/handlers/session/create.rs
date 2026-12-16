//! `session.create`: starts a session where the request binds it, led by the lead it names, and
//! keeps that lead's model and effort as the person's last pick.

use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::machine::settings::{LastLeadModel, MachineSettingsChange};
use sidekicks_contracts::session::directory::{
    SessionCreate, SessionCreateRead, SessionCreateReadRequest, SessionCreateReadResponse,
    SessionCreateRequest, SessionCreateResponse,
};
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};
use sidekicks_session::create::SessionCreation;

use crate::daemon::machine_settings::file::MachineSettingsFile;

/// Registers creation and lookup by draft key. Only a new session updates the remembered
/// pick, so a late retry cannot replace a newer choice. Fails on duplicate registration.
pub(crate) fn register_session_create(
    registry: &mut MethodRegistryBuilder,
    creation: Arc<SessionCreation>,
    settings_file: Arc<MachineSettingsFile>,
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
    registry.register::<SessionCreate, _>(
        move |request: SessionCreateRequest, _context: HandlerContext| {
            let creation = Arc::clone(&creation);
            let settings_file = Arc::clone(&settings_file);
            async move {
                let created = creation.create(request).await?;
                if !created.is_replay {
                    keep_last_lead_pick(&settings_file, &created).await;
                }
                Ok(created)
            }
            .boxed()
        },
    )
}

// The last pick is a remembered preference and the session already exists, so a pick that
// cannot be kept is logged rather than failing the create.
async fn keep_last_lead_pick(settings_file: &MachineSettingsFile, created: &SessionCreateResponse) {
    let pick = LastLeadModel::from(&created.lead);
    if let Err(error) = settings_file
        .update(MachineSettingsChange::LastLeadModel(Some(pick)))
        .await
    {
        tracing::warn!(
            session_id = %created.session_id,
            error = &error as &(dyn Error + 'static),
            "the lead model the session was created on could not be kept as the last pick"
        );
    }
}
