//! The account's rate-limit readings one service keeps, each change taken on the connection's
//! reader in arrival order and counted, so a filing tells a newer reading from an older one, and a
//! queued failure retains its payer and reached type across any number of switches.
//! Complete reads keep Codex's own client's order: each is numbered as it is sent, its answer
//! dropped where a read sent after it was applied first; the pushes that arrive while it is out
//! are laid back over its answer, field by field per limit; and a hard-stop push or a switch drops
//! every read still out, since each left before it.

use std::collections::{BTreeMap, BTreeSet};
use std::mem;
use std::sync::Arc;

use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::service::command::catalog::CatalogCredential;
use crate::service::supervisor::CodexService;
use crate::transport::connection::CodexAnswerHook;
use crate::usage_limit_signal::{
    CodexRateLimitObservation, CodexUsageAtReceipt, is_codex_hard_stop,
    observe_codex_rate_limit_read, observe_codex_rate_limit_update,
};

/// One account's readings across reconnects, until the next account or credential takes over.
#[derive(Default)]
pub(super) struct CodexRateLimitReadings {
    observation: CodexRateLimitObservation,
    // A browser login can replace the credential without changing the account id.
    credential: Option<Arc<CatalogCredential>>,
    /// A browser login overlapped earlier turns on this process. A fresh read sent
    /// after they settle, or the process ending, restores trust in untagged pushes.
    pub(super) overlapping_login: Option<Arc<CatalogCredential>>,
    // Slots supplied by pushes since the last filing. Values live only in observation.
    supplied: BTreeSet<(String, bool)>,
    // Raised at each change, on the reader, so its order is the frames' order.
    arrival: u64,
    // Each complete read still out, by the number it was sent under, with the pushes merged since
    // it was sent. One unanswered goes once a later read is applied.
    reads_out: BTreeMap<u64, CodexRateLimitObservation>,
    // How many complete reads were sent.
    reads_sent: u64,
    // Only a surviving opted-in reply can authorize an automatic model change.
    applied: Option<u64>,
    // One receiver for all attached leads. Increment for a new payer or a usage failure.
    live: watch::Sender<u64>,
}

/// The readings as one filing takes them: the account they are read under, the readings, and
/// their place in the service's arrival order.
pub(crate) struct CodexRateLimitReading {
    /// The account the service ran on when the readings were taken.
    pub(crate) provider_account_id: Option<ProviderAccountId>,
    /// The login that supplied these readings, even if the service has since moved.
    pub(crate) credential: Option<Arc<CatalogCredential>>,
    /// The last complete request whose answer still owns the snapshot.
    pub(crate) applied: Option<u64>,
    /// The readings.
    pub(crate) observation: CodexRateLimitObservation,
    /// How many changes the service's readings had taken; a larger one is newer.
    pub(crate) arrival: u64,
}

impl CodexRateLimitReadings {
    // Only a confirmed hand identifies the payer of an unthreaded frame. A second
    // service can already use another workspace under the same local account.
    fn select_login(
        &mut self,
        service: &CodexService,
        fixed: Option<Arc<CatalogCredential>>,
    ) -> Option<String> {
        let account = service.provider_account_id();
        let (selected, workspace) = match account.as_ref() {
            Some(account) if service.uses_handed_login() => {
                match service.dependencies().switching.quota_login(account) {
                    Some((login, workspace)) => (Some(login), workspace),
                    None => (None, None),
                }
            }
            Some(_) => (fixed, None),
            None => (None, None),
        };
        let selected = selected.filter(|login| {
            account
                .as_ref()
                .is_some_and(|id| login.available(service, id))
        });
        let changed = match (&self.credential, &selected) {
            (Some(prior), Some(current)) => !Arc::ptr_eq(prior, current),
            (None, None) => false,
            _ => true,
        };
        if changed {
            self.clear();
            self.credential = selected;
        }
        workspace
    }

