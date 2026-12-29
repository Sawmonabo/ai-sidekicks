//! The run engine as a driver reaches it: a turn opened and numbered, a step counted, a turn's end
//! that moves no run, its provider's or the daemon's own, a settled output speed, a turn the daemon
//! or its provider starts on a session itself, the turns a process left as it exited or its session
//! closed, a session's stored leg, and whether a run reached its token limit.

use std::error::Error;
use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::machine::settings::LastLeadModel;
use sidekicks_contracts::provider::account::methods::ProviderUsageAccount;
use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_contracts::provider::driver::output_speed::ProviderOutputSpeedState;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::controls::events::usage::{UsageModelSwitch, UsageNotice};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::integer::SafeInt;

use crate::run::start_request::DaemonTurnStartRequest;
use crate::run::state_entry::ProviderProcessExit;
use crate::run::turn_end::{ProviderTurnEnd, StartedTurn, TurnOutcome};
use crate::runtime_binding::store::RuntimeBinding;

#[cfg(any(test, feature = "test-support"))]
pub mod test_host;

/// A failure the run engine reports to a driver, kept whole.
pub type RunHostError = Box<dyn Error + Send + Sync>;

/// The exact loaded conversation for a provider-directed model decision.
#[derive(Clone)]
pub struct UsageLead {
    /// The lead's session.
    pub session_id: SessionId,
    /// Its current runtime.
    pub binding_id: RuntimeBindingId,
    /// The login on which the provider reported the allowance.
    pub account: ProviderUsageAccount,
    /// Match a lower-credit suggestion before looking up or applying its target.
    pub offer: Option<Sha256Hex>,
}

/// The latest provider notice and lead selection in one session snapshot.
pub struct UsageReading {
    /// The selection stored with this session.
    pub selected: LastLeadModel,
    /// A manual change can supersede the provider's decision even on the same model.
    pub lead_revision: i64,
    /// The previous notice, including any move that still needs reconciliation.
    pub notice: Option<UsageNotice>,
    /// The identity a later settlement must match.
    pub notice_revision: Option<i64>,
    /// The unanswered suggestion on this lead and login, when requested.
    pub offer: Option<LowerCreditModel>,
}

/// One conditional notice write. A confirmed model change travels in the same transaction.
pub enum UsageWrite {
    /// Keep the current model and settle this suggestion.
    Keep {
        /// Whether the person also requested app-wide dismissal.
        never_again: bool,
    },
    /// Publish the next state of a model switch or card.
    Notice {
        /// The selection revision used for this decision.
        lead_revision: i64,
        /// The notice revision used for this decision.
        notice_revision: Option<i64>,
        /// The intended or confirmed state.
        notice: Box<UsageNotice>,
        /// A confirmed settings update, when one occurred.
        switched: Option<(LastLeadModel, UsageModelSwitch)>,
    },
}

/// A provider's suggestion for an idle lead. Check the session and dismissals before looking up
/// the target, then check the binding, account, generation and model again before posting.
pub struct LowerCreditModelOffer {
    /// The lead's session.
    pub session_id: SessionId,
    /// The run whose turn ended.
    pub run_id: RunId,
    /// The conversation the turn ran on.
    pub binding_id: RuntimeBindingId,
    /// The payer whose ordinary usage approached a limit.
    pub provider_account_id: ProviderAccountId,
    /// The model in use when the turn ended.
    pub current_model: ProviderToken,
    /// The applicable higher-priority notice, if any.
    pub banner: Option<Sha256Hex>,
    /// Recheck the original provider, login and allowance after waiting to append the row.
    pub is_current: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Reads the eligible target on the same login, returning none if it is no longer applicable.
    pub lookup: BoxFuture<'static, Result<Option<LowerCreditModel>, RunHostError>>,
}

/// A higher-priority card wins until this session has settled the same occurrence.
/// A sparse update cannot retire a visible card or authorize an unfinished switch.
pub fn allows_lower_credit(
    prior: Option<&UsageNotice>,
    account: &ProviderUsageAccount,
    banner: Option<&Sha256Hex>,
) -> bool {
    let Some(prior) = prior.filter(|prior| &prior.account == account) else {
        return banner.is_none();
    };
    prior.card.is_none()
        && prior.route.is_none()
        && banner.is_none_or(|occurrence| occurrence == &prior.occurrence)
}

