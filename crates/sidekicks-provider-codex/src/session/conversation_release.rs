//! Letting go of a conversation a session moved off. Codex unloads a conversation once no client
//! holds it, and the commands it still runs end with it, so the old conversation stays subscribed,
//! its command rows reaching the session, until `thread/backgroundTerminals/list` reads no command
//! of it running. Each command's end, and each turn's end the conversation reports, reads the list
//! again, with no timer, and a list that could not be read is read again at the conversation's
//! next frame. A new connection observes only running commands. Resuming just to subscribe
//! could reload an idle thread and start its goal.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use futures::future::join_all;
use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::Notify;

use crate::app_server_protocol::{
    COMMAND_EXECUTION_ITEM_TYPE, ITEM_COMPLETED_METHOD, THREAD_CLOSED_METHOD,
    THREAD_STATUS_CHANGED_METHOD,
};
use crate::service::supervisor::{CodexService, CodexServiceId};
use crate::session::background_terminals::{
    close_codex_running_commands, list_codex_running_commands,
};
use crate::session::inbound::CodexSessionInboundSender;
use crate::session::slots::{let_go_registered_thread, unsubscribe_codex_thread};
use crate::transport::connection::{CodexAppServerConnection, read_codex_object};
use crate::transport::diagnostics::CodexTeardownStep;

/// The status type of a conversation with no turn running.
const CODEX_IDLE_THREAD_STATUS: &str = "idle";

struct HeldConversation {
    service: Weak<CodexService>,
    sender: CodexSessionInboundSender,
    independent_agent: Option<AgentId>,
    account: ProviderAccountId,
    subscription: Weak<CodexAppServerConnection>,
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
    // Serialize list reads with a final unsubscribe or a new hold.
    subscriptions: KeyedLock<(CodexServiceId, String)>,
}

impl CodexConversationRelease {
    fn lock(&self) -> MutexGuard<'_, ReleaseState> {
        lock(&self.state)
    }

    /// Hold the original subscription and queue until the conversation's last command ends.
    pub(crate) async fn let_go(
        self: &Arc<Self>,
        service: &Arc<CodexService>,
        connection: &Arc<CodexAppServerConnection>,
        thread_id: String,
        sender: &CodexSessionInboundSender,
        account: ProviderAccountId,
        independent_agent: Option<AgentId>,
    ) {
        let key = (service.id(), thread_id);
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
                    independent_agent,
                    account,
                    subscription: Arc::downgrade(connection),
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
            if held.is_read_queued
                || !(held.is_list_read_owed
                    || method == THREAD_CLOSED_METHOD
                    || is_list_change(method, params))
            {
                return Some(held.sender.clone());
            }
            held.is_read_queued = true;
            (key, held.generation, held.sender.clone())
        };
        self.schedule_read(key, generation);
        Some(sender)
    }

    /// A redial loses the item subscription. The relay still sees the process exit.
    pub(crate) fn observe_exit(
        self: &Arc<Self>,
        service: &CodexService,
        session_id: SessionId,
        thread_id: &str,
    ) {
        let key = (service.id(), thread_id.to_owned());
        let Ok(current) = service.connection() else {
            // Recovery reads every held list.
            return;
        };
        let generation = {
            let mut state = self.lock();
            let Some(held) = state.held.get_mut(&key) else {
                return;
            };
            if held.is_read_queued
                || held.sender.session_id() != session_id
                || held.subscription.ptr_eq(&Arc::downgrade(&current))
            {
                return;
            }
            held.is_read_queued = true;
            held.generation
        };
        self.schedule_read(key, generation);
    }

    fn schedule_read(self: &Arc<Self>, key: (CodexServiceId, String), generation: u64) {
        let release = Arc::clone(self);
        tokio::spawn(async move { release.release_once_idle(key, generation).await });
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

    /// A previous thread can still have running commands while the current lead is idle.
    pub(crate) fn holds_session(&self, session: SessionId) -> bool {
        self.lock()
            .held
            .values()
            .any(|held| held.sender.session_id() == session)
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

    /// Reconcile held lists without asking a new socket to reload a conversation.
    pub(crate) async fn reconcile_service(&self, service_id: CodexServiceId) {
        let held: Vec<_> = self
            .lock()
            .held
            .iter()
            .filter(|((id, _), _)| *id == service_id)
            .map(|(key, held)| (key.clone(), held.generation))
            .collect();
        for (key, generation) in held {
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
        let (service, is_closing, account, subscription, session_id) = {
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
            (
                held.service.upgrade(),
                held.is_closing,
                held.account.clone(),
                held.subscription.clone(),
                held.sender.session_id(),
            )
        };
        if let Some(service) = &service {
            // A redial clears the connection while the service and its commands still run.
            // The service's exit forgets its holds, and a reconnect checks them.
            let Ok(connection) = service.connection() else {
                if !service.is_serving() && service.connection().is_err() {
                    self.drop_if_current(&key, generation);
                }
                return;
            };
            if service.session_of_thread(thread_id) != Some(session_id) {
                self.drop_if_current(&key, generation);
                return;
            }
            let detached = !subscription.ptr_eq(&Arc::downgrade(&connection));
            let relay_running = detached
                && service
                    .exec_relay()
                    .is_some_and(|relay| relay.reconcile_commands(session_id, thread_id));
            if is_closing {
                // The original socket still owns its subscription. A detached
                // observer may stop work only on its original payer.
                match detached
                    .then(|| service.hold_existing_payer(&account, &connection))
                    .transpose()
                {
                    Ok(_payer) => close_codex_running_commands(&connection, thread_id).await,
                    Err(error) => {
                        CodexTeardownStep::BackgroundTerminalTerminate.report_failed(error);
                    }
                }
            }
            let listed = list_codex_running_commands(&connection, thread_id).await;
            // A reconnect takes over the hold. An old reply must not remove its route.
            if !service.is_current_connection(&connection) {
                return;
            }
            match listed {
                Ok(commands) if !commands.is_empty() => return,
                Ok(_none) => {}
                Err(error) if detached && error.is_missing_thread(thread_id) => {}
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
            if relay_running {
                return;
            }
            if detached {
                // This socket never subscribed. It has nothing to unsubscribe.
                self.drop_if_current(&key, generation);
                return;
            }
            // Keep the id occupied until this exact socket has answered the unsubscribe.
            unsubscribe_codex_thread(&connection, thread_id).await;
            if !service.is_current_connection(&connection) {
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