    /// Merges a pushed `account/rateLimits/updated` into the readings, and into what each read
    /// still out lays over its answer, or drops every such read where it is a hard stop; answers
    /// whether any slots should be compared with the shared account record.
    pub(super) fn merge_update(&mut self, service: &CodexService, update: &Value) -> bool {
        let fixed = service.catalog_credential();
        if !service.uses_handed_login()
            && service.home().provider_account_id().is_some()
            && fixed.as_ref().is_none_or(|login| {
                !login.ready(service)
                    || self
                        .overlapping_login
                        .as_ref()
                        .is_some_and(|prior| Arc::ptr_eq(prior, login))
            })
        {
            return false;
        }
        let workspace = self.select_login(service, fixed);
        if service.uses_handed_login()
            && (self.credential.is_none()
                || !crate::rate_limits::matches_workspace(update, workspace.as_deref()))
        {
            return false;
        }
        let frame = observe_codex_rate_limit_update(CodexRateLimitObservation::default(), update);
        if is_codex_hard_stop(update) {
            self.applied = None;
            self.reads_out.clear();
        } else {
            for pushed in self.reads_out.values_mut() {
                *pushed = observe_codex_rate_limit_update(mem::take(pushed), update);
            }
        }
        let merged = observe_codex_rate_limit_update(self.observation.clone(), update);
        if merged != self.observation {
            self.observation = merged;
            self.live.send_modify(|_| {});
        }
        // A different service may have retired a locally unchanged slot.
        let mut windows = frame.windows().peekable();
        self.arrival += 1;
        if windows.peek().is_none() {
            return false;
        }
        self.supplied
            .extend(windows.map(|(id, secondary, _)| (id.to_owned(), secondary)));
        true
    }

    // Numbers a complete read as it is sent and keeps it out.
    fn send_read(&mut self) -> u64 {
        self.reads_sent += 1;
        self.reads_out
            .insert(self.reads_sent, CodexRateLimitObservation::default());
        self.reads_sent
    }

    // Takes read `sent`'s answer, `None` where Codex answered with an error: the read's set with
    // every push since it was sent laid over it replaces the readings, and every read sent before
    // it is dropped; a read dropped already, by a hard stop or a later read applied first, changes
    // nothing.
    fn answer_read(&mut self, sent: u64, reply: Option<&Value>) {
        let Some(pushed) = self.reads_out.remove(&sent) else {
            return;
        };
        let Some(reply) = reply else {
            return;
        };
        self.reads_out = self.reads_out.split_off(&sent);
        let mut observation = observe_codex_rate_limit_read(reply);
        observation.lay_pushes_over(&pushed);
        // Pending pushes older than the answer's request have been superseded.
        self.supplied = pushed
            .windows()
            .map(|(id, secondary, _)| (id.to_owned(), secondary))
            .filter(|slot| self.supplied.contains(slot))
            .collect();
        self.applied = Some(sent);
        self.replace(observation);
    }

    fn replace(&mut self, observation: CodexRateLimitObservation) {
        self.observation = observation;
        self.arrival += 1;
    }

    /// Retain only the current payer's decision, while the connection still identifies the
    /// sign-in whose limit was read. Delivery can trail a switch or a new credential.
    pub(super) fn usage_at_receipt(
        &self,
        service: &CodexService,
    ) -> Option<Arc<CodexUsageAtReceipt>> {
        let limit = self.observation.reported_limit()?;
        let payer = service.provider_account_id()?;
        let login = self.credential.as_ref()?;
        login.available(service, &payer).then(|| {
            Arc::new(CodexUsageAtReceipt {
                payer,
                login: Arc::clone(login),
                limit,
            })
        })
    }

    fn clear(&mut self) {
        self.observation = CodexRateLimitObservation::default();
        self.credential = None;
        self.applied = None;
        self.supplied.clear();
        self.reads_out.clear();
        self.arrival += 1;
    }

    // Drop every outstanding read on the old login. Its queued frames hold their own evidence.
    fn restart(&mut self) {
        self.clear();
        self.live.send_modify(|serial| *serial += 1);
    }

