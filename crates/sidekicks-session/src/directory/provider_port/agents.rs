//! Native helper definitions shared by a provider start and a session vocabulary read.

use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::session_control::SubagentDefinition;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_workspace::working_folder::read_working_folder;

use crate::console_state::read_session_auto_memory;

/// The same native agents feed provider starts and the session's command vocabulary.
/// A missing work folder or disabled auto memory withholds project notes.
pub async fn read_spawn_subagent_definitions(
    pool: &DatabaseReadPool,
    providers: &sidekicks_provider::driver::registry::ProviderRegistry,
    session_id: SessionId,
    provider: &ProviderId,
) -> Result<Vec<SubagentDefinition>, sidekicks_provider::driver::contract::error::DriverError> {
    use sidekicks_provider::driver::contract::error::DriverError;
    let (folder, auto_memory) = pool
        .read(ReadLength::Short, move |reader| {
            let folder = read_working_folder(reader, &session_id)?.working_folder;
            let auto_memory = read_session_auto_memory(reader, &session_id)?.unwrap_or(true);
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((folder, auto_memory))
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
            folder.clone().unwrap_or_default(),
            auto_memory && folder.is_some(),
        )
        .await
}
