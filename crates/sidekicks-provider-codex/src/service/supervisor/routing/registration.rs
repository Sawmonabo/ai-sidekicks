//! Commit a conversation transfer or undo one without displacing a newer owner.

use std::collections::HashSet;
use std::sync::Arc;

use sidekicks_contracts::session::id::SessionId;
use tokio_util::sync::CancellationToken;

use crate::hooks::tools::CodexHookTools;
use crate::service::registry::PurgeSelection;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::session::inbound::{CodexSessionInbound, CodexSessionInboundSender};
use crate::transport::connection::CodexAppServerConnection;

/// Keep this conversation exclusive until its original connection has finished cleanup.
pub(crate) struct DormantConversation {
    service: Arc<CodexService>,
    thread: String,
    cleanup: Option<Arc<CodexAppServerConnection>>,
    purge: Option<PurgeSelection>,
}

impl DormantConversation {
    /// The unloaded copy now belongs to its handle.
    pub(crate) fn keep(mut self) {
        self.cleanup.take();
    }

    /// A canceled wait still leaves the tracked cleanup holding the reservation.
    pub(crate) async fn delete(mut self) -> Result<(), CodexError> {
        let connection = self.cleanup.take().expect("the copy has not been kept");
        let tasks = self.service.dependencies().tasks.clone();
        tasks
            .spawn(self.discard(connection))
            .await
            .map_err(|error| CodexError::Transport {
                detail: "Codex cleanup stopped.".to_owned(),
                cause: Some(Box::new(error)),
            })?
    }

    async fn discard(self, connection: Arc<CodexAppServerConnection>) -> Result<(), CodexError> {
        crate::session::slots::unsubscribe_codex_thread(&connection, &self.thread).await;
        crate::session::purge::delete_conversation_on(
            &connection,
            &self.thread,
            self.purge.as_ref(),
        )
        .await
    }
}

impl Drop for DormantConversation {
    fn drop(&mut self) {
        if let Some(connection) = self.cleanup.take() {
            let pending = Self {
                service: Arc::clone(&self.service),
                thread: self.thread.clone(),
                cleanup: None,
                purge: self.purge.take(),
            };
            self.service.dependencies().tasks.spawn(async move {
                if let Err(error) = pending.discard(connection).await {
                    tracing::warn!(%error, "a canceled Codex fork could not be deleted");
                }
            });
        } else {
            self.service.lock_routing().dormant.remove(&self.thread);
        }
    }
}

impl CodexService {
    /// Reserve a copy or purge target for deletion unless explicitly kept.
    pub(crate) fn reserve_dormant(
        self: &Arc<Self>,
        connection: &Arc<CodexAppServerConnection>,
        thread: &str,
        purge: Option<PurgeSelection>,
    ) -> Result<DormantConversation, CodexError> {
        let mut held = self.hold_dormant(thread)?;
        held.cleanup = Some(Arc::clone(connection));
        held.purge = purge;
        Ok(held)
    }

    /// Exclude live and competing dormant users. Dropping the hold only frees the id.
    pub(crate) fn hold_dormant(
        self: &Arc<Self>,
        thread: &str,
    ) -> Result<DormantConversation, CodexError> {
        let mut routing = self.lock_routing();
        if self.lock_threads().session_for(thread).is_some()
            || !routing.dormant.insert(thread.to_owned())
        {
            return Err(CodexError::Transport {
                detail: "The Codex conversation is already in use.".to_owned(),
                cause: None,
            });
        }
        Ok(DormantConversation {
            service: Arc::clone(self),
            thread: thread.to_owned(),
            cleanup: None,
            purge: None,
        })
    }

    /// Mark a copy before routing any of its frames, rejecting duplicate ids
    /// without changing the original conversation or its command permissions.
    pub(crate) fn register_side_question_thread(
        &self,
        thread_id: String,
        session_id: SessionId,
        owner: &Arc<CancellationToken>,
    ) -> Result<(), CodexError> {
        let mut routing = self.lock_routing();
        if routing.dormant.contains(&thread_id)
            || self.lock_threads().session_for(&thread_id).is_some()
        {
            return Err(CodexError::Transport {
                detail: "Codex did not open a separate conversation for the question.".to_owned(),
                cause: None,
            });
        }
        self.lock_threads()
            .mark_side_question(thread_id.clone(), Arc::clone(owner));
        self.register_routed_thread(&mut routing, thread_id, session_id);
        Ok(())
    }

