//! Share one live allowance read among the leads on a service. A short-lived account
//! query and a standalone agent never promise to perform a provider-directed move.

use std::collections::HashSet;
use std::sync::Arc;

use sidekicks_contracts::provider::account::methods::ProviderUsageAccount;
use sidekicks_contracts::provider::account::record::ProviderAuthMode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until, timeout_at};

use super::{CodexRateLimitFiling, rate_limit_params, uses_openai_quota};
use crate::auth_status::{
    CODEX_ACCOUNT_READ_TIMEOUT, CodexAccountReading, read_codex_account_state, read_codex_auth_mode,
};
use crate::lifecycle::CodexDriverParts;
use crate::service::command::catalog::CatalogLogin;
use crate::service::supervisor::CodexService;
use crate::session::lifecycle_call::CodexLifecycleCall;
use crate::session::state::CodexSessionRecord;
use crate::transport::connection::{CODEX_REQUEST_TIMEOUT, CodexAppServerConnection};
use crate::usage_limit_signal::CodexRateLimitObservation;

struct Lead {
    session: SessionId,
    thread: String,
    model: String,
}

/// The receipt under which an idle lead may apply a notice. A later read, change of payer
/// or closed connection withdraws the receipt even if actor delivery takes some time.
pub(crate) struct LiveUsage {
    pub(super) account: ProviderUsageAccount,
    pub(super) catalog: CatalogLogin,
    pub(super) connection: Arc<CodexAppServerConnection>,
    // Only an explicit response to an earlier suggestion can proceed without
    // the automatic switch ticket. It rechecks its own allowance at the send.
    ticket: Option<u64>,
}

impl LiveUsage {
    pub(super) fn current(
        &self,
        service: &CodexService,
        thread: &str,
    ) -> Option<CodexRateLimitObservation> {
        if !uses_openai_quota(service, thread)
            || !service.serves_account_on(&self.account.account_id, &self.connection)
            || self.catalog.verify(service).is_err()
        {
            return None;
        }
        match self.ticket {
            Some(ticket) => service.live_limits(ticket, &self.account.account_id),
            None => Some(service.rate_limit_reading().observation),
        }
    }

    /// Capture the service login for a whole read or an explicit offer response.
    pub(super) async fn capture(
        service: &CodexService,
        deadline: Instant,
    ) -> Result<Option<Self>, DriverError> {
        let Some(account_id) = service.provider_account_id() else {
            return Ok(None);
        };
        if service.account_timeline().uses_plan(&account_id) == Some(false) {
            return Ok(None);
        }
        let connection = service.connection()?;
        let catalog = CatalogLogin::capture(service, &connection)?;
        let credential_generation = timeout_at(
            deadline,
            catalog.verified_generation(service, &account_id, None),
        )
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))??;
        Ok(Some(Self {
            account: ProviderUsageAccount {
                account_id,
                credential_generation,
            },
            catalog,
            connection,
            ticket: None,
        }))
    }

    async fn read(
        parts: &CodexDriverParts,
        service: &CodexService,
        thread: &str,
    ) -> Result<Option<Arc<Self>>, DriverError> {
        let deadline = Instant::now() + CODEX_REQUEST_TIMEOUT;
        let Some(mut selected) = Self::capture(service, deadline).await? else {
            return Ok(None);
        };
        let account_id = &selected.account.account_id;
        let plan = service.account_timeline().uses_plan(account_id);
        let ticket = selected.catalog.read_selected(service, &selected.connection, deadline, async |requests| {
            // A handed login identifies its own kind. On a pinned home ask Codex before
            // opting in. The thread can use OpenAI even with a different default provider.
            if plan.is_none() {
                let (account, requires) = read_codex_account_state(requests, CODEX_ACCOUNT_READ_TIMEOUT).await?;
                let verified = if matches!(&account, CodexAccountReading::SignedIn {kind, ..} if read_codex_auth_mode(kind) == ProviderAuthMode::ApiKey) {
                    false
                } else if requires == Some(false) {
                    // The default can be Bedrock while the loaded thread still uses OpenAI.
                    parts.ports.provider_accounts.require_port()
                        .map_err(|error| DriverError::Internal(Box::new(error)))?
                        .read_observed_auth_mode(account_id.clone()).await.map_err(DriverError::Internal)?
                        == Some(ProviderAuthMode::OauthSubscription)
                } else {
                    matches!(account, CodexAccountReading::SignedIn { kind, .. } if read_codex_auth_mode(&kind) == ProviderAuthMode::OauthSubscription)
                };
                if !verified {
                    return Ok(None);
                }
            }
            if !uses_openai_quota(service, thread) {
                return Ok(None);
            }
            let mut params = rate_limit_params(Some(thread.to_owned()));
            params.supports_luna_reserve = Some(true);
            let sent = parts.rate_limits.supplementary(service, async || {
                let (sent, _) = CodexRateLimitFiling::send(service, requests, None, params).await?;
                Ok(sent)
            }).await?;
            Ok(Some(sent))
        }).await?;
        let Some(ticket) = ticket else {
            return Ok(None);
        };
        parts.rate_limits.file(service, Some(ticket)).await;
        selected.ticket = Some(ticket);
        Ok(Some(Arc::new(selected)))
    }
}

