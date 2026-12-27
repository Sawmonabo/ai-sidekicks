//! Resolve memory and hooks against the session's current provider. A press holds the same
//! transition lock as a provider move, including while the old switch is put back after a fault.

use std::sync::Arc;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::{
    SessionAutoMemoryUpdateRequest, SessionAutoMemoryUpdateResponse, SessionHookListResponse,
    SessionMemoryReadResponse,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::settings::resolve_auto_memory;
use sidekicks_provider::driver::ports::resolve_run_folder;
use sidekicks_provider::driver::session_control::SessionAccountPin;
use sidekicks_provider::driver::session_inspector::{
    AppliedAutoMemory, AutoMemoryStore, InspectedSession, UpdateAutoMemoryParams,
};
use sidekicks_provider::driver::session_messages::WriterRead;
use sidekicks_provider::driver::{ProviderAccountReader, SessionSpawnContextResolver};
use sidekicks_session::console_state::{auto_memory_change_statement, read_session_auto_memory};
use sidekicks_session::conversations::{ConversationRead, read_session_conversations};
use sidekicks_session::directory::lookups::write_while_session_exists;
use sidekicks_session::driver_resolution::{resolve_admitted_account, resolve_session_driver};
use sidekicks_session::run::stored_leg::{LeadBinding, read_lead_binding};
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_workspace::machine_settings::MachineSettingsReader;
use tokio_util::sync::CancellationToken;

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
    /// The same app defaults the session's next process will read.
    pub settings: Arc<dyn MachineSettingsReader>,
}

struct Inspection {
    provider: ProviderId,
    driver: Arc<dyn ProviderDriver>,
    session: InspectedSession,
    current_handle: Option<String>,
}

impl SessionInspector {
    /// Reads the session's memory. A missing session or a driver failure keeps its refusal.
    pub async fn read_memory(
        &self,
        session_id: SessionId,
    ) -> Result<SessionMemoryReadResponse, ProviderSessionError> {
        let _hold = self.sessions.deps.transition_lock.acquire(session_id).await;
        let inspected = self.inspect_memory(session_id).await?;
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
        let inspected = self.inspect(session_id).await?;
        Ok(inspected
            .driver
            .list_session_hooks(inspected.session)
            .await?)
    }

