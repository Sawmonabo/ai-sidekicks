//! Letting go of a conversation a session moved off. Codex unloads a conversation once no client
//! holds it, and the commands it still runs end with it, so the old conversation stays subscribed,
//! its command rows reaching the session, until `thread/backgroundTerminals/list` reads no command
//! of it running. Each command's end, and each turn's end the conversation reports, reads the list
//! again, with no timer, and a list that could not be read is read again at the conversation's
//! next frame. A connection opened again subscribes to each held conversation again, and a service
//! a build move retires stays up until it holds none.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use futures::future::join_all;
use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::Notify;

use crate::app_server_protocol::{
    COMMAND_EXECUTION_ITEM_TYPE, ITEM_COMPLETED_METHOD, THREAD_STATUS_CHANGED_METHOD,
};
use crate::permission_level::CodexProfileFolders;
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::{CodexService, CodexServiceId};
use crate::session::background_terminals::{
    close_codex_running_commands, list_codex_running_commands,
};
use crate::session::errors::CodexError;
use crate::session::establishment::mcp_read::{
    CodexCall, CodexServerRead, read_codex_loaded_servers,
};
use crate::session::establishment::resumed_thread::{compose_reopen_params, request_thread_resume};
use crate::session::inbound::CodexSessionInboundSender;
use crate::session::slots::{let_go_registered_thread, unsubscribe_codex_thread};
use crate::thread::settings::CodexThreadSettings;
use crate::transport::connection::{CodexAppServerConnection, read_codex_object};
use crate::transport::diagnostics::{CodexTeardownStep, CodexTransportDiagnostic};

/// The status type of a conversation with no turn running.
const CODEX_IDLE_THREAD_STATUS: &str = "idle";

// A conversation held only for the commands it still runs, the session it belonged to and that
// session's memory switch, which a resume on a connection opened again carries.
struct HeldConversation {
    service: Weak<CodexService>,
    sender: CodexSessionInboundSender,
    independent_agent: Option<AgentId>,
    account: ProviderAccountId,
    folders: CodexProfileFolders,
    auto_memory: Option<bool>,
    // Set when its running-command list could not be read, so its next frame reads it again.
    is_list_read_owed: bool,
    // A burst of completions while the previous list is in flight needs only one more read.
    is_read_queued: bool,
    // A close during a disconnect still owes the commands a stop on the next connection.
    is_closing: bool,
    // Told apart from a later hold of the same conversation, so a stale read lets nothing go.
    generation: u64,
}

#[derive(Default)]
struct ReleaseState {
    // By conversation; an entry leaves once its conversation is let go or its service is gone.
    held: HashMap<(CodexServiceId, String), HeldConversation>,
    next_generation: u64,
}

// The members of a frame the release reads: the item's type on `item/completed` and the status's
// type on `thread/status/changed`.
#[derive(Deserialize)]
struct ReleaseFrame {
    item: Option<TypedMember>,
    status: Option<TypedMember>,
}

#[derive(Deserialize)]
struct TypedMember {
    #[serde(rename = "type")]
    member_type: Option<Box<RawValue>>,
}

/// Holds each conversation a session moved off until no command of it runs, then lets it go.
#[derive(Default)]
pub(crate) struct CodexConversationRelease {
    state: Mutex<ReleaseState>,
    released: Notify,
    // Keep the resume and route installation together against a final unsubscribe or a new hold.
    subscriptions: KeyedLock<(CodexServiceId, String)>,
}

