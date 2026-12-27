//! A press changes the durable conversations of one session. The provider's empty
//! acknowledgement confirms the metadata write only. The loaded thread keeps its original
//! memory configuration until the session's configuration fork.

use std::path::Path;
use std::sync::Arc;

use sidekicks_contracts::jsonrpc::error_code::JsonRpcErrorCode;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::session::inspector::{
    SessionAutoMemoryAppliesAt, SessionAutoMemoryUpdateResponse,
};
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::session_inspector::{
    AppliedAutoMemory, AutoMemoryStore, UpdateAutoMemoryParams,
};
use tokio_util::sync::CancellationToken;

use super::{MemoryHome, feature_switch, policy};
use crate::app_server_protocol::{
    THREAD_MEMORY_MODE_SET_METHOD, ThreadMemoryMode, ThreadMemoryModeSetParams,
};
use crate::lifecycle::CodexDriver;
use crate::service::home::{CodexConversationHome, CodexHomeKind};
use crate::session::errors::CodexError;
use crate::session::lifecycle_call::{CodexLifecycleCall, call_codex_lifecycle};
use crate::session::slots::no_live_session_refusal;
use crate::thread::ancestry::{CodexListedThread, ThreadListing, read_thread_list_page};
use crate::thread::view::{CodexThreadStatus, request_thread_reading};
use crate::transport::connection::{CODEX_REQUEST_TIMEOUT, read_codex_object, unreadable_reply};

struct Target {
    home: Arc<MemoryHome>,
    thread_id: String,
}

enum Outcome {
    Applied,
    Unsupported,
    // SQLite can change before the legacy transcript update fails. A lost answer is
    // uncertain too, even if the connection still accepts requests.
    Unconfirmed(CodexError),
}

impl Target {
    // A metadata miss alone cannot tell an archived thread from a partial write.
    // Confirm deletion against both stores. For a readable thread require positive
    // evidence that it is unloaded and present in the archive.
    async fn gone(&self) -> bool {
        if self.home.check().is_err() {
            return false;
        }
        let connection = &self.home.connection;
        let id = self.thread_id.as_str();
        match request_thread_reading(connection, id, CODEX_REQUEST_TIMEOUT).await {
            Err(error) => error.is_absent_thread(id),
            Ok(Some(thread))
                if thread.id.as_deref() == Some(id)
                    && thread.status == Some(CodexThreadStatus::NotLoaded)
                    && self.home.check().is_ok() =>
            {
                read_thread_list_page(connection, None, ThreadListing::Archived(id))
                    .await
                    .is_ok_and(|page| {
                        page.data.iter().any(|row| {
                            read_codex_object::<CodexListedThread>(row.get())
                                .is_some_and(|listed| listed.id == id)
                        })
                    })
            }
            _ => false,
        }
    }

    async fn set(
        &self,
        enabled: bool,
        guards: &[&CancellationToken],
    ) -> Result<Outcome, DriverError> {
        let mode = if enabled {
            ThreadMemoryMode::Enabled
        } else {
            ThreadMemoryMode::Disabled
        };
        let request = ThreadMemoryModeSetParams {
            thread_id: self.thread_id.clone(),
            mode,
        };
        self.home.check()?;
        match self
            .home
            .connection
            .request_guarded_start(THREAD_MEMORY_MODE_SET_METHOD, &request, guards)
            .await
        {
            Ok(reply) if read_codex_object::<EmptyPayload>(reply.get()).is_some() => {
                Ok(Outcome::Applied)
            }
            Ok(_) => Ok(Outcome::Unconfirmed(unreadable_reply(
                THREAD_MEMORY_MODE_SET_METHOD,
            ))),
            Err(error) if error.unsupported_method() == Some(THREAD_MEMORY_MODE_SET_METHOD) => {
                Ok(Outcome::Unsupported)
            }
            Err(error @ CodexError::Unanswered { .. }) => Ok(Outcome::Unconfirmed(error)),
            Err(error @ CodexError::ProviderRequest { code, .. })
                if code == i64::from(JsonRpcErrorCode::InternalError.code())
                    || error.is_missing_metadata_target(&self.thread_id) =>
            {
                Ok(Outcome::Unconfirmed(error))
            }
            Err(error) => Err(error.into()),
        }
    }
}

struct Conversations {
    home: Arc<MemoryHome>,
    threads: Vec<String>,
}

impl MemoryHome {
    async fn restriction(
        &self,
        folder: &Path,
        enabled: bool,
        live: Option<&str>,
    ) -> Result<Option<ComposedText>, DriverError> {
        let rules = if self.service.dependencies().guest.is_some() {
            PathRules::Posix
        } else {
            PathRules::NATIVE
        };
        if let Some(reason) = policy::restriction(&self.connection, folder, enabled, rules).await? {
            return Ok(Some(reason));
        }
        let feature = feature_switch(&self.connection, live.map(str::to_owned)).await;
        match feature {
            Ok(Some(_)) => Ok(None),
            Ok(None) => Ok(Some(unavailable())),
            Err(error) if live.is_some_and(|id| error.is_missing_thread(id)) => {
                Ok(Some(unavailable()))
            }
            Err(error) => Err(error.into()),
        }
    }
}