    /// Allow a verified copy to check messages only on its original primary connection.
    pub(crate) fn confirm_copy_hook(
        &self,
        thread: &str,
        owner: &Arc<CancellationToken>,
        primary: &Arc<CodexAppServerConnection>,
        collaboration: crate::hooks::collaboration::CollaborationTools,
    ) {
        if !owner.is_cancelled()
            && self
                .connection_with_hooks()
                .is_ok_and(|(current, _)| Arc::ptr_eq(&current, primary))
        {
            self.lock_threads()
                .confirm_copy_hook(thread, owner, primary, collaboration);
        }
    }

    /// Claim a root and its loaded helpers together, before a request can
    /// replay their pending asks. Only an in-place retry can reuse a root, and
    /// only on its own queue. Returns whether that root was already held.
    pub(crate) fn reserve_conversation(
        &self,
        sender: &CodexSessionInboundSender,
        agent: Option<&Arc<CodexHookTools>>,
        registered: &[String],
        in_place: bool,
    ) -> Result<bool, CodexError> {
        let session = sender.session_id();
        let mut routing = self.lock_routing();
        let mut ids = HashSet::new();
        let occupied = || CodexError::Transport {
            detail: "The conversation is already attached.".to_owned(),
            cause: None,
        };
        let (root, helpers) = registered.split_first().ok_or_else(occupied)?;
        {
            let threads = self.lock_threads();
            if in_place {
                let queue = routing.sender(&session, Some(root));
                let same_lead = routing
                    .session(&session)
                    .is_some_and(|lead| lead.same_receiver(sender));
                if !helpers.is_empty() || (agent.is_none() && !same_lead) {
                    return Err(occupied());
                }
                if let Some(owner) = threads.session_for(root) {
                    let agent_root = routing.agents.get(root).map(|route| &route.root);
                    return (*owner == session
                        && queue.is_some_and(|held| held.same_receiver(sender))
                        && agent_root == agent.map(|_| root))
                    .then_some(true)
                    .ok_or_else(occupied);
                }
            } else if agent.is_none() && routing.session(&session).is_some() {
                return Err(occupied());
            }
            if registered.iter().any(|id| {
                !ids.insert(id)
                    || routing.dormant.contains(id)
                    || threads.session_for(id).is_some()
                    || routing.agents.contains_key(id)
            }) {
                return Err(occupied());
            }
        }
        routing.provisional.insert(root.clone(), root.clone());
        if let Some(hooks) = agent {
            self.register_agent_on(
                &mut routing,
                root.clone(),
                sender.clone(),
                Arc::clone(hooks),
            );
        } else {
            if !in_place {
                self.attach_session_on(&mut routing, sender.clone());
            }
            self.register_routed_thread(&mut routing, root.clone(), session);
        }
        for helper in helpers {
            self.route_helper(&mut routing, root, helper.clone(), session);
        }
        Ok(false)
    }

    /// Commit the new roots and any descendants registered by the reader meanwhile.
    pub(crate) fn commit_registration(&self, registered: &[String]) {
        self.lock_routing()
            .provisional
            .retain(|_, root| !registered.contains(root));
    }

    /// The old conversation can still report commands on this queue, and a recovery
    /// fork can retain helpers. Only the new root counts as an attached agent.
    pub(crate) fn move_agent_root(&self, previous: &str, next: &str) {
        let mut routing = self.lock_routing();
        let Some(replacement) = routing.agents.get(next).cloned() else {
            return;
        };
        for route in routing.agents.values_mut() {
            if route.root == previous && route.sender.same_receiver(&replacement.sender) {
                *route = Arc::clone(&replacement);
            }
        }
    }

