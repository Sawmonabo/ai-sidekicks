//! Only the current page's flattened debuggers participate in its policy.
//! A setup that fails after attachment stays paused until repair or detachment.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::json;
use sidekicks_std::mutex_lock::lock;

use super::{Attachment, Connection, Page, Result, Routing, Signals};

impl Routing {
    pub(super) fn attach(&self, session: &str, load: &Arc<Signals>) {
        lock(&self.loads).insert(
            session.to_owned(),
            Attachment {
                load: Arc::downgrade(load),
                awaiting_policy: false,
            },
        );
    }
}

impl Page {
    /// Include workers and new child frames before they report any document.
    pub(crate) fn sessions(&self) -> BTreeSet<String> {
        let owner = Arc::downgrade(&self.load);
        lock(&self.connection.routing.loads)
            .iter()
            .filter(|(_, entry)| entry.load.ptr_eq(&owner))
            .map(|(session, _)| session.clone())
            .chain(std::iter::once(self.session.clone()))
            .collect()
    }
}

impl Connection {
    /// Mark a prepared child while holding the policy lock. A concurrent repair
    /// must never resume a child still installing its scripts.
    pub(crate) fn mark_waiting_for_policy(&self, session: &str) -> Result<()> {
        let mut loads = lock(&self.routing.loads);
        let entry = loads.get_mut(session).ok_or("The child debugger closed.")?;
        entry.awaiting_policy = true;
        Ok(())
    }

    /// Release an initialized child. Leave the marker in place on a lost reply.
    pub(crate) async fn resume_child(&self, session: &str) -> Result<()> {
        let waiting = lock(&self.routing.loads)
            .get(session)
            .is_some_and(|entry| entry.awaiting_policy);
        if waiting {
            self.call(Some(session), "Runtime.runIfWaitingForDebugger", json!({}))
                .await?;
            if let Some(entry) = lock(&self.routing.loads).get_mut(session) {
                entry.awaiting_policy = false;
            }
        }
        Ok(())
    }
}
