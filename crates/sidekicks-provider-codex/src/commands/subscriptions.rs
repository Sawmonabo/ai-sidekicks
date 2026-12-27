//! The listeners and reads that replace a session's command list.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::commands::ProviderCommandListResponse;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::ProviderCommandsSubscription;
use sidekicks_provider::driver::ports::resolve_run_folder;
use sidekicks_provider::driver::read_current_account;
use sidekicks_provider::driver::session_control::{ProviderCommandsListener, SessionAccountPin};
use sidekicks_std::mutex_lock::lock;

use super::{
    CodexCommandSource, CodexProviderCommandCache, CommandListener, ListSendReason, RestingRead,
    RestingReadKey, RestingWaiter,
};
use crate::DESCRIPTOR;
use crate::daybreak::CommandThread;
use crate::service::home::CodexConversationHome;
use crate::service::supervisor::CodexService;
use crate::transport::diagnostics::CodexTransportDiagnostic;

impl CodexProviderCommandCache {
    /// Follows a session's list, idle or busy: `listener` gets the current list once it is read
    /// and each new one after Codex's skills or a tool server's prompts change, until the
    /// subscription drops. Dormant reads follow the recorded conversation's home.
    pub(crate) fn subscribe(
        self: &Arc<Self>,
        session_id: SessionId,
        account: Option<ProviderAccountId>,
        listener: ProviderCommandsListener,
    ) -> ProviderCommandsSubscription {
        let resting = RestingReadKey {
            session_id,
            account,
        };
        let id = {
            let mut state = lock(&self.state);
            state.next_listener_id += 1;
            state.next_listener_id
        };
        let stop_watching = self.server_prompts.port().map(|port| {
            let cache = Arc::downgrade(self);
            port.watch_prompts(
                session_id,
                Arc::new(move || {
                    if let Some(cache) = cache.upgrade() {
                        cache.send_list(session_id, id, ListSendReason::Change);
                    }
                }),
            )
        });
        lock(&self.state)
            .listeners
            .entry(session_id)
            .or_default()
            .push(CommandListener {
                id,
                listener,
                resting,
                requested_ticket: 0,
                stop_watching,
            });
        self.send_list(session_id, id, ListSendReason::Subscribe);
        let cache = Arc::downgrade(self);
        ProviderCommandsSubscription::new(move || {
            let Some(cache) = cache.upgrade() else {
                return;
            };
            let removed = {
                let mut state = lock(&cache.state);
                let listeners = state.listeners.entry(session_id).or_default();
                let removed = listeners
                    .iter()
                    .position(|kept| kept.id == id)
                    .map(|at| listeners.remove(at));
                if listeners.is_empty() {
                    state.listeners.remove(&session_id);
                }
                // A read at rest no listener waits on any more is dropped, its service with it.
                state.reads_at_rest.retain(|key, read| {
                    if key.session_id == session_id {
                        read.waiters.retain(|waiter| waiter.listener_id != id);
                    }
                    let is_waited_on = !read.waiters.is_empty();
                    if !is_waited_on {
                        read.task.abort();
                    }
                    is_waited_on
                });
                removed
            };
            if let Some(stop_watching) = removed.and_then(|removed| removed.stop_watching) {
                stop_watching();
            }
        })
    }

    /// Discards a session's held listing after Codex's skills changed, then reads it again for
    /// its listeners.
    pub(crate) fn refresh(self: &Arc<Self>, session_id: SessionId) {
        self.discard_listing(session_id);
        let listeners: Vec<u64> = lock(&self.state)
            .listeners
            .get(&session_id)
            .map_or_default(|listeners| listeners.iter().map(|kept| kept.id).collect());
        for listener_id in listeners {
            self.send_list(session_id, listener_id, ListSendReason::Change);
        }
    }