impl CodexDriverParts {
    /// Call on publication of a lead or login. Replacing the last view wakes the same reader
    /// that owns its deadline, so an old timer cannot start a second read.
    pub(crate) fn watch_limits(self: &Arc<Self>, record: &CodexSessionRecord, fresh_login: bool) {
        if self.independent_agent.is_some() || record.thread_settings.agent.is_some() {
            return;
        }
        if let Some(watch) = record.service.watch_limits(fresh_login) {
            let service = Arc::clone(&record.service);
            let parts = Arc::clone(self);
            self.tasks.spawn(async move {
                parts.follow_limits(service, watch).await;
            });
        }
    }

    async fn follow_limits(&self, service: Arc<CodexService>, mut watch: watch::Receiver<u64>) {
        let mut last: Option<(u64, Instant)> = None;
        // Busy leads can use this same authenticated reply when they become idle.
        // A newer ticket, login or dial invalidates it before the actor can act.
        let mut pending: Option<Arc<LiveUsage>> = None;
        let mut waiting = HashSet::new();
        loop {
            service.when_back().await;
            let serial = *watch.borrow_and_update();
            let mut loaded = false;
            let mut leads: Vec<_> = service
                .attached_sessions()
                .into_iter()
                .filter_map(|inbound| {
                    let session = inbound.session_id();
                    let view = self.views.conversation(session)?;
                    if !Arc::ptr_eq(&view.service, &service) {
                        return None;
                    }
                    loaded = true;
                    if !service.serves_account(&view.provider_account_id)
                        || !uses_openai_quota(&service, &view.thread_id)
                    {
                        return None;
                    }
                    Some(Lead {
                        session,
                        thread: view.thread_id,
                        model: view.model,
                    })
                })
                .collect();
            if self.tasks.is_closed() || service.is_shut_down() {
                break;
            }
            let Some(first) = leads.first() else {
                if loaded {
                    tokio::select! {
                        () = service.when_shut_down() => break,
                        _ = watch.changed() => continue,
                    }
                }
                let Some(next) = service.finish_limit_watch(watch) else {
                    break;
                };
                watch = next;
                continue;
            };
            let models: HashSet<_> = leads.iter().map(|lead| lead.model.as_str()).collect();
            let interval = service
                .rate_limit_reading()
                .observation
                .refresh_interval(&models);
            let read = if let Some((previous, at)) = last
                && previous == serial
                && Instant::now() < at + interval
            {
                leads.retain(|lead| {
                    waiting.contains(&lead.session)
                        && self.views.open_turn_ids(lead.session).is_empty()
                });
                let Some(read) = pending.as_ref().filter(|_| !leads.is_empty()) else {
                    tokio::select! {
                        () = service.when_shut_down() => break,
                        () = sleep_until(at + interval) => continue,
                        _ = watch.changed() => continue,
                    }
                };
                Arc::clone(read)
            } else {
                waiting.clear();
                pending = None;
                last = Some((serial, Instant::now()));
                match LiveUsage::read(self, &service, &first.thread).await {
                    Ok(None) => {
                        // Non-subscription and unverified logins wait for a new admission.
                        tokio::select! {
                            () = service.when_shut_down() => break,
                            _ = watch.changed() => continue,
                        }
                    }
                    Ok(Some(read)) => read,
                    Err(error) => {
                        tracing::debug!(
                            error = &error as &(dyn std::error::Error + 'static),
                            "could not read live Codex usage"
                        );
                        continue;
                    }
                }
            };
            if leads
                .first()
                .and_then(|lead| read.current(&service, &lead.thread))
                .is_none()
            {
                waiting.clear();
                continue;
            }
            for lead in leads {
                if !self.views.open_turn_ids(lead.session).is_empty() {
                    waiting.insert(lead.session);
                    pending = Some(Arc::clone(&read));
                    continue;
                }
                waiting.remove(&lead.session);
                let outcome = self
                    .change_before_turn(lead.session, |admission, reply| {
                        CodexLifecycleCall::ApplyUsage {
                            admission,
                            reply,
                            read: Arc::clone(&read),
                            thread: lead.thread.clone(),
                        }
                    })
                    .await;
                if let Err(error) = outcome {
                    tracing::debug!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "could not apply a Codex usage notice"
                    );
                }
            }
        }
    }
}