fn unavailable() -> ComposedText {
    ComposedText::new(
        "Choice saved · Codex couldn’t apply Auto memory to this conversation".to_owned(),
    )
    .expect("the explanation has text")
}

struct Changes {
    enabled: bool,
    changed: Vec<Target>,
    uncertain: bool,
}

impl Changes {
    // A saved choice or today's app default says nothing about prior generation
    // eligibility. Narrow attempted On writes but never certify a prior mode or re-enable it.
    async fn restore(self) -> Result<(), DriverError> {
        if self.changed.is_empty() && !self.uncertain {
            return Ok(());
        }
        let mut failure = None;
        if self.enabled {
            for target in self.changed.into_iter().rev() {
                match target.set(false, &[]).await {
                    Ok(Outcome::Applied) => {}
                    Ok(Outcome::Unconfirmed(_) | Outcome::Unsupported) => {
                        failure.get_or_insert_with(|| {
                            DriverError::Internal(
                                "Codex could not restore a changed conversation.".into(),
                            )
                        });
                    }
                    Err(error) => {
                        failure.get_or_insert(error);
                    }
                }
            }
        }
        Err(failure.unwrap_or_else(|| {
            let reason = if self.uncertain {
                "Codex did not confirm the conversation’s generation mode."
            } else {
                "Codex cannot verify the previous generation mode. Generation was left off."
            };
            DriverError::Internal(reason.into())
        }))
    }
}