/// A visible model suggested by the provider for lower credit usage on the original login.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LowerCreditModel {
    /// The login the catalog and limits belong to.
    pub credential_generation: CredentialGeneration,
    /// The model to select if the person accepts.
    pub model_id: ProviderToken,
    /// The model's name in this catalog.
    pub display_name: ProviderToken,
    /// The model's own default reasoning effort.
    pub default_effort: ProviderToken,
}

/// The refusal of a daemon turn on a session whose turn is held for another of its runs.
#[derive(Debug, thiserror::Error)]
#[error("the session's turn is held for another of its runs")]
pub struct DaemonTurnHeld {
    /// The session whose turn is held.
    pub session_id: SessionId,
}

/// The last model response and remaining rounds of one capped agent turn. An assistant response
/// can arrive once per content block, all with the same provider message id.
pub struct AgentRounds {
    last_response: Option<String>,
    remaining: u64,
}

impl AgentRounds {
    /// Opens a numbered helper turn so its report and its terminal state end together.
    pub async fn open_helper(
        engine: &dyn RunHost,
        run_id: RunId,
        cap: Option<SafeInt<1>>,
    ) -> Option<SafeInt<1>> {
        cap?;
        match engine.start_turn(run_id, None, None, None).await {
            Ok(started) => started.map(|turn| turn.turn_number),
            Err(error) => {
                tracing::error!(%run_id, %error, "opening a capped helper turn failed");
                None
            }
        }
    }

    /// A fresh turn with the cap captured from the saved definition.
    pub fn new(cap: SafeInt<1>) -> Self {
        Self {
            last_response: None,
            remaining: cap.get(),
        }
    }

    /// Counts a response once. A provider with one usage reading per response supplies no id.
    pub fn count(&mut self, response_id: Option<&str>) {
        if response_id.is_some() && response_id == self.last_response.as_deref() {
            return;
        }
        self.last_response = response_id.map(str::to_owned);
        self.remaining = self.remaining.saturating_sub(1);
    }

    /// Whether this turn can now only report its work.
    pub fn is_at_cap(&self) -> bool {
        self.remaining == 0
    }
}

/// The instruction that lets the agent finish its answer after spending its last round.
pub const TURN_CAP_REASON: &str =
    "You have reached your turn limit. Report what you completed and what remains.";

/// What a driver asks of the run engine; the daemon's start registers the engine as it.
pub trait RunHost: Send + Sync {
    /// Opens and numbers `run_id`'s next turn, its steps counted against `step_bound`, recording
    /// `provider_turn_id`, the provider's own id of the turn where it reports one, and `opening`,
    /// the queue item whose message the turn was opened with: the daemon's own opening, or else
    /// the first of the person's messages the turn took as one command, which may be a steer
    /// kept past the turn before; `None` for a turn the provider or the daemon started without
    /// one, as a turn started with only the messages kept past the turn before is. A steer taken
    /// mid-turn never opens one. Answers `None` once the run ended. Fails as the turn's start is
    /// not written.
    fn start_turn(
        &self,
        run_id: RunId,
        provider_turn_id: Option<ProviderTurnId>,
        step_bound: Option<SafeInt<1>>,
        opening: Option<QueueItemId>,
    ) -> BoxFuture<'_, Result<Option<StartedTurn>, RunHostError>>;

    /// Counts one step of `run_id`'s open turn, stopping the run at its step limit. Fails as the
    /// limit's stop fails.
    fn count_step(&self, run_id: RunId) -> BoxFuture<'_, Result<(), RunHostError>>;

    /// Counts a capped agent's model response before a hook may admit its next tool.
    fn count_agent_round(&self, run_id: RunId, cap: SafeInt<1>, response_id: Option<&str>);

    /// A capped agent reports its work before the run rests interrupted.
    fn has_reached_turn_cap(&self, run_id: RunId) -> bool;