    /// A delayed source release may already have yielded this id to another queue.
    pub(crate) fn registered_on(&self, sender: &CodexSessionInboundSender, thread: &str) -> bool {
        let routing = self.lock_routing();
        let session = sender.session_id();
        self.lock_threads().session_for(thread) == Some(&session)
            && routing
                .sender(&session, Some(thread))
                .is_some_and(|owner| owner.same_receiver(sender))
    }

    /// Undo only the registrations this adoption made. A fresh session or agent
    /// may already have taken over a thread.
    pub(crate) fn rollback_registration(
        &self,
        sender: &CodexSessionInboundSender,
        registered: &[String],
        detach_lead: bool,
    ) {
        let session = sender.session_id();
        {
            let mut routing = self.lock_routing();
            let mut threads = self.lock_threads();
            let mut owned = registered.to_vec();
            for (child, root) in &routing.provisional {
                if registered.contains(root) && !registered.contains(child) {
                    owned.push(child.clone());
                }
            }
            for thread in &owned {
                if threads.session_for(thread) == Some(&session)
                    && routing
                        .sender(&session, Some(thread))
                        .is_some_and(|held| held.same_receiver(sender))
                {
                    threads.release(thread);
                    routing.agents.remove(thread);
                    routing.provisional.remove(thread);
                }
            }
            if detach_lead {
                routing.detach(sender);
            }
        }
        self.last_conversation_closed();
    }

    /// Forgets one conversation, remembering the session it was bound to until it is registered
    /// again; a side question's copy's session is told, since the copy's turn now never ends.
    pub(crate) fn release_thread(&self, thread_id: &str, copy: Option<&Arc<CancellationToken>>) {
        let (ended_agent, side_question) = {
            let mut routing = self.lock_routing();
            let mut threads = self.lock_threads();
            if !threads.is_copy_owner(thread_id, copy) {
                return;
            }
            let side = threads.release(thread_id);
            if side.is_some() {
                routing.running_turns.end(Some(thread_id));
            }
            routing.provisional.remove(thread_id);
            (routing.agents.remove(thread_id).is_some(), side)
        };
        if ended_agent {
            self.last_conversation_closed();
        }
        if let Some(session_id) = side_question {
            let thread_id = thread_id.to_owned();
            // A session already let go holds no turn of the copy.
            let _is_taken = self
                .push_session_item(
                    &session_id,
                    CodexSessionInbound::SideQuestionReleased { thread_id },
                )
                .is_ok();
        }
    }

    /// Mark a moved conversation while its route still names the original queue.
    /// A delayed fork cannot claim another conversation or recreate a released route.
    pub(crate) fn hold_thread(
        &self,
        sender: &CodexSessionInboundSender,
        thread_id: &str,
        hold: impl FnOnce() -> u64,
    ) -> Option<u64> {
        let routing = self.lock_routing();
        let session = sender.session_id();
        if self.lock_threads().session_for(thread_id) != Some(&session)
            || !routing
                .sender(&session, Some(thread_id))?
                .same_receiver(sender)
        {
            return None;
        }
        let generation = hold();
        let _unheard = sender.push(CodexSessionInbound::HeldThread {
            thread_id: thread_id.to_owned(),
            is_held: true,
        });
        Some(generation)
    }

    /// End the exact hold and its route in frame order. The original queue
    /// continues to own its command rows after moving to a different service.
    pub(crate) fn release_held_thread(
        &self,
        thread_id: &str,
        take: impl FnOnce() -> Option<CodexSessionInboundSender>,
    ) {
        {
            let mut routing = self.lock_routing();
            let Some(sender) = take() else {
                return;
            };
            let _unheard = sender.push(CodexSessionInbound::HeldThread {
                thread_id: thread_id.to_owned(),
                is_held: false,
            });
            let mut threads = self.lock_threads();
            if threads.session_for(thread_id) != Some(&sender.session_id())
                || routing
                    .agents
                    .get(thread_id)
                    .is_some_and(|route| !route.sender.same_receiver(&sender))
            {
                return;
            }
            threads.release(thread_id);
            routing.agents.remove(thread_id);
        }
        self.last_conversation_closed();
    }
}
