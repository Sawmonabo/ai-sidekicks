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
    end_codex_running_commands, list_codex_running_commands,
};
use crate::session::errors::CodexError;
use crate::session::establishment::mcp_read::{CodexServerRead, read_codex_loaded_servers};
use crate::session::establishment::resumed_thread::{compose_reopen_params, request_thread_resume};
use crate::session::inbound::CodexSessionInbound;
use crate::session::slots::{let_go_codex_thread, unsubscribe_codex_thread};
use crate::thread::settings::CodexThreadSettings;
use crate::transport::connection::{CodexAppServerConnection, read_codex_object};
use crate::transport::diagnostics::{CodexTeardownStep, CodexTransportDiagnostic};

/// The status type of a conversation with no turn running.
const CODEX_IDLE_THREAD_STATUS: &str = "idle";

// A conversation held only for the commands it still runs, the session it belonged to and that
// session's memory switch, which a resume on a connection opened again carries.
struct HeldConversation {
    service: Weak<CodexService>,
    service_id: CodexServiceId,
    session_id: SessionId,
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
    held: HashMap<String, HeldConversation>,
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
    subscriptions: KeyedLock<String>,
}

impl CodexConversationRelease {
    fn lock(&self) -> MutexGuard<'_, ReleaseState> {
        lock(&self.state)
    }

    /// Holds `thread_id` until its last command ends, keeping its folder, denies and memory switch
    /// for a reconnect. Routing to `session_id` starts before the first command list request.
    pub(crate) async fn let_go(
        self: &Arc<Self>,
        service: &Arc<CodexService>,
        thread_id: String,
        session_id: SessionId,
        account: ProviderAccountId,
        settings: CodexThreadSettings,
    ) {
        let subscription = self.subscriptions.acquire(thread_id.clone()).await;
        let generation = {
            let mut state = self.lock();
            state.next_generation += 1;
            let generation = state.next_generation;
            let previous = state.held.insert(
                thread_id.clone(),
                HeldConversation {
                    service: Arc::downgrade(service),
                    service_id: service.id(),
                    session_id,
                    account,
                    folders: settings.profile_folders,
                    auto_memory: settings.auto_memory,
                    is_list_read_owed: false,
                    is_read_queued: false,
                    is_closing: false,
                    generation,
                },
            );
            if previous.is_some_and(|held| held.service_id != service.id()) {
                self.released.notify_waiters();
            }
            generation
        };
        // A session whose task ended has no frames left to admit.
        let _unheard = service.register_thread_and_queue(
            thread_id.clone(),
            session_id,
            CodexSessionInbound::HeldThread {
                thread_id: thread_id.clone(),
                is_held: true,
            },
        );
        drop(subscription);
        self.release_once_idle(thread_id, generation).await;
    }

    /// Whether a frame of `thread_id` on the service `service_id` belongs to a conversation held
    /// only for the commands it still runs. A command's end there, the conversation going idle,
    /// or any frame of one whose list was unreadable reads the list again. Called on the service's
    /// reader, so the decision is made in the frame's place.
    pub(crate) fn observe_frame(
        self: &Arc<Self>,
        service_id: CodexServiceId,
        thread_id: &str,
        method: &str,
        params: &RawValue,
    ) -> bool {
        let generation = {
            let mut state = self.lock();
            let Some(held) = state.held.get_mut(thread_id) else {
                return false;
            };
            if held.service_id != service_id {
                return false;
            }
            if held.is_read_queued || !(held.is_list_read_owed || is_list_change(method, params)) {
                return true;
            }
            held.is_read_queued = true;
            held.generation
        };
        let release = Arc::clone(self);
        let thread_id = thread_id.to_owned();
        tokio::spawn(async move { release.release_once_idle(thread_id, generation).await });
        true
    }

    /// Forgets and unsubscribes from every conversation a session holds on `service`, its
    /// helpers' included, that `is_released` names, except those held here, whose frames keep
    /// reaching the session until their commands end; answers the ones let go. A helper stays
    /// loaded while a connection subscribes to it, its lead's unload aside, and Codex refuses to
    /// load it anywhere else meanwhile.
    pub(crate) fn release_session_threads<'service>(
        &self,
        service: &'service CodexService,
        session_id: &SessionId,
        is_released: impl Fn(&str) -> bool,
    ) -> impl Future<Output = Vec<String>> + 'service {
        let mut released = service.threads_of(session_id);
        {
            let state = self.lock();
            released.retain(|thread_id| {
                state
                    .held
                    .get(thread_id)
                    .is_none_or(|held| held.service_id != service.id())
            });
        }
        released.retain(|thread_id| is_released(thread_id));
        async move {
            join_all(
                released
                    .iter()
                    .map(|thread_id| let_go_codex_thread(service, thread_id)),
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
            if !self
                .lock()
                .held
                .values()
                .any(|held| held.service_id == service_id)
            {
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
            .filter(|(_, held)| held.service_id == service.id())
            .map(|(thread_id, held)| {
                (
                    thread_id.clone(),
                    held.session_id,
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
        for (thread_id, session_id, account, mut folders, auto_memory, generation) in held {
            if !is_current_connection(service, &connection) {
                return;
            }
            let prepared = async {
                folders
                    .refresh_permissions(
                        services,
                        &account,
                        service.dependencies().guest.as_ref(),
                        None,
                    )
                    .await?;
                let folder = &folders.working_directory;
                let loaded =
                    read_codex_loaded_servers(&connection, folder, CodexServerRead::Disabled)
                        .await?;
                // This subscription observes existing commands. If Codex loads the thread again,
                // give it no servers and no write access to the project.
                let params = compose_reopen_params(
                    &thread_id,
                    &folders,
                    PermissionLevel::Readonly,
                    auto_memory,
                    &loaded,
                    loaded.disabled_servers(),
                )
                .await;
                Ok::<_, CodexError>(params)
            }
            .await;
            let subscription = self.subscriptions.acquire(thread_id.clone()).await;
            if self
                .lock()
                .held
                .get(&thread_id)
                .is_none_or(|held| held.generation != generation)
            {
                continue;
            }
            if !is_current_connection(service, &connection) {
                return;
            }
            let resumed = match prepared {
                Ok(params) => request_thread_resume(&connection, &thread_id, &params).await,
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
                self.drop_if_current(&thread_id, generation);
                continue;
            }
            service.register_thread(thread_id.clone(), session_id);
            drop(subscription);
            self.release_once_idle(thread_id, generation).await;
        }
    }

    /// Ends the commands of each conversation a closing session still holds, as its close does
    /// for its own, then reads each list again and lets each go once it is empty.
    pub(crate) async fn forget_session(self: &Arc<Self>, session_id: &SessionId) {
        let held: Vec<_> = self
            .lock()
            .held
            .iter_mut()
            .filter(|(_, held)| held.session_id == *session_id)
            .map(|(thread_id, held)| {
                held.is_closing = true;
                (thread_id.clone(), held.generation)
            })
            .collect();
        for (thread_id, generation) in held {
            self.release_once_idle(thread_id, generation).await;
        }
    }

    /// Forgets the conversations held on a service whose process ended, or which the daemon
    /// stopped: the commands they ran ended with it.
    pub(crate) async fn forget_service(&self, service_id: CodexServiceId) {
        let dropped: Vec<(String, u64)> = self
            .lock()
            .held
            .iter()
            .filter(|(_, held)| held.service_id == service_id)
            .map(|(thread_id, held)| (thread_id.clone(), held.generation))
            .collect();
        for (thread_id, generation) in dropped {
            let _subscription = self.subscriptions.acquire(thread_id.clone()).await;
            self.drop_if_current(&thread_id, generation);
        }
    }

    // Reads the list and lets the conversation go once it is empty. An unreadable list keeps it
    // held, reported, and its next frame reads the list again: letting it go would end a command
    // that may still run. A service no longer running counts as empty.
    async fn release_once_idle(&self, thread_id: String, generation: u64) {
        let _subscription = self.subscriptions.acquire(thread_id.clone()).await;
        let (service, session_id, is_closing) = {
            let mut state = self.lock();
            let Some(held) = state
                .held
                .get_mut(&thread_id)
                .filter(|held| held.generation == generation)
            else {
                return;
            };
            held.is_read_queued = false;
            held.is_list_read_owed = false;
            (held.service.upgrade(), held.session_id, held.is_closing)
        };
        if let Some(service) = &service {
            // A redial clears the connection while the service and its commands still run.
            // The service's exit forgets its holds, and a reconnect resumes them.
            let Ok(connection) = service.connection() else {
                if !service.is_serving() && service.connection().is_err() {
                    self.drop_if_current(&thread_id, generation);
                }
                return;
            };
            if is_closing {
                end_codex_running_commands(&connection, &thread_id, true).await;
            }
            let listed = list_codex_running_commands(&connection, &thread_id).await;
            // A reconnect takes over the hold. An old reply must not remove its route.
            if !is_current_connection(service, &connection) {
                return;
            }
            match listed {
                Ok(process_ids) if !process_ids.is_empty() => return,
                Ok(_none) => {}
                Err(error) => {
                    CodexTeardownStep::BackgroundTerminalList.report_failed(error);
                    if let Some(held) = self.lock().held.get_mut(&thread_id)
                        && held.generation == generation
                    {
                        held.is_list_read_owed = true;
                    }
                    return;
                }
            }
            release_route(service, &thread_id, &session_id);
            unsubscribe_codex_thread(&connection, &thread_id).await;
        }
        drop(self.take_if_current(&thread_id, generation));
    }

    fn take_if_current(&self, thread_id: &str, generation: u64) -> Option<HeldConversation> {
        let mut state = self.lock();
        if state.held.get(thread_id)?.generation != generation {
            return None;
        }
        let held = state.held.remove(thread_id);
        self.released.notify_waiters();
        held
    }

    // Forgets a held conversation with no request to Codex, which no longer holds it for the
    // daemon.
    fn drop_if_current(&self, thread_id: &str, generation: u64) {
        let Some(held) = self.take_if_current(thread_id, generation) else {
            return;
        };
        if let Some(service) = held.service.upgrade() {
            release_route(&service, thread_id, &held.session_id);
        }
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

// Remove the route and queue its marker together so no later frame reaches the session.
fn release_route(service: &CodexService, thread_id: &str, session_id: &SessionId) {
    // A session whose task ended has no frames left to admit.
    let _unheard = service.release_thread_and_queue(
        thread_id,
        session_id,
        CodexSessionInbound::HeldThread {
            thread_id: thread_id.to_owned(),
            is_held: false,
        },
    );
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