    fn snapshot(
        &self,
        provider_account_id: Option<ProviderAccountId>,
        supplied: Option<BTreeSet<(String, bool)>>,
    ) -> CodexRateLimitReading {
        CodexRateLimitReading {
            provider_account_id,
            credential: self.credential.clone(),
            applied: self.applied,
            observation: match supplied {
                Some(slots) => self.observation.selected_windows(slots),
                None => self.observation.clone(),
            },
            arrival: self.arrival,
        }
    }
}

impl CodexService {
    /// The detached sign-in reserves this launch before the provider request. An old
    /// model request can still send a quota push on the primary connection afterwards.
    pub(crate) fn signing_in(&self, account: &ProviderAccountId) {
        let mut routing = self.lock_routing();
        self.dependencies.switching.admissions.signing_in(account);
        self.register_login();
        routing.rate_limits.clear();
        routing.rate_limits.overlapping_login = if routing.running_turns.signing_in() {
            self.catalog_credential()
        } else {
            None
        };
    }

    /// Start one cadence for this service, or wake its existing reader.
    pub(crate) fn watch_limits(&self, fresh_login: bool) -> Option<watch::Receiver<u64>> {
        let routing = self.lock_routing();
        let live = &routing.rate_limits.live;
        if live.receiver_count() == 0 {
            Some(live.subscribe())
        } else {
            live.send_modify(|serial| *serial += u64::from(fresh_login));
            None
        }
    }

    /// Retire the last lead's reader unless another lead arrived during the check.
    pub(crate) fn finish_limit_watch(
        &self,
        watch: watch::Receiver<u64>,
    ) -> Option<watch::Receiver<u64>> {
        let _routing = self.lock_routing();
        if watch.has_changed().unwrap_or(false) {
            return Some(watch);
        }
        drop(watch);
        None
    }

    /// Recompute cadence after a route change, or read immediately after a usage refusal.
    pub(crate) fn wake_limit_watch(&self, immediate: bool) {
        self.lock_routing()
            .rate_limits
            .live
            .send_modify(|serial| *serial += u64::from(immediate));
    }

    /// A full reply keeps its authority through sparse updates, until a stop or a newer read.
    pub(crate) fn live_limits(
        &self,
        ticket: u64,
        account: &ProviderAccountId,
    ) -> Option<CodexRateLimitObservation> {
        let routing = self.lock_routing();
        let readings = &routing.rate_limits;
        (readings.applied == Some(ticket)
            && self.provider_account_id().as_ref() == Some(account)
            && readings.credential.as_ref()?.available(self, account))
        .then(|| readings.observation.clone())
    }

    /// The original login's withdrawal token, only while this payer's ordinary usage merits
    /// a lower-credit offer. Never consult an account the service has already left.
    pub(crate) fn lower_credit_login(
        &self,
        account: &ProviderAccountId,
        selected_model: &str,
    ) -> Option<(Arc<CancellationToken>, Option<Sha256Hex>)> {
        let routing = self.lock_routing();
        let readings = &routing.rate_limits;
        let login = readings.credential.as_ref()?;
        (self.provider_account_id().as_ref() == Some(account)
            && login.available(self, account)
            && readings.observation.approaching_limit())
        .then(|| {
            (
                Arc::clone(&login.active),
                readings
                    .observation
                    .applicable_notice(selected_model)
                    .map(|notice| notice.occurrence.clone()),
            )
        })
    }

    /// The readings with the account they are read under and their arrival, taken together, so a
    /// switch landing between two reads never pairs one account with the other's readings.
    pub(crate) fn rate_limit_reading(&self) -> CodexRateLimitReading {
        let routing = self.lock_routing();
        routing
            .rate_limits
            .snapshot(self.provider_account_id(), None)
    }

