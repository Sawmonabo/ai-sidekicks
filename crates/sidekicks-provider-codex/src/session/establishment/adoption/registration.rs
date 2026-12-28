//! Keep the adopted conversations reserved until their subscriptions have been
//! transferred or canceled on the same connection, including a canceled resume.

use std::collections::HashSet;
use std::sync::{Arc, Weak};

use futures::stream::{self, StreamExt};

use crate::hooks::tools::CodexHookTools;
use crate::mcp::proxy::CodexProxy;
use crate::run::routes::{CodexRunBinding, CodexRunRoutes};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::session::inbound::CodexSessionInboundSender;
use crate::session::slots::unsubscribe_codex_thread;
use crate::session::state::CodexSessionRecord;
use crate::transport::connection::CodexAppServerConnection;

/// The first resume attaches a new actor. An in-place resume may already own its root.
#[derive(Clone, Copy)]
pub(crate) enum Opening<'a> {
    /// Claim the conversation and every loaded helper at once.
    Adopt(&'a [String]),
    /// Recover the current root on the selected service.
    Reopen(&'a Arc<CodexService>),
    /// Claim a new fork on the queue that still owns its source.
    Fork(&'a str),
}

/// The queues claimed by one attempt, and any resume it has sent.
pub(crate) struct Reservation(Option<Pending>);

struct Pending {
    service: Arc<CodexService>,
    connection: Arc<CodexAppServerConnection>,
    sender: CodexSessionInboundSender,
    registered: Vec<String>,
    subscribing: HashSet<String>,
    detach_lead: bool,
    agent: Option<Arc<CodexHookTools>>,
    deliveries: Option<PendingDeliveries>,
}

// These routes can already receive hooks while adoption awaits usage and settings.
struct PendingDeliveries {
    routes: Arc<CodexRunRoutes>,
    binding: CodexRunBinding,
    proxy: Option<Weak<CodexProxy>>,
}

impl Reservation {
    /// Reserve every loaded thread together before tracking replayed requests.
    /// A conflicting queue leaves the current owner untouched.
    pub(crate) fn new(
        record: &CodexSessionRecord,
        connection: &Arc<CodexAppServerConnection>,
        hooks: &Arc<CodexHookTools>,
        opening: Opening<'_>,
    ) -> Result<Self, CodexError> {
        let agent = record.thread_settings.agent.is_some().then_some(hooks);
        let (service, registered, in_place, fork) = match opening {
            Opening::Adopt(threads) => (&record.service, threads, false, None),
            Opening::Reopen(service) => {
                (service, std::slice::from_ref(&record.thread_id), true, None)
            }
            Opening::Fork(id) => (&record.service, &[][..], true, Some(id)),
        };
        let held = fork.is_some()
            || service.reserve_conversation(&record.inbound, agent, registered, in_place)?;
        let mut reservation = Self(Some(Pending {
            service: Arc::clone(service),
            connection: Arc::clone(connection),
            sender: record.inbound.clone(),
            registered: if held {
                Vec::new()
            } else {
                registered.to_vec()
            },
            subscribing: if held {
                HashSet::new()
            } else {
                HashSet::from([record.thread_id.clone()])
            },
            detach_lead: !in_place && agent.is_none(),
            agent: agent.cloned(),
            deliveries: None,
        }));
        if let Some(thread) = fork {
            reservation.reserve_fork(thread.to_owned())?;
        }
        Ok(reservation)
    }

    /// Reserve a newly reopened helper through its reply. Leave an existing subscription
    /// with its owner and reject a changed connection or another queue's conversation.
    pub(in crate::session::establishment) fn restore_helper(
        record: &CodexSessionRecord,
        connection: &CodexAppServerConnection,
        thread: &str,
    ) -> Result<Option<Self>, CodexError> {
        let Some(connection) = record.service.reserve_restored_helper(
            &record.inbound,
            &record.thread_id,
            thread,
            connection,
        )?
        else {
            return Ok(None);
        };
        Ok(Some(Self(Some(Pending {
            service: Arc::clone(&record.service),
            connection,
            sender: record.inbound.clone(),
            registered: vec![thread.to_owned()],
            subscribing: HashSet::from([thread.to_owned()]),
            detach_lead: false,
            agent: None,
            deliveries: None,
        }))))
    }

    /// The original queue already holds this thread, even if the request fails.
    pub(crate) fn was_held(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|pending| pending.registered.is_empty())
    }

    /// Reserve the new fork before its settings and history reads. A recovery
    /// fork must be new even when the source belongs to this same queue.
    pub(crate) fn reserve_fork(&mut self, thread: String) -> Result<(), CodexError> {
        let pending = self.0.as_mut().expect("the resume has not committed");
        if pending.service.reserve_conversation(
            &pending.sender,
            pending.agent.as_ref(),
            std::slice::from_ref(&thread),
            true,
        )? {
            return Err(CodexError::Transport {
                detail: "The Codex fork did not start a new conversation.".to_owned(),
                cause: None,
            });
        }
        pending.registered.push(thread.clone());
        pending.subscribing.insert(thread);
        Ok(())
    }

    /// Track the helper before sending its request, even if the reply never arrives.
    pub(super) fn subscribing(&mut self, thread: &str) {
        if let Some(pending) = &mut self.0 {
            pending.subscribing.insert(thread.to_owned());
        }
    }

    /// The root refused the request or the caller already canceled its subscription.
    pub(crate) fn refused(mut self) {
        if let Some(pending) = self.withdraw() {
            pending.release();
        }
    }

    /// Wait for cleanup while keeping it tracked if the attempt is canceled.
    pub(crate) async fn rollback(mut self) {
        if let Some(pending) = self.withdraw() {
            let tasks = pending.service.dependencies().tasks.clone();
            if let Err(error) = tasks.spawn(pending.rollback()).await {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "Codex cleanup stopped"
                );
            }
        }
    }

    /// Release gone helpers without surrendering the root or any prepared fork.
    pub(super) async fn release_gone(&mut self, gone: &[String]) {
        let Some(pending) = &mut self.0 else {
            return;
        };
        for thread in gone {
            if pending.subscribing.contains(thread) {
                pending.unsubscribe(thread).await;
                pending.subscribing.remove(thread);
            }
        }
        pending
            .service
            .rollback_registration(&pending.sender, gone, false);
        pending.registered.retain(|thread| !gone.contains(thread));
    }

    /// Track exactly the routes a new binding is about to publish.
    pub(super) fn stage_deliveries(
        &mut self,
        routes: &Arc<CodexRunRoutes>,
        binding: &CodexRunBinding,
        record: &CodexSessionRecord,
    ) {
        let pending = self.0.as_mut().expect("the adoption has not committed");
        pending.deliveries = Some(PendingDeliveries {
            routes: Arc::clone(routes),
            binding: binding.clone(),
            proxy: record.mcp_proxy().map(Arc::downgrade),
        });
    }

    // Withdraw synchronously while the slot still belongs to this attempt.
    fn withdraw(&mut self) -> Option<Pending> {
        let pending = self.0.take()?;
        if let Some(delivery) = &pending.deliveries {
            delivery
                .routes
                .withdraw_adoption(&delivery.binding, delivery.proxy.as_ref());
        }
        Some(pending)
    }

    /// The session now owns every remaining subscription and delivery.
    pub(crate) fn commit(mut self) {
        if let Some(pending) = self.0.take() {
            pending.service.commit_registration(&pending.registered);
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(pending) = self.withdraw() {
            let tasks = pending.service.dependencies().tasks.clone();
            tasks.spawn(pending.rollback());
        }
    }
}

impl Pending {
    fn release(&self) {
        if !self.registered.is_empty() {
            self.service
                .rollback_registration(&self.sender, &self.registered, self.detach_lead);
        }
    }

    async fn unsubscribe(&self, thread: &str) {
        if !self.connection.is_closed() && self.service.registered_on(&self.sender, thread) {
            unsubscribe_codex_thread(&self.connection, thread).await;
        }
    }

    async fn rollback(mut self) {
        let threads = std::mem::take(&mut self.subscribing);
        let pending = &self;
        stream::iter(threads)
            .for_each_concurrent(
                8,
                |thread| async move { pending.unsubscribe(&thread).await },
            )
            .await;
        self.release();
    }
}
