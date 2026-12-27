//! The lifetime of a page's flattened debuggers and its child network policy.

use std::collections::BTreeSet;
use std::sync::{Arc, Weak};

use serde_json::{Value, json, value::RawValue};
use sidekicks_std::mutex_lock::lock;

use super::{Attachment, Connection, Page, Result, Routing, Signals};
use crate::site_data::SignInOrigins;

impl Routing {
    /// Only committed top-level redirects are relevant after withdrawal.
    pub(super) fn page_event(
        &self,
        session: &str,
        method: &str,
        params: &RawValue,
    ) -> Result<Option<(Arc<Signals>, Value)>> {
        let (load, sign_in) = {
            let loads = lock(&self.loads);
            let Some(entry) = loads.get(session) else {
                return Ok(None);
            };
            let sign_in = if method == "Page.frameNavigated" {
                entry.sign_in.as_ref().and_then(Weak::upgrade)
            } else {
                None
            };
            (entry.load.upgrade(), sign_in)
        };
        if load.is_none() && sign_in.is_none() {
            return Ok(None);
        }
        let params: Value = serde_json::from_str(params.get())?;
        if let Some(sign_in) = sign_in {
            let frame = &params["frame"];
            if frame.get("parentId").is_none()
                && frame.get("unreachableUrl").is_none()
                && let Some(address) = frame["url"].as_str()
            {
                sign_in.observe(address);
            }
        }
        Ok(load.map(|load| (load, params)))
    }

    /// Bind the top-level session and each descendant to the page's active signals.
    pub(super) fn attach(&self, session: &str, load: &Arc<Signals>) {
        lock(&self.loads).insert(
            session.to_owned(),
            Attachment {
                load: Arc::downgrade(load),
                sign_in: None,
                awaiting_policy: false,
            },
        );
    }
}

/// Only the sign-in target and its redirect observer survive a failed close.
pub(crate) struct SignInTarget {
    /// The original browser, even when the active profile has changed.
    pub(crate) connection: Arc<Connection>,
    /// The original target for close and confirmation.
    pub(crate) target: String,
    session: String,
}

impl Drop for SignInTarget {
    fn drop(&mut self) {
        lock(&self.connection.routing.loads).remove(&self.session);
    }
}

impl Page {
    /// Watch only this top-level debugger, never attached frames or workers.
    pub(crate) fn observe_sign_in(&self, origins: &Arc<SignInOrigins>) -> Result<()> {
        let mut loads = lock(&self.connection.routing.loads);
        let entry = loads
            .get_mut(&self.session)
            .ok_or(crate::pages::Refusal::NoPage)?;
        entry.sign_in = Some(Arc::downgrade(origins));
        Ok(())
    }

    /// Revoke access before picker cleanup or target close can suspend.
    pub(crate) fn retire_sign_in(&self) -> SignInTarget {
        if let Some(entry) = lock(&self.connection.routing.loads).get_mut(&self.session) {
            entry.load = Weak::new();
        }
        self.end_access();
        SignInTarget {
            connection: Arc::clone(&self.connection),
            target: self.target.clone(),
            session: self.session.clone(),
        }
    }

    /// Stop subscriptions, file access and event routing on withdrawal or ordinary drop.
    pub(super) fn end_access(&self) {
        self.load.events.cast.end();
        self.input_owner().files.closed();
        let owner = Arc::downgrade(&self.load);
        lock(&self.connection.routing.loads).retain(|_, entry| !entry.load.ptr_eq(&owner));
    }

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
