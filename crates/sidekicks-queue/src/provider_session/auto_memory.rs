//! Resolve memory and hooks against the session's current provider. A press holds the same
//! transition lock as a provider move, including while the old switch is put back after a fault.

use std::sync::Arc;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::{
    SessionAutoMemoryAppliesAt, SessionAutoMemoryUpdateRequest, SessionAutoMemoryUpdateResponse,
    SessionHookListResponse, SessionMemoryReadResponse,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::ports::resolve_run_folder;
use sidekicks_provider::driver::session_control::SessionAccountPin;
use sidekicks_provider::driver::session_inspector::{InspectedSession, UpdateAutoMemoryParams};
use sidekicks_provider::driver::{ProviderAccountReader, SessionSpawnContextResolver};
use sidekicks_session::console_state::{auto_memory_change_statement, read_session_auto_memory};
use sidekicks_session::conversations::read_session_conversations;
use sidekicks_session::directory::lookups::write_while_session_exists;
use sidekicks_session::driver_resolution::{resolve_admitted_account, resolve_session_driver};
use sidekicks_session::run::stored_leg::read_lead_binding;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::read::session_read_bound;

use super::ProviderSessions;
use super::errors::ProviderSessionError;

/// The provider sessions and the inputs for inspecting a session before its first opening.
pub struct SessionInspector {
    /// The opened sessions and their transition locks.
    pub sessions: Arc<ProviderSessions>,
    /// The provider's current account when no account has been bound.
    pub accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    /// Resolves the working folder without opening a provider process.
    pub folders: Arc<PortRegistration<Arc<dyn SessionSpawnContextResolver>>>,
    /// Stores the switch once the driver has applied it.
    pub writer: Arc<DatabaseWriter>,
}

struct Inspection {
    agent_id: AgentId,
    provider: ProviderId,
    driver: Arc<dyn ProviderDriver>,
    session: InspectedSession,
}

impl SessionInspector {
    /// Reads the session's memory. A missing session or a driver failure keeps its refusal.
    pub async fn read_memory(
        &self,
        session_id: SessionId,
    ) -> Result<SessionMemoryReadResponse, ProviderSessionError> {
        let _hold = self.sessions.deps.transition_lock.acquire(session_id).await;
        let inspected = self
            .inspect(session_id, self.stored_switch(session_id).await?)
            .await?;
        Ok(inspected
            .driver
            .read_session_memory(inspected.session)
            .await?)
    }

    /// Lists provider hooks, failing if the session or its listing cannot be read.
    pub async fn list_hooks(
        &self,
        session_id: SessionId,
    ) -> Result<SessionHookListResponse, ProviderSessionError> {
        let _hold = self.sessions.deps.transition_lock.acquire(session_id).await;
        let inspected = self
            .inspect(session_id, self.stored_switch(session_id).await?)
            .await?;
        Ok(inspected
            .driver
            .list_session_hooks(inspected.session)
            .await?)
    }

    /// Applies a press before recording it. A closed session refuses the change, and a store
    /// failure restores the previous setting or reports both failures together.
    pub async fn change_auto_memory(
        &self,
        request: SessionAutoMemoryUpdateRequest,
    ) -> Result<SessionAutoMemoryUpdateResponse, ProviderSessionError> {
        let SessionAutoMemoryUpdateRequest {
            session_id,
            enabled,
        } = request;
        let deps = &self.sessions.deps;
        let _hold = deps.transition_lock.acquire(session_id).await;
        self.sessions.refuse_ended(session_id).await?;
        let previous = self.stored_switch(session_id).await?;
        if previous == Some(enabled) {
            return Ok(SessionAutoMemoryUpdateResponse {
                session_id,
                enabled,
                applies_at: SessionAutoMemoryAppliesAt::Now,
            });
        }
        let Inspection {
            agent_id,
            provider,
            driver,
            session,
        } = self.inspect(session_id, previous).await?;
        let conversations = deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, ProviderSessionError>(
                    read_session_conversations(reader, session_id)?
                        .into_iter()
                        .find(|(id, _)| id == &provider)
                        .map_or_else(Vec::new, |(_, conversations)| conversations),
                )
            })
            .await?;
        let mut params = UpdateAutoMemoryParams {
            agent_id,
            session,
            conversations: conversations.into(),
            is_enabled: enabled,
            is_rollback: false,
        };
        let response = driver.update_auto_memory(params.clone()).await?;
        let statement =
            auto_memory_change_statement(&session_id, enabled, WireInstant::now().as_str());
        if let Err(stored) = write_while_session_exists(&self.writer, &session_id, statement).await
        {
            params.is_rollback = true;
            return Err(match driver.update_auto_memory(params).await {
                Ok(_) => ProviderSessionError::AutoMemoryNotStored {
                    session_id,
                    cause: stored,
                },
                Err(moved_back) => ProviderSessionError::AutoMemoryNotMovedBack {
                    session_id,
                    stored,
                    moved_back,
                },
            });
        }
        Ok(response)
    }

    async fn stored_switch(
        &self,
        session_id: SessionId,
    ) -> Result<Option<bool>, ProviderSessionError> {
        self.sessions
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok(read_session_auto_memory(reader, &session_id)?)
            })
            .await
    }

    async fn inspect(
        &self,
        session_id: SessionId,
        auto_memory: Option<bool>,
    ) -> Result<Inspection, ProviderSessionError> {
        let deps = &self.sessions.deps;
        let opened = self.sessions.process_state(session_id)?;
        let selected = opened
            .as_ref()
            .map(|process| process.opened.provider.clone());
        let bound = session_read_bound(deps.read_damaged_from_sequence.as_ref(), &session_id, None);
        let (lead, latest) = deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, ProviderSessionError>(read_lead_binding(
                    reader,
                    session_id,
                    bound,
                    selected.as_ref(),
                    false,
                )?)
            })
            .await?
            .ok_or_else(|| session_not_found(&session_id))?;
        let (provider, driver) = match opened {
            Some(process) => (process.opened.provider, process.driver),
            None => resolve_session_driver(
                &deps.providers,
                &session_id,
                Some(lead.binding.provider_name.clone()),
            )?,
        };
        let bound = lead
            .binding
            .provider_account_id
            .filter(|_| provider == lead.binding.provider_name);
        let account_pin = SessionAccountPin::for_binding(bound.as_ref());
        let (provider_account_id, runtime_metadata) = match latest {
            Some(leg) => (
                leg.spawn_config.provider_account_id,
                Some(leg.runtime_metadata),
            ),
            None => (
                resolve_admitted_account(&self.accounts, &provider, bound).await?,
                None,
            ),
        };
        let working_folder = resolve_run_folder(&self.folders, session_id)
            .await?
            .ok_or_else(|| {
                DomainError::new(
                    "This session has no working folder.",
                    RefusalCode::WorkspaceRootUnavailable,
                )
            })?;
        Ok(Inspection {
            agent_id: lead.agent_id,
            provider,
            driver,
            session: InspectedSession {
                session_id,
                provider_account_id,
                account_pin,
                runtime_metadata,
                working_folder,
                auto_memory,
            },
        })
    }
}