    /// Applies a press before recording it. A closed session refuses the change, and a store
    /// failure restores the previous setting or reports both failures together.
    pub async fn change_auto_memory(
        self: &Arc<Self>,
        request: SessionAutoMemoryUpdateRequest,
        cancel: CancellationToken,
    ) -> Result<SessionAutoMemoryUpdateResponse, ProviderSessionError> {
        let session_id = request.session_id;
        let inspector = Arc::clone(self);
        // Once the provider starts changing its conversations, finish the store or rollback
        // even if the window that requested the change closes.
        self.sessions
            .deps
            .transition_lock
            .run_held(
                session_id,
                async move { inspector.apply_auto_memory(request, cancel).await },
                |result| {
                    if let Err(error) = result {
                        tracing::warn!(
                            error = error as &(dyn std::error::Error + 'static),
                            "Auto memory change failed after the caller disconnected"
                        );
                    }
                },
            )
            .await
            .map_err(|error| ProviderSessionError::Compose {
                session_id,
                cause: Box::new(error),
            })?
    }

    async fn apply_auto_memory(
        &self,
        request: SessionAutoMemoryUpdateRequest,
        cancel: CancellationToken,
    ) -> Result<SessionAutoMemoryUpdateResponse, ProviderSessionError> {
        let SessionAutoMemoryUpdateRequest {
            session_id,
            enabled,
        } = request;
        let deps = &self.sessions.deps;
        self.require_press(session_id, &cancel)?;
        self.sessions.refuse_ended(session_id).await?;
        self.sessions
            .require_writer(session_id, WriterRead::Current)
            .await?;
        let Inspection {
            provider,
            driver,
            session,
            current_handle,
        } = self.inspect_memory(session_id).await?;
        let conversations = deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, ProviderSessionError>(
                    read_session_conversations(reader, session_id, ConversationRead::Memory)?
                        .into_iter()
                        .find(|(id, _)| id == &provider)
                        .map_or_else(Vec::new, |(_, conversations)| conversations),
                )
            })
            .await?;
        self.sessions
            .require_writer(session_id, WriterRead::Current)
            .await?;
        self.require_press(session_id, &cancel)?;
        let applied = driver
            .update_auto_memory(UpdateAutoMemoryParams {
                session,
                current_handle,
                conversations,
                is_enabled: enabled,
                cancel: cancel.clone(),
                stop: deps.stop.clone(),
            })
            .await?;
        let AppliedAutoMemory::Ready {
            response,
            finish,
            wrote_provider,
        } = applied
        else {
            self.sessions.refuse_stopping(session_id)?;
            return Err(ProviderSessionError::AutoMemoryCanceled);
        };
        if !wrote_provider {
            self.require_press(session_id, &cancel)?;
        }
        let statement =
            auto_memory_change_statement(&session_id, enabled, WireInstant::now().as_str());
        if let Err(stored) = write_while_session_exists(&deps.writer, &session_id, statement).await
        {
            if let Some(finish) = finish
                && let Err(moved_back) = finish(AutoMemoryStore::Failed).await
            {
                return Err(ProviderSessionError::AutoMemoryNotMovedBack {
                    session_id,
                    stored: Box::new(stored),
                    moved_back,
                });
            }
            return Err(ProviderSessionError::AutoMemoryNotStored {
                session_id,
                cause: stored,
            });
        }
        if let Some(finish) = finish {
            finish(AutoMemoryStore::Saved).await.map_err(|cause| {
                ProviderSessionError::AutoMemoryNotApplied { session_id, cause }
            })?;
        }
        Ok(response)
    }

    fn require_press(
        &self,
        session_id: SessionId,
        cancel: &CancellationToken,
    ) -> Result<(), ProviderSessionError> {
        self.sessions.refuse_stopping(session_id)?;
        if cancel.is_cancelled() {
            return Err(ProviderSessionError::AutoMemoryCanceled);
        }
        Ok(())
    }

    async fn inspect_memory(
        &self,
        session_id: SessionId,
    ) -> Result<Inspection, ProviderSessionError> {
        let mut inspected = self.inspect(session_id).await?;
        let explicit = self
            .sessions
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, ProviderSessionError>(read_session_auto_memory(reader, &session_id)?)
            })
            .await?;
        inspected.session.auto_memory = if explicit.is_some() {
            explicit
        } else {
            let settings = self
                .settings
                .read_machine_settings()
                .await
                .map_err(|cause| ProviderSessionError::Compose { session_id, cause })?;
            resolve_auto_memory(explicit, &settings.provider_settings, &inspected.provider)
        };
        Ok(inspected)
    }

    async fn inspect(&self, session_id: SessionId) -> Result<Inspection, ProviderSessionError> {
        let deps = &self.sessions.deps;
        let opened = self.sessions.process_state(session_id)?;
        let selected = opened
            .as_ref()
            .map(|process| process.opened.provider.clone());
        let LeadBinding {
            lead,
            binding: latest,
            ..
        } = read_lead_binding(
            &deps.pool,
            deps.read_damaged_from_sequence.as_ref(),
            session_id,
            selected,
            false,
        )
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
        let (provider_account_id, runtime_metadata, current_handle) = match latest {
            Some(leg) => (
                leg.spawn_config.provider_account_id,
                Some(leg.runtime_metadata),
                leg.resume_handle,
            ),
            None => (
                resolve_admitted_account(&self.accounts, &provider, bound).await?,
                None,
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
            provider,
            driver,
            current_handle,
            session: InspectedSession {
                session_id,
                provider_account_id,
                account_pin,
                runtime_metadata,
                working_folder,
                auto_memory: None,
            },
        })
    }
}
