//! A replacement must belong to the registry from its first login through
//! promotion. Cancellation, shutdown and withdrawal can each take it over,
//! but only one owner can remove it from the pending set.

use std::sync::Arc;

use super::retire::{report_retirement, retire_service};
use super::{CodexServiceRegistry, RegisteredServices};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;

/// The second service before taking the original's place.
pub(super) struct PendingReplacement<'registry> {
    registry: &'registry CodexServiceRegistry,
    service: Arc<CodexService>,
    beside: bool,
}

impl<'registry> PendingReplacement<'registry> {
    /// Makes the service visible to account and shutdown operations before
    /// launch. Fails if withdrawal or a different replacement won the home.
    pub(super) fn begin(
        registry: &'registry CodexServiceRegistry,
        original: &CodexService,
        service: &Arc<CodexService>,
        beside: bool,
    ) -> Result<Self, CodexError> {
        let mut services = registry.lock();
        let home = &service.home().codex_home;
        services.check_admission(original.provider_account_id().as_ref(), home)?;
        if !services.may_replace(original, beside)
            || services
                .replacing
                .values()
                .any(|other| other.home().codex_home == *home)
        {
            return Err(CodexError::Transport {
                detail: "The Codex folder's service changed during replacement.".to_owned(),
                cause: None,
            });
        }
        services.replacing.insert(service.id(), Arc::clone(service));
        Ok(Self {
            registry,
            service: Arc::clone(service),
            beside,
        })
    }
}

impl Drop for PendingReplacement<'_> {
    fn drop(&mut self) {
        let service = {
            let mut services = self.registry.lock();
            // A successful swap, shutdown or withdrawal already took ownership.
            if !services.replacing.contains_key(&self.service.id()) {
                return;
            }
            // Keep an unpublished second socket visible to daemon restart until
            // the stop is confirmed. A fixed socket can already have terminal clients.
            if !self.beside {
                services.replacing.remove(&self.service.id());
                services.replaced.push(Arc::clone(&self.service));
            }
            Arc::clone(&self.service)
        };
        if self.beside {
            let services = Arc::clone(&self.registry.services);
            self.registry.dependencies.tasks.spawn(async move {
                report_retirement(retire_service(&services, &service).await);
            });
        } else {
            // The home's fixed socket may already have accepted terminal clients.
            drop(self.registry.retire_once_free(service));
        }
    }
}

impl RegisteredServices {
    /// The original must still own the home, or have retired on a fixed socket.
    pub(super) fn may_replace(&self, original: &CodexService, beside: bool) -> bool {
        !self.is_shutting_down
            && match self.by_home.get(&original.home().codex_home) {
                Some(current) => beside && current.id() == original.id(),
                None => !beside,
            }
    }
}