impl CodexDriver {
    /// Set generation on the session's durable threads, then queue its own launch flags.
    /// Keep its slot until storage or compensation finishes, so a fork cannot get ahead of it.
    pub(crate) async fn update_auto_memory(
        &self,
        params: &UpdateAutoMemoryParams,
    ) -> Result<AppliedAutoMemory<'_>, DriverError> {
        let session_id = params.session.session_id;
        let enabled = params.is_enabled;
        let live = match self.session_process_state(session_id) {
            SessionProcessState::Live | SessionProcessState::Restarting => {
                self.parts()?.config_forks.join(session_id).await;
                Some(self.sessions.slots.require_live_settled(session_id).await?)
            }
            SessionProcessState::Down | SessionProcessState::StoppedAfterCrashLoop => None,
        };
        let view = self.sessions.views.conversation(session_id);
        if live.is_some() != view.is_some() {
            return Err(no_live_session_refusal(session_id).into());
        }
        if let Some(metadata) = &params.session.runtime_metadata {
            CodexConversationHome::checked(metadata)?;
        }
        let service = self
            .inspected_service(&params.session, view.as_ref())
            .await?;
        let current = view.as_ref().map(|view| view.thread_id.as_str());
        let primary = Arc::new(MemoryHome::hold(
            service,
            session_id,
            &params.session.provider_account_id,
            view.as_ref().map(|view| &view.provider_account_id),
        )?);
        let mut homes = vec![Conversations {
            home: Arc::clone(&primary),
            threads: current.into_iter().map(str::to_owned).collect(),
        }];
        for conversation in &params.conversations {
            let home = CodexConversationHome::checked(&conversation.runtime_metadata)?;
            let live_home = primary.service.home();
            if current == Some(conversation.resume_handle.as_str())
                && home == CodexConversationHome::of_service(live_home)
                && (home == CodexConversationHome::Switching
                    || live_home.provider_account_id() == Some(&conversation.provider_account_id))
            {
                continue;
            }
            let service = self
                .registry
                .session_service(session_id, &conversation.provider_account_id, home)
                .await?;
            let index = match homes
                .iter()
                .position(|group| Arc::ptr_eq(&group.home.service, &service))
            {
                Some(index) => index,
                None => {
                    service
                        .ensure_started(service.dependencies().startup_timeout)
                        .await?;
                    homes.push(Conversations {
                        home: Arc::new(MemoryHome::hold(
                            service,
                            session_id,
                            &conversation.provider_account_id,
                            None,
                        )?),
                        threads: Vec::new(),
                    });
                    homes.len() - 1
                }
            };
            homes[index]
                .threads
                .push(conversation.resume_handle.clone());
        }
        // Without an identifiable lead binding, no stored thread is safely historical.
        let active = current.or_else(|| {
            params
                .current_handle
                .as_deref()
                .filter(|handle| homes[0].threads.iter().any(|id| id == *handle))
        });
        let folder = sidekicks_platforms::wsl::process_path(&params.session.working_folder);
        let mut changes = Changes {
            enabled,
            changed: Vec::new(),
            uncertain: false,
        };
        let mut primary_allowed = true;
        let result = async {
            // Check availability in every selected home before changing the first thread.
            let mut restriction = None;
            let mut checked = Vec::new();
            for (index, group) in homes.iter().enumerate() {
                let thread = if index == 0 { current } else { None };
                group.home.check()?;
                let mut reason = group
                    .home
                    .restriction(Path::new(&folder), enabled, thread)
                    .await?;
                // A dormant thread has no launch reading. A switching service may
                // now have a payer whose own account settings differ from its home's.
                if enabled
                    && reason.is_none()
                    && (index == 0 || group.home.service.home().kind == CodexHomeKind::Switching)
                {
                    reason = group
                        .home
                        .launch_restriction(&self.registry, Path::new(&folder))
                        .await?;
                }
                if let Some(reason) = reason {
                    restriction.get_or_insert(reason);
                    if enabled {
                        if index == 0 {
                            primary_allowed = false;
                            break;
                        }
                        continue;
                    }
                }
                // Even if a managed feature forces the startup pass on, stop generation
                // for this session and apply whatever other protections the provider allows.
                checked.push(group);
            }
            'homes: for group in checked {
                for thread_id in &group.threads {
                    let target = Target {
                        home: Arc::clone(&group.home),
                        thread_id: thread_id.clone(),
                    };
                    let guards = [&params.cancel, &params.stop];
                    let first = changes.changed.is_empty();
                    if first && guards.iter().any(|guard| guard.is_cancelled()) {
                        return Ok(None);
                    }
                    let outcome = target.set(enabled, if first { &guards } else { &[] }).await;
                    if first && outcome.is_err() && guards.iter().any(|guard| guard.is_cancelled())
                    {
                        return Ok(None);
                    }
                    match outcome? {
                        Outcome::Applied => changes.changed.push(target),
                        Outcome::Unconfirmed(error) => {
                            let missing = error.is_missing_metadata_target(thread_id);
                            if missing
                                && active.is_some_and(|id| {
                                    !Arc::ptr_eq(&primary, &group.home) || id != thread_id.as_str()
                                })
                                && target.gone().await
                            {
                                continue;
                            }
                            changes.uncertain = true;
                            // Codex can report a missing thread before or after SQLite.
                            // Do not send another mutation for a possibly absent thread.
                            if enabled && !missing {
                                changes.changed.push(target);
                            }
                            return Err(error.into());
                        }
                        Outcome::Unsupported => {
                            restriction.get_or_insert_with(unavailable);
                            if Arc::ptr_eq(&primary, &group.home) {
                                primary_allowed = false;
                                if enabled {
                                    break 'homes;
                                }
                            }
                            break;
                        }
                    }
                }
            }
            let mut applies_at = SessionAutoMemoryAppliesAt::NextTurn {};
            if primary_allowed && let Some(view) = &view {
                primary.check()?;
                let feature =
                    feature_switch(&primary.connection, Some(view.thread_id.clone())).await?;
                if feature.is_none()
                    || (view.loaded_memory == Some(enabled) && feature != Some(enabled))
                {
                    restriction.get_or_insert_with(unavailable);
                } else if view.loaded_memory == Some(enabled) {
                    applies_at = SessionAutoMemoryAppliesAt::Now {};
                }
            }
            for group in &homes {
                group.home.check()?;
            }
            Ok::<_, DriverError>(Some(match restriction {
                Some(reason) => SessionAutoMemoryAppliesAt::Unavailable { reason },
                None => applies_at,
            }))
        }
        .await;
        let applies_at = match result {
            Ok(Some(boundary)) => boundary,
            Ok(None) => return Ok(AppliedAutoMemory::Canceled),
            Err(cause) => {
                let change = DriverError::from(CodexError::MemoryModeNotSet(Box::new(cause)));
                if let Err(moved_back) = changes.restore().await {
                    return Err(CodexError::MemoryModeNotMovedBack {
                        change: Box::new(change),
                        moved_back: Box::new(moved_back),
                    }
                    .into());
                }
                return Err(change);
            }
        };
        let retry = enabled
            && primary_allowed
            && view
                .as_ref()
                .is_some_and(|view| view.memory_restriction.is_some());
        Ok(AppliedAutoMemory::Ready {
            wrote_provider: !changes.changed.is_empty(),
            response: SessionAutoMemoryUpdateResponse {
                session_id,
                enabled,
                applies_at,
            },
            finish: Some(Box::new(move |stored| {
                Box::pin(async move {
                    // Keep the payment and slot leases through either settlement. Only the saved
                    // choice can schedule a fork, including a choice currently blocked by policy.
                    let _homes = homes;
                    if stored == AutoMemoryStore::Failed {
                        let _live = live;
                        return changes.restore().await;
                    }
                    if let Some((inbound, _hold)) = live {
                        // The slot still owns this record through a disconnect. Give it the
                        // saved choice before an in-place resume can copy its settings.
                        call_codex_lifecycle(&inbound, |reply| CodexLifecycleCall::MoveMemory {
                            switch: enabled,
                            retry,
                            reply,
                        })
                        .await?;
                    }
                    Ok(())
                })
            })),
        })
    }
}