    /// Ends a turn whose end moves no run; answers whether the end was written. A limit's
    /// interrupt the end hands again and fails is logged, never failed.
    fn record_turn_end(
        &self,
        run_id: RunId,
        turn_end: ProviderTurnEnd,
    ) -> BoxFuture<'_, Result<bool, RunHostError>>;

    /// Ends turn `turn_number` of `run_id` as the daemon writes it with no provider frame, moving
    /// no run; answers whether the end was written, an end the turn already holds kept. Fails as
    /// the run's read or the end's write fails.
    fn record_daemon_turn_end(
        &self,
        run_id: RunId,
        turn_number: SafeInt<1>,
        outcome: TurnOutcome,
    ) -> BoxFuture<'_, Result<bool, RunHostError>>;

    /// Fill a missing execution effort on an exact, settled invocation. A newer
    /// version or a request that already reported effort wins. Fails on a store error.
    fn record_turn_effort(
        &self,
        run_id: RunId,
        version: i64,
        effort: ProviderToken,
    ) -> BoxFuture<'_, Result<(), RunHostError>>;

    /// Records the output speed `run_id`'s process settled at. Fails as its write fails.
    fn record_settled_output_speed(
        &self,
        session_id: SessionId,
        run_id: RunId,
        state: ProviderOutputSpeedState,
    ) -> BoxFuture<'_, Result<(), RunHostError>>;

    /// Read or conditionally change the current usage notice on this idle lead.
    /// An unavailable or superseded authority answers none. Storage failures propagate.
    fn usage_notice(
        &self,
        lead: UsageLead,
        change: Option<UsageWrite>,
    ) -> BoxFuture<'_, Result<Option<UsageReading>, RunHostError>>;

    /// Offers a lower-credit model once after a turn. Fails on a lookup or storage error.
    fn offer_lower_credit_model(
        &self,
        offer: LowerCreditModelOffer,
    ) -> BoxFuture<'_, Result<(), RunHostError>>;

    /// Starts a turn the daemon or its provider starts on a session itself, as the session's own
    /// run, and answers the run. Fails with a boxed [`DaemonTurnHeld`] while the session's turn is
    /// held for another of its runs: writing nothing when the hold refuses the run, and with the
    /// run written and ended `stopped` with `turnTaken` when its turn's start was refused because
    /// a newer lead run took the session's turn. Fails as the run's start or the driver's start of
    /// its turn otherwise fails.
    fn start_daemon_turn(
        &self,
        request: DaemonTurnStartRequest,
    ) -> BoxFuture<'_, Result<RunId, RunHostError>>;

    /// Ends `run_id`'s turn, and the helpers beneath it, on the exit of the process that ran it,
    /// `process_exit` naming the provider whose process it was; a helper's own run ends as one its
    /// lead's process ended.
    fn end_turn_on_process_exit(
        &self,
        run_id: RunId,
        process_exit: ProviderProcessExit,
    ) -> BoxFuture<'_, Result<(), RunHostError>>;

    /// Ends `run_id`'s turn, and the helpers beneath it, as the daemon closed its session.
    fn end_turn_on_close(&self, run_id: RunId) -> BoxFuture<'_, Result<(), RunHostError>>;

    /// Ends `run_id`, a live run its driver answered still running on a resume, as a resume that
    /// found its turn gone ends it: by its stops, else interrupted as the restart cut it. A driver
    /// calls it once its provider shows the turn it owed the run never started; a run that ended
    /// meanwhile is left as it is. Fails as the run's read or its end's write fails.
    fn end_run_on_turn_gone(&self, run_id: RunId) -> BoxFuture<'_, Result<(), RunHostError>>;

    /// The addressed agent's newest resumable conversation on this provider. Only a call
    /// without an independent agent reads the lead's conversation.
    /// Fails on a storage error.
    fn read_session_leg(
        &self,
        session_id: SessionId,
        provider: ProviderId,
        independent_agent: Option<AgentId>,
    ) -> BoxFuture<'_, Result<Option<RuntimeBinding>, RunHostError>>;

    /// Whether `run_id` reached its token limit, from the stop that reaches it until the run
    /// ends, past the hand of its interrupt, so its provider's next tool call can be denied.
    fn has_reached_token_limit(&self, run_id: RunId) -> bool;
}