impl CodexConversationRelease {
    fn lock(&self) -> MutexGuard<'_, ReleaseState> {
        lock(&self.state)
    }

    /// Holds `thread_id` until its last command ends, keeping its folder, denies and memory switch
    /// for a reconnect. Continue delivering to the exact queue that left the conversation.
    pub(crate) async fn let_go(
        self: &Arc<Self>,
        service: &Arc<CodexService>,
        thread_id: String,
        sender: &CodexSessionInboundSender,
        account: ProviderAccountId,
        settings: CodexThreadSettings,
    ) {
        let key = (service.id(), thread_id);
        // Reconnects only observe existing commands. No agent resumes work on this
        // subscription, so it needs neither memory nor command channel writes.
        let auto_memory = settings.effective_auto_memory();
        let mut folders = settings.profile_folders;
        folders.memory_folders.clear();
        folders.command_channel = None;
        let subscription = self.subscriptions.acquire(key.clone()).await;
        let Some(generation) = service.hold_thread(sender, &key.1, || {
            let mut state = self.lock();
            state.next_generation += 1;
            let generation = state.next_generation;
            state.held.insert(
                key.clone(),
                HeldConversation {
                    service: Arc::downgrade(service),
                    sender: sender.clone(),
                    independent_agent: settings.agent.as_ref().map(|agent| agent.agent_id),
                    account,
                    auto_memory,
                    folders,
                    is_list_read_owed: false,
                    is_read_queued: false,
                    is_closing: false,
                    generation,
                },
            );
            generation
        }) else {
            return;
        };
        drop(subscription);
        self.release_once_idle(key, generation).await;
    }

    /// The queue for a frame of `thread_id` on `service_id` when this conversation is held
    /// only for the commands it still runs. A command's end there, the conversation going idle,
    /// or any frame of one whose list was unreadable reads the list again. Called on the service's
    /// reader, so the decision is made in the frame's place.
    pub(crate) fn observe_frame(
        self: &Arc<Self>,
        service_id: CodexServiceId,
        thread_id: &str,
        method: &str,
        params: &RawValue,
    ) -> Option<CodexSessionInboundSender> {
        let (key, generation, sender) = {
            let mut state = self.lock();
            if state.held.is_empty() {
                return None;
            }
            let key = (service_id, thread_id.to_owned());
            let held = state.held.get_mut(&key)?;
            if held.is_read_queued || !(held.is_list_read_owed || is_list_change(method, params)) {
                return Some(held.sender.clone());
            }
            held.is_read_queued = true;
            (key, held.generation, held.sender.clone())
        };
        let release = Arc::clone(self);
        tokio::spawn(async move { release.release_once_idle(key, generation).await });
        Some(sender)
    }

    /// Forgets and unsubscribes from every conversation a session holds on `service`, its
    /// helpers' included, that `is_released` names, except those held here, whose frames keep
    /// reaching the session until their commands end; answers the ones let go. A helper stays
    /// loaded while a connection subscribes to it, its lead's unload aside, and Codex refuses to
    /// load it anywhere else meanwhile.
    pub(crate) fn release_session_threads<'service>(
        &self,
        service: &'service CodexService,
        sender: &'service CodexSessionInboundSender,
        is_released: impl Fn(&str) -> bool,
    ) -> impl Future<Output = Vec<String>> + 'service {
        let mut released = service.threads_of(&sender.session_id());
        {
            let state = self.lock();
            released
                .retain(|thread_id| !state.held.contains_key(&(service.id(), thread_id.clone())));
        }
        released.retain(|id| service.registered_on(sender, id) && is_released(id));
        async move {
            join_all(
                released
                    .iter()
                    .map(|id| let_go_registered_thread(service, sender, id)),
            )
            .await;
            released
        }
    }

    /// Answers once no conversation on the service `service_id` is held here.
    pub(crate) async fn when_none_held_on(&self, service_id: CodexServiceId) {
        loop {
            // Listen before reading so even a release during this read wakes the waiter.
            let released = self.released.notified();
            if !self.lock().held.keys().any(|(id, _)| *id == service_id) {
                return;
            }
            released.await;
        }
    }

    /// Subscribes again to each conversation held on a service whose connection was opened again,
    /// since a new connection holds none of the daemon's subscriptions, before any of them is let
    /// go, each resume carrying its session's memory switch; each then reads its list again. A
    /// conversation that cannot be subscribed to again is reported and dropped: no client holds
    /// it, so Codex unloads it and its commands end with it.
    pub(crate) async fn resubscribe_service(
        self: &Arc<Self>,
        service: &Arc<CodexService>,
        services: &CodexServiceRegistry,
    ) {
        let held: Vec<_> = self
            .lock()
            .held
            .iter()
            .filter(|((id, _), _)| *id == service.id())
            .map(|(key, held)| {
                (
                    key.clone(),
                    held.account.clone(),
                    held.folders.clone(),
                    held.auto_memory,
                    held.generation,
                )
            })
            .collect();
        let Ok(connection) = service.connection() else {
            // Another disconnect leaves the holds for the next recovery.
            return;
        };
        for (key, account, mut folders, auto_memory, generation) in held {
            let thread_id = &key.1;
            if !is_current_connection(service, &connection) {
                return;
            }
            let prepared = async {
                let guest = service.settings_guest(&account).await?;
                let refreshed = folders
                    .refresh_permissions(services, &account, guest.as_ref(), None)
                    .await?;
                let folder = &folders.working_directory;
                // A held thread observes commands only. Never re-enable memory on a different
                // payer, or when this service's own managed policy rules it out.
                let mut memory = auto_memory;
                let mut payer = None;
                if refreshed.memory_restriction.is_some() {
                    memory = Some(false);
                } else if memory != Some(false) {
                    if let Ok(call) = CodexCall::new(service, &account, &connection)
                        && let Ok(lease) = call.hold()
                    {
                        payer = Some(lease);
                        if call.switching_memory_restriction(folder).await?.is_some() {
                            memory = Some(false);
                        }
                    } else {
                        memory = Some(false);
                    }
                }
                let loaded =
                    read_codex_loaded_servers(&connection, folder, CodexServerRead::Disabled)
                        .await?;
                // This subscription observes existing commands. If Codex loads the thread again,
                // give it no servers and no write access to the project.
                let params = compose_reopen_params(
                    thread_id,
                    &folders,
                    PermissionLevel::Readonly,
                    memory,
                    &loaded,
                    loaded.disabled_servers(),
                )
                .await;
                Ok::<_, CodexError>((params, payer))
            }
            .await;
            let subscription = self.subscriptions.acquire(key.clone()).await;
            if self
                .lock()
                .held
                .get(&key)
                .is_none_or(|held| held.generation != generation)
            {
                continue;
            }
            if !is_current_connection(service, &connection) {
                return;
            }
            let resumed = match prepared {
                Ok((params, _payer)) => {
                    request_thread_resume(&connection, thread_id, &params).await
                }
                Err(error) => Err(error),
            };
            if !is_current_connection(service, &connection) {
                return;
            }
            if let Err(error) = resumed {
                CodexTransportDiagnostic::ConversationResumeFailed {
                    thread_id: thread_id.clone(),
                    error: Box::new(error),
                }
                .report();
                self.drop_if_current(&key, generation);
                continue;
            }
            // The route survives a redial. Re-registering it by session id would
            // replace a moved or closed queue with the current lead.
            drop(subscription);
            self.release_once_idle(key, generation).await;
        }
    }

    /// End the commands of the closing lead or independent agent alone, then
    /// release each conversation once its command list is empty.
    pub(crate) async fn forget_session(
        self: &Arc<Self>,
        session_id: &SessionId,
        independent_agent: Option<AgentId>,
    ) {
        let held: Vec<_> = self
            .lock()
            .held
            .iter_mut()
            .filter(|(_, held)| {
                held.sender.session_id() == *session_id
                    && held.independent_agent == independent_agent
            })
            .map(|(key, held)| {
                held.is_closing = true;
                (key.clone(), held.generation)
            })
            .collect();
        for (key, generation) in held {
            self.release_once_idle(key, generation).await;
        }
    }

    /// Capture the holds of the process that just ended before dispatching cleanup.
    /// A subsequent launch of the same service may already be holding the same ids
    /// by the time cleanup gets the subscription lock.
    pub(crate) fn forget_service(
        self: &Arc<Self>,
        service_id: CodexServiceId,
    ) -> impl Future<Output = ()> + use<> {
        let release = Arc::clone(self);
        let dropped: Vec<_> = self
            .lock()
            .held
            .iter()
            .filter(|((id, _), _)| *id == service_id)
            .map(|(key, held)| (key.clone(), held.generation))
            .collect();
        async move {
            for (key, generation) in dropped {
                let _subscription = release.subscriptions.acquire(key.clone()).await;
                release.drop_if_current(&key, generation);
            }
        }
    }

    // Reads the list and lets the conversation go once it is empty. An unreadable list keeps it
    // held, reported, and its next frame reads the list again: letting it go would end a command
    // that may still run. A service no longer running counts as empty.
    async fn release_once_idle(&self, key: (CodexServiceId, String), generation: u64) {
        let _subscription = self.subscriptions.acquire(key.clone()).await;
        let thread_id = &key.1;
        let (service, is_closing) = {
            let mut state = self.lock();
            let Some(held) = state
                .held
                .get_mut(&key)
                .filter(|held| held.generation == generation)
            else {
                return;
            };
            held.is_read_queued = false;
            held.is_list_read_owed = false;
            (held.service.upgrade(), held.is_closing)
        };
        if let Some(service) = &service {
            // A redial clears the connection while the service and its commands still run.
            // The service's exit forgets its holds, and a reconnect resumes them.
            let Ok(connection) = service.connection() else {
                if !service.is_serving() && service.connection().is_err() {
                    self.drop_if_current(&key, generation);
                }
                return;
            };
            if is_closing {
                close_codex_running_commands(&connection, thread_id).await;
            }
            let listed = list_codex_running_commands(&connection, thread_id).await;
            // A reconnect takes over the hold. An old reply must not remove its route.
            if !is_current_connection(service, &connection) {
                return;
            }
            match listed {
                Ok(commands) if !commands.is_empty() => return,
                Ok(_none) => {}
                Err(error) => {
                    CodexTeardownStep::BackgroundTerminalList.report_failed(error);
                    if let Some(held) = self.lock().held.get_mut(&key)
                        && held.generation == generation
                    {
                        held.is_list_read_owed = true;
                    }
                    return;
                }
            }
            // Keep the id occupied until this exact socket has answered the unsubscribe.
            unsubscribe_codex_thread(&connection, thread_id).await;
            if !is_current_connection(service, &connection) {
                return;
            }
        }
        self.drop_if_current(&key, generation);
    }

    fn take_if_current(
        &self,
        key: &(CodexServiceId, String),
        generation: u64,
    ) -> Option<HeldConversation> {
        let mut state = self.lock();
        if state.held.get(key)?.generation != generation {
            return None;
        }
        state.held.remove(key)
    }

    // Forgets a held conversation with no request to Codex, which no longer holds it for the
    // daemon.
    fn drop_if_current(&self, key: &(CodexServiceId, String), generation: u64) {
        let service = self
            .lock()
            .held
            .get(key)
            .and_then(|held| held.service.upgrade());
        if let Some(service) = service {
            service.release_held_thread(&key.1, || {
                self.take_if_current(key, generation)
                    .map(|held| held.sender)
            });
        } else {
            drop(self.take_if_current(key, generation));
        }
        self.released.notify_waiters();
    }
}

fn is_current_connection(
    service: &CodexService,
    connection: &Arc<CodexAppServerConnection>,
) -> bool {
    !connection.is_closed()
        && service
            .connection()
            .is_ok_and(|live| Arc::ptr_eq(connection, &live))
}

/// Whether a frame may have changed what the conversation runs: a command's end, or the
/// conversation going idle at a turn's end.
pub(crate) fn is_list_change(method: &str, params: &RawValue) -> bool {
    let is_watched = method == ITEM_COMPLETED_METHOD || method == THREAD_STATUS_CHANGED_METHOD;
    if !is_watched {
        return false;
    }
    let Some(frame) = read_codex_object::<ReleaseFrame>(params.get()) else {
        return false;
    };
    if method == ITEM_COMPLETED_METHOD {
        return read_member_type(frame.item).as_deref() == Some(COMMAND_EXECUTION_ITEM_TYPE);
    }
    read_member_type(frame.status).as_deref() == Some(CODEX_IDLE_THREAD_STATUS)
}

fn read_member_type(member: Option<TypedMember>) -> Option<String> {
    member?
        .member_type
        .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok())
}

#[cfg(test)]
mod tests;