    /// Forgets a closed session: its listing, its generation, its listeners and their watches, and
    /// its reads at rest, stopped with their services.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        let listeners = {
            let mut state = lock(&self.state);
            state.listings.remove(&session_id);
            state.generation_by_session.remove(&session_id);
            state.failing_sessions.remove(&session_id);
            state.reads_at_rest.retain(|key, read| {
                let is_session_read = key.session_id == session_id;
                if is_session_read {
                    read.task.abort();
                }
                !is_session_read
            });
            state.listeners.remove(&session_id).unwrap_or_default()
        };
        for stop_watching in listeners.into_iter().filter_map(|kept| kept.stop_watching) {
            stop_watching();
        }
    }

    // Mark the request before any await. A late prompt or skill reply must never
    // overwrite a newer session or resurrect a list after a failed replacement.
    fn send_list(
        self: &Arc<Self>,
        session_id: SessionId,
        listener_id: u64,
        reason: ListSendReason,
    ) {
        let (ticket, key) = {
            let mut state = lock(&self.state);
            let Some(kept) = state
                .listeners
                .get_mut(&session_id)
                .and_then(|listeners| listeners.iter_mut().find(|held| held.id == listener_id))
            else {
                return;
            };
            let ticket = self.next_ticket.fetch_add(1, Ordering::Relaxed);
            kept.requested_ticket = ticket;
            (ticket, kept.resting.clone())
        };
        if let Some(source) = (self.source_for)(session_id) {
            let cache = Arc::clone(self);
            tokio::spawn(async move {
                let read = cache
                    .command_entries(&source, true)
                    .await
                    .map(|entries| source.list(entries));
                let list = cache
                    .settle_list_read(session_id, read.map_err(Into::into))
                    .unwrap_or_else(|| source.list(Vec::new()));
                cache.deliver(session_id, listener_id, ticket, list);
            });
            return;
        }
        {
            let mut state = lock(&self.state);
            if !state.listeners.get(&session_id).is_some_and(|listeners| {
                listeners
                    .iter()
                    .any(|held| held.id == listener_id && held.requested_ticket == ticket)
            }) {
                return;
            }
            if let Some(read) = state.reads_at_rest.get_mut(&key) {
                // A listener already waiting takes the newer ticket, so its answer goes out once.
                let waiting = read
                    .waiters
                    .iter_mut()
                    .find(|held| held.listener_id == listener_id);
                match waiting {
                    Some(held) => held.ticket = ticket,
                    None => read.waiters.push(RestingWaiter {
                        listener_id,
                        ticket,
                    }),
                }
                read.is_stale |= reason == ListSendReason::Change;
                return;
            }
            // Spawned under the lock, so the handle kept is this read's: the task waits on the
            // lock before it can settle.
            let cache = Arc::clone(self);
            let task_key = key.clone();
            let task = tokio::spawn(async move { cache.run_read_at_rest(task_key).await });
            let read = RestingRead {
                waiters: vec![RestingWaiter {
                    listener_id,
                    ticket,
                }],
                is_stale: false,
                task: task.abort_handle(),
            };
            state.reads_at_rest.insert(key, read);
        }
    }

    // Coalesce listeners only while the same read is current. A change during discovery
    // consumes that answer and starts one fresh read, never a second concurrent process.
    async fn run_read_at_rest(self: &Arc<Self>, key: RestingReadKey) {
        let session_id = key.session_id;
        loop {
            let read = self.read_list_at_rest(&key).await;
            let settled = {
                let mut state = lock(&self.state);
                if let Some(held) = state.reads_at_rest.get_mut(&key)
                    && held.is_stale
                {
                    held.is_stale = false;
                    continue;
                }
                state.reads_at_rest.remove(&key)
            };
            if let Some(held) = settled
                && let Some(list) = self.settle_list_read(session_id, read)
            {
                for waiter in held.waiters {
                    self.deliver(session_id, waiter.listener_id, waiter.ticket, list.clone());
                }
            }
            return;
        }
    }

    // A pinned conversation lives on its stored account's home. A switching
    // conversation stays on the switching home even when its payer changes.
    // Never start a lasting switch service to display an idle list.
    async fn read_list_at_rest(
        &self,
        key: &RestingReadKey,
    ) -> Result<ProviderCommandListResponse, DriverError> {
        let session_id = key.session_id;
        let engine = self
            .run_engine
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        let read_leg = || engine.read_session_leg(session_id, DESCRIPTOR.provider_id(), None);
        let leg = read_leg().await.map_err(DriverError::Internal)?;
        let directory = resolve_run_folder(&self.spawn_contexts, session_id).await?;
        let folder = directory.as_deref();
        let follows = CodexConversationHome::for_session(
            SessionAccountPin::for_binding(key.account.as_ref()),
            leg.as_ref().map(|leg| &leg.runtime_metadata),
        )? == CodexConversationHome::Switching;
        let account = if follows {
            read_current_account(&self.provider_accounts, DESCRIPTOR.provider_id()).await?
        } else {
            leg.as_ref()
                .map(|leg| &leg.spawn_config.provider_account_id)
                .or(key.account.as_ref())
                .expect("a pinned read has a payer")
                .clone()
        };
        let guest = self.registry.session_guest(session_id, &account).await?;
        let thread = leg.as_ref().and_then(|leg| leg.resume_handle.as_ref());
        let payer = &account;
        let read = |service: Arc<CodexService>| async move {
            let switching = CodexConversationHome::of_service(service.home())
                == CodexConversationHome::Switching;
            let mut source =
                CodexCommandSource::at_rest(session_id, service, payer.clone(), folder);
            source.daybreak = thread.map(|thread| {
                if follows == switching {
                    CommandThread::Stored(thread.clone())
                } else {
                    CommandThread::Dormant
                }
            });
            let entries = self.command_entries(&source, false).await?;
            Ok::<_, DriverError>(source.list(entries))
        };
        let result = if follows
            && let Some(service) = self.registry.serving_switching_service(guest.as_deref())
            && !service.is_coming_back()
            && service.provider_account_id().as_ref() == Some(&account)
        {
            Box::pin(read(service)).await?
        } else {
            Box::pin(
                self.registry
                    .read_on_account_home(&account, guest.as_ref(), |service| {
                        Box::pin(read(service))
                    }),
            )
            .await?
        };
        // An in-place move can change both handle and payer. A fresh live source
        // also supersedes an otherwise unchanged stored conversation.
        if (self.source_for)(session_id).is_some()
            || read_leg().await.map_err(DriverError::Internal)? != leg
            || (follows
                && read_current_account(&self.provider_accounts, DESCRIPTOR.provider_id()).await?
                    != account)
        {
            return Err(crate::account::switch::changed_service());
        }
        Ok(result)
    }

    // The list `read` answered for `session_id`; a failure is reported where the session's last
    // read did not fail too, and answers none, its listeners waiting for the next list.
    fn settle_list_read(
        &self,
        session_id: SessionId,
        read: Result<ProviderCommandListResponse, DriverError>,
    ) -> Option<ProviderCommandListResponse> {
        let error = match read {
            Ok(list) => {
                lock(&self.state).failing_sessions.remove(&session_id);
                return Some(list);
            }
            Err(error) => error,
        };
        let words = error.to_string();
        let is_new = {
            let mut state = lock(&self.state);
            // A session no one listens to any more, a closed one among them, keeps no entry.
            !state.listeners.contains_key(&session_id)
                || state
                    .failing_sessions
                    .insert(session_id, words.clone())
                    .is_none_or(|reported| reported != words)
        };
        if is_new {
            CodexTransportDiagnostic::ProviderCommandListFailed {
                session_id,
                error: Box::new(error),
            }
            .report();
        }
        None
    }

    // Only the latest requested read can publish. Delivery and invalidation share the lock.
    fn deliver(
        &self,
        session_id: SessionId,
        listener_id: u64,
        ticket: u64,
        list: ProviderCommandListResponse,
    ) {
        let mut state = lock(&self.state);
        if let Some(kept) = state
            .listeners
            .get_mut(&session_id)
            .and_then(|listeners| listeners.iter_mut().find(|held| held.id == listener_id))
            && ticket == kept.requested_ticket
        {
            kept.requested_ticket = 0;
            (kept.listener)(list);
        }
    }
}
