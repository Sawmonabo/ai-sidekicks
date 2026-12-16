//! A switch applies to every durable conversation of the session, on its own home. The
//! session's live conversation may already have forked since the queue read its bindings.

use std::sync::{Arc, LazyLock};

use sidekicks_contracts::session::controls::events::SessionNoticePostedPayload;
use sidekicks_contracts::session::inspector::{
    SessionAutoMemoryAppliesAt, SessionAutoMemoryUpdateResponse,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::delivery_dispatch::{DeliveryOrigin, dispatch_delivery};
use sidekicks_provider::driver::session_inspector::UpdateAutoMemoryParams;
use sidekicks_provider::run::delivery::InboundDelivery;
use sidekicks_std::keyed_lock::KeyedLock;

use super::home_flag::{apply_codex_memory_home_flag, compose_outranked_memory_notice};
use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    THREAD_MEMORY_MODE_SET_METHOD, ThreadMemoryMode, ThreadMemoryModeSetParams,
};
use crate::lifecycle::{CodexDriver, internal};
use crate::service::home::{CodexConversationHome, CodexServiceHome};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::session::lifecycle_call::{CodexLifecycleCall, call_codex_lifecycle};

// Two sessions following the same account may press On at once.
static HOME_WRITES: LazyLock<KeyedLock<CodexServiceHome>> = LazyLock::new(KeyedLock::new);

struct ChangedMode {
    service: Arc<CodexService>,
    thread_id: String,
}

impl ChangedMode {
    // The service excludes archived conversations. Only a refusal naming this thread is final.
    async fn set(&self, enabled: bool) -> Result<bool, DriverError> {
        let mode = if enabled {
            ThreadMemoryMode::Enabled
        } else {
            ThreadMemoryMode::Disabled
        };
        let request = ThreadMemoryModeSetParams {
            thread_id: self.thread_id.clone(),
            mode,
        };
        match self
            .service
            .connection()?
            .request(THREAD_MEMORY_MODE_SET_METHOD, &request)
            .await
        {
            Ok(_) => Ok(true),
            Err(error) if error.is_missing_thread(&self.thread_id) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

impl CodexDriver {
    /// Changes generation on every durable conversation before the home and the live config.
    /// A failed press restores the previous mode wherever one was set and reports both failures.
    pub(crate) async fn update_auto_memory(
        &self,
        params: &UpdateAutoMemoryParams,
    ) -> Result<SessionAutoMemoryUpdateResponse, DriverError> {
        let session_id = params.session.session_id;
        let live = match self.session_process_state(session_id) {
            SessionProcessState::Live | SessionProcessState::Restarting => {
                self.parts()?.config_forks.join(session_id).await;
                Some(self.sessions.slots.require_live_settled(session_id).await?)
            }
            SessionProcessState::Down | SessionProcessState::StoppedAfterCrashLoop => None,
        };
        let view = self.sessions.views.conversation(session_id);
        let switch = if params.is_rollback {
            params.session.auto_memory
        } else {
            Some(params.is_enabled)
        };
        let mut changed = Vec::new();
        let result = async {
            let mut modes = Ok(());
            if let Some(enabled) = switch {
                let current = view.as_ref().map(|view| ChangedMode {
                    service: Arc::clone(&view.service),
                    thread_id: view.thread_id.clone(),
                });
                modes = self
                    .set_conversation_modes(params, current, enabled, &mut changed)
                    .await
                    .map_err(|cause| CodexError::MemoryModeNotSet(Box::new(cause)));
            }
            if !params.is_rollback {
                modes?;
                let service = self
                    .inspected_service(&params.session, view.as_ref())
                    .await?;
                self.apply_memory_home(params, &service).await?;
                modes = Ok(());
            }
            // Even when a previous home went away, restore the live fork on a store failure.
            if let Some((inbound, _hold)) = &live {
                call_codex_lifecycle(inbound, |reply| CodexLifecycleCall::MoveMemory {
                    switch,
                    reply,
                })
                .await?;
            }
            modes.map_err(DriverError::from)
        }
        .await;
        if let Err(change) = result {
            if !params.is_rollback
                && let Some(previous) = params.session.auto_memory
            {
                let mut failure = None;
                for mode in changed.iter().rev() {
                    if let Err(error) = mode.set(previous).await {
                        failure.get_or_insert(error);
                    }
                }
                if let Some(moved_back) = failure {
                    return Err(CodexError::MemoryModeNotMovedBack {
                        change: Box::new(change),
                        moved_back: Box::new(moved_back),
                    }
                    .into());
                }
            }
            return Err(change);
        }
        Ok(SessionAutoMemoryUpdateResponse {
            session_id,
            enabled: switch.unwrap_or_default(),
            applies_at: SessionAutoMemoryAppliesAt::Now,
        })
    }

    async fn set_conversation_modes(
        &self,
        params: &UpdateAutoMemoryParams,
        current: Option<ChangedMode>,
        enabled: bool,
        changed: &mut Vec<ChangedMode>,
    ) -> Result<(), DriverError> {
        let live_thread = current.as_ref().map(|mode| mode.thread_id.clone());
        let mut failure = None;
        if let Some(mode) = current {
            match mode.set(enabled).await {
                Ok(true) => changed.push(mode),
                Ok(false) => {}
                Err(error) if params.is_rollback => failure = Some(error),
                Err(error) => return Err(error),
            }
        }
        // Ephemeral copies hold no binding or left-conversation record.
        for conversation in params.conversations.iter() {
            if live_thread.as_deref() == Some(conversation.resume_handle.as_str()) {
                continue;
            }
            let result = async {
                let service = self
                    .registry
                    .session_service(
                        params.session.session_id,
                        &conversation.provider_account_id,
                        CodexConversationHome::read(&conversation.runtime_metadata),
                    )
                    .await?;
                service
                    .ensure_started(service.dependencies().startup_timeout)
                    .await?;
                let mode = ChangedMode {
                    service,
                    thread_id: conversation.resume_handle.clone(),
                };
                if mode.set(enabled).await? {
                    changed.push(mode);
                }
                Ok::<(), DriverError>(())
            }
            .await;
            if let Err(error) = result {
                if !params.is_rollback {
                    return Err(error);
                }
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    async fn apply_memory_home(
        &self,
        params: &UpdateAutoMemoryParams,
        service: &CodexService,
    ) -> Result<(), DriverError> {
        let session_id = params.session.session_id;
        let settings = {
            let _write = HOME_WRITES.acquire(service.home().clone()).await;
            let connection = service.connection()?;
            apply_codex_memory_home_flag(
                &connection,
                &params.session.working_folder,
                params.is_enabled,
            )
            .await?
        };
        for setting in settings {
            let notice = compose_outranked_memory_notice(session_id, params.agent_id, setting)?;
            let dispatch = self
                .ports
                .inbound_dispatch
                .require_port()
                .map_err(internal)?;
            dispatch_delivery(
                &**dispatch,
                DeliveryOrigin {
                    provider: DESCRIPTOR.provider_id(),
                    provider_account_id: service.provider_account_id(),
                    raw_wire_type: None,
                },
                InboundDelivery::SessionNotice {
                    session_id,
                    notice: SessionNoticePostedPayload::SettingsIgnoredAtKey(notice),
                },
            )
            .await
            .ok_or_else(|| {
                DriverError::Internal("Could not record the ignored memory setting.".into())
            })?;
        }
        Ok(())
    }
}
