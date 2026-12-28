//! Connect live chat failures to the queue without replaying history on startup.

use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_contracts::provider::driver::usage_limit::ProviderUsageLimitSignal;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_queue::service::RunQueue;
use sidekicks_queue::service::quota::{QuotaFailure, QuotaPolicy};

use super::MethodInputsStart;
use crate::daemon::machine_settings::file::MachineSettingsFile;
use crate::daemon::process::provider_accounts::ProviderAccountPlane;
use crate::orchestration::account_switch::AccountSwitch;

/// Capture the live settings and session signals before the services take their inputs.
pub(super) fn listener(
    start: &MethodInputsStart<'_>,
) -> impl FnOnce(&mut ProviderAccountPlane, &Arc<RunQueue>) + use<> {
    let settings = Arc::clone(&start.settings);
    let changes = start.live_settings.clone();
    let stop = start.work_stop.clone();
    let followers = Arc::downgrade(&start.database.followers);
    move |accounts, queue| {
        let queue = Arc::downgrade(queue);
        let switch = Arc::clone(&accounts.methods.account_switch);
        let capacity = accounts.observation.quota_changed.clone();
        // Only failed turns. A usage limit on an interrupted turn parks a workflow step.
        accounts.observation.quota_failed =
            Some(Arc::new(move |session, turn, signal, at, sequence| {
                let epoch = settings.latest_auto_continue_epoch();
                if stop.is_cancelled()
                    || !changes
                        .borrow()
                        .account_switching
                        .iter()
                        .any(|p| p.auto_continue)
                {
                    return;
                }
                let (Some(queue), Some(followers)) = (queue.upgrade(), followers.upgrade()) else {
                    return;
                };
                queue.wait_for_quota(QuotaFailure {
                    session,
                    turn,
                    sequence,
                    policy: Arc::new(Policy {
                        settings: Arc::clone(&settings),
                        switch: Arc::clone(&switch),
                        epoch,
                        signal,
                        at,
                    }),
                    capacity: capacity.subscribe(),
                    settings: changes.clone(),
                    activity: followers.change_count(&session),
                    cancel: stop.child_token(),
                });
            }));
    }
}

struct Policy {
    settings: Arc<MachineSettingsFile>,
    switch: Arc<AccountSwitch>,
    epoch: u64,
    signal: ProviderUsageLimitSignal,
    at: WireInstant,
}

impl QuotaPolicy for Policy {
    fn signal(&self) -> &ProviderUsageLimitSignal {
        &self.signal
    }

    fn enabled(&self, provider: &ProviderId) -> bool {
        self.settings
            .auto_continue_epoch(provider)
            .is_some_and(|epoch| epoch <= self.epoch)
    }

    fn ready<'a>(
        &'a self,
        model: &'a str,
    ) -> BoxFuture<'a, Option<(ProviderAccountId, CredentialGeneration)>> {
        Box::pin(self.switch.ready_account(&self.signal, model, &self.at))
    }
}
