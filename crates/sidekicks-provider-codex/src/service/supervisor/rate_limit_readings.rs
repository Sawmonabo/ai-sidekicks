//! The account's rate-limit readings one service keeps, each change taken on the connection's
//! reader in arrival order and counted, so a filing tells a newer reading from an older one, and a
//! switch keeps the last readings of the account it left for the frames that arrived before it.
//! Complete reads keep Codex's own client's order: each is numbered as it is sent, its answer
//! dropped where a read sent after it was applied first; the pushes that arrive while it is out
//! are laid back over its answer, field by field per limit; and a hard-stop push or a switch drops
//! every read still out, since each left before it.

use std::collections::BTreeMap;
use std::mem;
use std::sync::Arc;

use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

use crate::service::command::catalog::CatalogCredential;
use crate::service::supervisor::CodexService;
use crate::transport::connection::CodexAnswerHook;
use crate::usage_limit_signal::{
    CodexRateLimitObservation, is_codex_hard_stop, observe_codex_rate_limit_read,
    observe_codex_rate_limit_update,
};

/// The readings a service holds: the newest, how many changes they took, and the last readings of
/// the account a switch left. The account outlives a connection, so a reconnect keeps them.
#[derive(Default)]
pub(super) struct CodexRateLimitReadings {
    observation: CodexRateLimitObservation,
    // A browser login can replace the credential without changing the account id.
    credential: Option<Arc<CatalogCredential>>,
    // Raised at each change, on the reader, so its order is the frames' order.
    arrival: u64,
    // The account a switch left and its readings as the switch found them; one switch's worth.
    left: Option<(ProviderAccountId, CodexRateLimitObservation)>,
    // Each complete read still out, by the number it was sent under, with the pushes merged since
    // it was sent. One unanswered goes once a later read is applied.
    reads_out: BTreeMap<u64, CodexRateLimitObservation>,
    // How many complete reads were sent.
    reads_sent: u64,
}

/// The readings as one filing takes them: the account they are read under, the readings, and
/// their place in the service's arrival order.
pub(crate) struct CodexRateLimitReading {
    /// The account the service ran on when the readings were taken.
    pub(crate) provider_account_id: Option<ProviderAccountId>,
    /// The readings.
    pub(crate) observation: CodexRateLimitObservation,
    /// How many changes the service's readings had taken; a larger one is newer.
    pub(crate) arrival: u64,
}

impl CodexRateLimitReadings {
    fn select_login(&mut self, service: &CodexService) {
        let Some(account) = service.provider_account_id() else {
            return;
        };
        if self
            .credential
            .as_ref()
            .is_some_and(|login| login.available(service, &account))
        {
            return;
        }
        let selected = CatalogCredential::for_account(service, &account)
            .filter(|login| login.available(service, &account));
        if self.credential.is_some() || selected.is_some() {
            self.reads_out.clear();
            self.observation = CodexRateLimitObservation::default();
            self.credential = selected;
        }
    }

    /// Merges a pushed `account/rateLimits/updated` into the readings, and into what each read
    /// still out lays over its answer, or drops every such read where it is a hard stop; answers
    /// whether the readings changed.
    pub(super) fn merge_update(&mut self, service: &CodexService, update: &Value) -> bool {
        self.select_login(service);
        if is_codex_hard_stop(update) {
            self.reads_out.clear();
        } else {
            for pushed in self.reads_out.values_mut() {
                *pushed = observe_codex_rate_limit_update(mem::take(pushed), update);
            }
        }
        let merged = observe_codex_rate_limit_update(self.observation.clone(), update);
        if merged == self.observation {
            return false;
        }
        self.observation = merged;
        self.arrival += 1;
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
        self.replace(observation);
    }

    fn replace(&mut self, observation: CodexRateLimitObservation) {
        self.observation = observation;
        self.arrival += 1;
    }

