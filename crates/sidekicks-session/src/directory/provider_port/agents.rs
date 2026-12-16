//! Native helper definitions shared by a provider start and a session vocabulary read.

use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::session_control::SubagentDefinition;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_workspace::working_folder::read_working_folder;

/// The same native agents feed provider starts and the session's command vocabulary.
/// A vocabulary read needs no notes. A driver loads them only after resolving the spawn environment.
pub async fn read_spawn_subagent_definitions(
    pool: &DatabaseReadPool,
    providers: &sidekicks_provider::driver::registry::ProviderRegistry,
    session_id: SessionId,
    provider: &ProviderId,
) -> Result<Vec<SubagentDefinition>, sidekicks_provider::driver::contract::error::DriverError> {
    use sidekicks_provider::driver::contract::error::DriverError;
    let folder = pool
        .read(ReadLength::Short, move |reader| {
            let folder = read_working_folder(reader, &session_id)?.working_folder;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(folder)
        })
        .await
        .map_err(DriverError::Internal)?;
    let packs = providers
        .session_packs
        .require_port()
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    packs
        .native_agents(
            session_id,
            provider.clone(),
            folder.unwrap_or_default(),
            false,
        )
        .await
}