    /// Drain only supplied push slots under the account filing lock. A read may use the
    /// entire observation only if its own answer still owns the snapshot.
    pub(crate) fn take_rate_limit_filing(
        &self,
        account: &ProviderAccountId,
        ticket: Option<u64>,
    ) -> Option<CodexRateLimitReading> {
        let mut routing = self.lock_routing();
        let readings = &mut routing.rate_limits;
        let payer = self.provider_account_id();
        if payer.as_ref() != Some(account)
            || ticket.is_some() && ticket != readings.applied
            || ticket.is_none() && readings.supplied.is_empty()
        {
            return None;
        }
        let supplied = mem::take(&mut readings.supplied);
        Some(readings.snapshot(payer, ticket.is_none().then_some(supplied)))
    }

    /// Numbers a complete `account/rateLimits/read` about to be sent and answers the hook it is
    /// sent with: at its answer's place among the service's frames the read's set, with every push
    /// since it was sent laid over it, replaces the readings, unless a hard stop or a read sent
    /// after it was taken first; a push after the answer is merged over it. An answer that cannot
    /// be read changes nothing.
    pub(crate) fn rate_limit_read_hook(&self, workspace: Option<String>) -> (u64, CodexAnswerHook) {
        let (sent, carried, after_overlap) = {
            let mut routing = self.lock_routing();
            let carried = routing
                .rate_limits
                .select_login(self, CatalogCredential::fixed(self));
            let after_overlap = !routing.running_turns.earlier_usage_pending()
                && routing
                    .rate_limits
                    .overlapping_login
                    .as_ref()
                    .zip(routing.rate_limits.credential.as_ref())
                    .is_some_and(|(prior, current)| Arc::ptr_eq(prior, current));
            (routing.rate_limits.send_read(), carried, after_overlap)
        };
        let routing = Arc::clone(&self.routing);
        (
            sent,
            Box::new(move |answer: Option<&RawValue>| {
                let reply =
                    answer.and_then(|reply| serde_json::from_str::<Value>(reply.get()).ok());
                let reply = reply.as_ref().filter(|value| {
                    crate::rate_limits::matches_workspace(value, workspace.as_deref())
                        && crate::rate_limits::matches_workspace(value, carried.as_deref())
                });
                let mut routing = lock(&routing);
                let limits = &mut routing.rate_limits;
                limits.answer_read(sent, reply);
                if after_overlap
                    && limits.applied == Some(sent)
                    && limits.observation.windows().next().is_some()
                {
                    limits.overlapping_login = None;
                }
            }),
        )
    }

    /// Change payer and clear the old readings together, in order with received frames.
    pub(crate) fn restart_rate_limits(&self, carry: impl FnOnce()) {
        let mut routing = self.lock_routing();
        routing.rate_limits.restart();
        carry();
    }

    /// Replaces the readings with `observation`, as a complete read's answer does.
    #[cfg(test)]
    pub(crate) fn store_rate_limit_read(&self, observation: CodexRateLimitObservation) {
        self.lock_routing().rate_limits.replace(observation);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::CodexRateLimitReadings;

    // A whole set of the `codex` limit whose five-hour window stands at `used`.
    fn whole_set(used: u32) -> Value {
        json!({"rateLimits": {
            "limitId": "codex",
            "primary": {"usedPercent": used, "windowDurationMins": 300},
        }})
    }

    // Fails when a switch keeps the reads sent on the account it left: Codex does not promise to
    // answer requests in the order they were sent, so one answered after the switch's login would
    // replace the new account's readings with the old one's, and its new arrival would be filed
    // under the new account.
    #[test]
    fn a_read_sent_before_a_switch_and_answered_after_it_changes_nothing() {
        let mut readings = CodexRateLimitReadings::default();

        let sent_before = readings.send_read();
        readings.restart();
        let after_the_switch = (readings.observation.clone(), readings.arrival);
        readings.answer_read(sent_before, Some(&whole_set(40)));

        assert_eq!(
            (readings.observation.clone(), readings.arrival),
            after_the_switch
        );
    }
}