    // Starts afresh as a switch lands, keeping `left`'s last readings and dropping every read
    // still out: each was sent on the account left, so its answer never lands on the new one's.
    fn restart(&mut self, left: Option<ProviderAccountId>) {
        let observation = mem::take(&mut self.observation);
        self.credential = None;
        self.left = left.map(|left| (left, observation));
        self.reads_out.clear();
        self.arrival += 1;
    }
}

impl CodexService {
    /// The original login's withdrawal token, only while this payer's ordinary usage merits
    /// a lower-credit offer. Never consult an account the service has already left.
    pub(crate) fn lower_credit_login(
        &self,
        account: &ProviderAccountId,
        selected_model: &str,
    ) -> Option<Arc<CancellationToken>> {
        let routing = self.lock_routing();
        let readings = &routing.rate_limits;
        let login = readings.credential.as_ref()?;
        (self.provider_account_id().as_ref() == Some(account)
            && login.available(self, account)
            && readings.observation.approaching_limit(selected_model))
        .then(|| Arc::clone(&login.active))
    }

    /// The readings with the account they are read under and their arrival, taken together, so a
    /// switch landing between two reads never pairs one account with the other's readings.
    pub(crate) fn rate_limit_reading(&self) -> CodexRateLimitReading {
        let routing = self.lock_routing();
        CodexRateLimitReading {
            provider_account_id: self.provider_account_id(),
            observation: routing.rate_limits.observation.clone(),
            arrival: routing.rate_limits.arrival,
        }
    }

    /// The readings a frame of a conversation on `provider_account_id`'s account reads: the ones
    /// the last switch left while it left that account, since a frame queued before the switch
    /// landed belongs to it. After a second switch the older frame has no matching readings.
    pub(crate) fn rate_limit_observation_of(
        &self,
        provider_account_id: &ProviderAccountId,
    ) -> CodexRateLimitObservation {
        let routing = self.lock_routing();
        let readings = &routing.rate_limits;
        match &readings.left {
            Some((left, observation)) if left == provider_account_id => observation.clone(),
            Some(_) if self.provider_account_id().as_ref() != Some(provider_account_id) => {
                CodexRateLimitObservation::default()
            }
            Some(_) | None => readings.observation.clone(),
        }
    }

    /// Numbers a complete `account/rateLimits/read` about to be sent and answers the hook it is
    /// sent with: at its answer's place among the service's frames the read's set, with every push
    /// since it was sent laid over it, replaces the readings, unless a hard stop or a read sent
    /// after it was taken first; a push after the answer is merged over it. An answer that cannot
    /// be read changes nothing.
    pub(crate) fn rate_limit_read_hook(&self, workspace: Option<String>) -> CodexAnswerHook {
        let sent = {
            let mut routing = self.lock_routing();
            routing.rate_limits.select_login(self);
            routing.rate_limits.send_read()
        };
        let routing = Arc::clone(&self.routing);
        Box::new(move |answer: Option<&RawValue>| {
            let reply = answer.and_then(|reply| serde_json::from_str::<Value>(reply.get()).ok());
            let reply = reply
                .as_ref()
                .filter(|value| crate::rate_limits::matches_workspace(value, workspace.as_deref()));
            lock(&routing).rate_limits.answer_read(sent, reply);
        })
    }

    /// Starts the readings afresh as a switch lands, keeping the account left with its last
    /// readings and dropping every read sent on it, and runs `carry`, which moves the service onto
    /// its new account, under the same hold, so no reading is ever taken with one account and the
    /// other's readings.
    pub(crate) fn restart_rate_limits(&self, carry: impl FnOnce()) {
        let mut routing = self.lock_routing();
        routing.rate_limits.restart(self.provider_account_id());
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
    use sidekicks_contracts::provider::account::record::ProviderAccountId;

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
        let left = ProviderAccountId::new("account-left".to_owned()).expect("an account id");

        let sent_before = readings.send_read();
        readings.restart(Some(left));
        let after_the_switch = (readings.observation.clone(), readings.arrival);
        readings.answer_read(sent_before, Some(&whole_set(40)));

        assert_eq!(
            (readings.observation.clone(), readings.arrival),
            after_the_switch
        );
    }
}
