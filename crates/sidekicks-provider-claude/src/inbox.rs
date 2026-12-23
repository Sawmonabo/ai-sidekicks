//! Each session's inbox, which the Claude Code driver binds for the session's whole life under the
//! name Claude Code answers: where it lives, the listener that holds it across a sleep, the
//! forwarder that passes each connection's frames to the live process, the writer of a message
//! the daemon delivers into a session, the words a wait held on that delivery's answer reads, and
//! the reader of the receipts and replies Claude Code writes back to the daemon's own inbox.

use std::sync::Arc;

use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::port::session_inbox_address::{
    SessionInboxAddresser, SessionInboxHost, SessionInboxProvider,
};

use crate::lifecycle::ClaudeDriver;

pub(crate) mod address;
mod binding;
pub(super) mod deliver;
pub(super) mod distribution;
pub(super) mod forward;
pub(super) mod guest;
pub(super) mod held_wait;
pub(super) mod listener;
pub(super) mod receipts;

impl SessionInboxProvider for ClaudeDriver {
    fn session_inbox_addresser(&self) -> Option<Arc<dyn SessionInboxAddresser>> {
        Some(Arc::clone(&self.inbox_addresser) as _)
    }

    fn session_inbox_host(&self) -> Result<Option<Arc<dyn SessionInboxHost>>, DriverError> {
        let services = &self.parts()?.establishment.task_services;
        self.inbox_addresser.follow(&services.inboxes);
        Ok(Some(Arc::clone(&services.inboxes) as _))
    }
}
