//! A read no session names on an account's own home, so that a read alone leaves no Codex process
//! running: it runs on the account's lasting service while that serves, which it never stops, and
//! otherwise on a read's transient service on the home.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;

use crate::service::home::CodexServiceHome;
use crate::service::registry::CodexServiceRegistry;
use crate::service::registry::transient::TRANSIENT_HOLDS;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;

impl CodexServiceRegistry {
    /// Runs `read`, which no session names, on a started service on `provider_account_id`'s home:
    /// the account's lasting service while it serves; else a read's transient service on the home,
    /// started once the read holds the home and stopped once the read settled and the service is
    /// free, so `read` sends nothing to the service once it has answered. The home is resolved
    /// again once the read holds it, so a read never starts a service in a home the account has
    /// left, and never stops the account's lasting service. Fails as the home's resolve fails, a
    /// removed account's among them, as the service's start fails, once the daemon is shutting
    /// down where it would take a transient service, and as `read` fails.
    pub(crate) async fn read_on_account_home<Answer, Failure, Reading>(
        &self,
        provider_account_id: &ProviderAccountId,
        read: impl FnOnce(Arc<CodexService>) -> Reading,
    ) -> Result<Answer, Failure>
    where
        Reading: Future<Output = Result<Answer, Failure>>,
        Failure: From<CodexError>,
    {
        let mut codex_home = self.resolve_home(provider_account_id).await?.codex_home;
        loop {
            if let Some(service) = self.serving_service_on(&codex_home) {
                return self.read_on_lasting(service, read).await;
            }
            let hold = TRANSIENT_HOLDS.acquire(codex_home.clone()).await;
            // The account may have been removed or signed in another way while the read waited.
            let home = self.resolve_home(provider_account_id).await?;
            if home.codex_home != codex_home {
                codex_home = home.codex_home;
                continue;
            }
            // A session may have started the lasting service while the read waited for the home.
            if let Some(service) = self.serving_service_on(&codex_home) {
                drop(hold);
                return self.read_on_lasting(service, read).await;
            }
            return self.read_on_transient(hold, home.kind, read).await;
        }
    }

    // The home of `provider_account_id`'s account now. Fails as the home's resolve fails.
    async fn resolve_home(
        &self,
        provider_account_id: &ProviderAccountId,
    ) -> Result<CodexServiceHome, CodexError> {
        self.homes
            .codex_home_for(provider_account_id)
            .await
            .map_err(CodexError::Driver)
    }

    // The service of the daemon's on `codex_home`, a replaced one still draining among them, that
    // serves.
    fn serving_service_on(&self, codex_home: &Path) -> Option<Arc<CodexService>> {
        self.service_on(codex_home)
            .filter(|service| service.is_serving())
    }

    // Runs `read` on `service`, the account's lasting one, which the read leaves running. A service
    // that serves may still be starting or coming back, which the start waits for. Fails as the
    // start fails and as `read` fails.
    async fn read_on_lasting<Answer, Failure, Reading>(
        &self,
        service: Arc<CodexService>,
        read: impl FnOnce(Arc<CodexService>) -> Reading,
    ) -> Result<Answer, Failure>
    where
        Reading: Future<Output = Result<Answer, Failure>>,
        Failure: From<CodexError>,
    {
        service
            .ensure_started(self.dependencies.startup_timeout)
            .await?;
        read(service).await
    }
}
