//! The approval pipeline's intake of provider permission asks, and the way back of each answer.
//!
//! - Each ask passes the permission check, which answers it itself where the daemon has an answer
//!   and else raises its card. A daemon answer goes straight back to its provider with no record,
//!   and an allow among them marks the session's working folder stale, as an approved card does.
//! - An ask the check could not decide is refused at its provider, so no call waits on a check that
//!   failed, and the failure goes on to the driver that handed it.
//! - An ask is held by its run and its provider's request id from its arrival until its run ends or
//!   its provider takes it back, so a second delivery of an ask still waiting raises nothing, and
//!   one already answered gets its answer again if the tool's policy still permits it. A delivery
//!   under a held request id that names another action is another ask: the held one's card is
//!   withdrawn while it waits, and the new one is checked afresh.
//! - An ask with no hold that names the tool call and action of a pending card no held ask owns,
//!   as a provider resends its waiting asks after the daemon's restart, is held again under that
//!   card's ask id: the same card stands, and its answer goes back under the resent request id.
//!   Where no pending card holds its tool call, the oldest such card of the same action and the
//!   same digest of its tool name and input takes it, as a call made again under a new id after a
//!   restart; a call made again with other input raises its own card.
//! - A card's answer is recorded, kept with the held ask, then handed to the provider that holds
//!   the call, decision first, with the rule it made, which is recorded once the provider kept it.
//! - An answer to a pending card whose ask is no longer held, as after a restart, is recorded and
//!   kept as an orphaned answer, not refused. The first call made again with the card's action and
//!   input digest takes it once, as the card's own ask would, and any later one raises its own
//!   card. A hand that failed before the provider took it is handed again when the client sends the
//!   answer again; one the provider took, or may have taken, is never handed blind a second time.
//! - A card the daemon raised itself names no provider ask: its answer goes to whoever raised it,
//!   and the daemon commits its session rule and answer together.

use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, Mutex, MutexGuard};

use futures::future::BoxFuture;
use sidekicks_contracts::approval::action::ApprovalEditFollowUp;
use sidekicks_contracts::approval::{
    ApprovalDecision, ApprovalRequestId, ApprovalResolveRequest, ApprovalResolveResponse,
    RememberedScopeKind,
};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_policy::destructive_git::covers_destructive_git;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    ProviderRequestAnswer, RespondToRequestParams,
};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::port::permission_ask::{
    AgentNoteGrant, CommandRuleOffer, McpToolAsk, PermissionAskPort, ProviderAnswerCorrection,
    ProviderAskAction, ProviderPermissionAnswer, ProviderPermissionAsk,
    ProviderPermissionAskWithdrawal,
};
use sidekicks_session::run::read::{RunProvider, read_run_provider};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::run_statement;
use tokio_util::sync::CancellationToken;

use crate::ask_description::set_tool_target;
use crate::permission_check::{
    BLOCKED_BY_RULE_REFUSAL, PermissionCheck, PermissionCheckError, ProviderAskVerdict,
    card_input_digest,
};
use crate::refusals::{approval_rule_not_kept, provider_rule_not_kept};
use crate::rules::{ApprovalRuleError, ApprovalRules, RuleWriteHold};
use crate::service::{ApprovalService, ApprovalServiceError, ResolveAnswer, ResolvedAnswer};
use crate::store::{
    StoredApprovalRequest, StoredApprovalResolution, run_live_statement, session_open_statement,
};

mod replay;

/// What the agent reads when its call was refused because the check itself failed.
pub(crate) const CHECK_FAILED_REFUSAL: &str = "This call could not be checked, so it did not run.";

/// The reason a queued or pending tool call cannot outlive its server.
pub(crate) const REMOVED_SERVER_REFUSAL: &str = "This tool's server was removed.";

/// Why an ask could not be taken or an answer could not be carried back.
#[derive(Debug, thiserror::Error)]
pub enum PermissionAskError {
    /// A refusal by its code: the approval service's, or `approval.rule.notKept` once the call was
    /// answered but its provider could not keep the rule.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The approval service failed.
    #[error(transparent)]
    Service(#[from] ApprovalServiceError),
    /// The check could not decide the ask.
    #[error(transparent)]
    Check(#[from] PermissionCheckError),
    /// The rule an answer made could not be recorded.
    #[error(transparent)]
    Rule(#[from] ApprovalRuleError),
    /// The driver could not answer its provider.
    #[error(transparent)]
    Driver(#[from] DriverError),
    /// SQLite refused the read of the run or its provider.
    #[error("the run or its provider could not be read")]
    Read(#[from] rusqlite::Error),
    /// The read pool did not run the read.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// The run is bound to no provider, so no driver holds its ask.
    #[error("run {run_id} is bound to no provider")]
    NoProvider {
        /// The run.
        run_id: RunId,
    },
    /// The check failed, and so did refusing the call at its provider.
    #[error(transparent)]
    Unrefused(Box<CleanupFailures<PermissionAskError>>),
}

#[derive(Clone, Copy)]
enum AnswerDelivery {
    // No write occurred, so the same card can be retried.
    Unsent,
    // Covers preparation and recording the rule after provider acceptance.
    Sending,
    // The decision reached the provider or the write is indeterminate.
    Sent,
}

struct AnswerClaim<'a> {
    asks: &'a PermissionAsks,
    key: &'a (RunId, String),
    ask_id: &'a NonEmptyText,
    outcome: AnswerDelivery,
}

impl Drop for AnswerClaim<'_> {
    fn drop(&mut self) {
        if let Some(ask) = self.asks.lock_held().get_mut(self.key)
            && ask.ask_id == *self.ask_id
            && let HeldAskState::Answered { delivery, .. } = &mut ask.state
        {
            *delivery = self.outcome;
        }
    }
}

/// Where a held ask stands.
enum HeldAskState {
    /// Its check runs or its card waits for the person.
    Waiting,
    /// Its card or the daemon answered it: the answer, the rule it made, and whether a hand of it
    /// is under way or reached the provider, so no second hand goes out blind.
    Answered {
        // Automatic policy decisions must be checked afresh on redelivery.
        answer: Option<ProviderPermissionAnswer>,
        // Replaying the decision must never recreate the grant.
        grant: Option<ApprovalRequestId>,
        delivery: AnswerDelivery,
    },
}

/// A provider's ask from its arrival until its run ends or its provider takes it back.
struct HeldAsk {
    /// The session.
    session_id: SessionId,
    /// The daemon's own id for the ask, which its card carries; minted per delivery, or its
    /// pending card's for a delivery held again under that card.
    ask_id: NonEmptyText,
    /// The previous card remains owned until its cancellation commits.
    retiring: Option<NonEmptyText>,
    /// What the held call would do.
    action: ProviderAskAction,
    /// The action names the tool, while its input distinguishes calls to different targets.
    input_digest: Option<Sha256Hex>,
    /// Keep the binding and settings off the common path for calls without a server.
    mcp_tool: Option<Box<McpToolAsk>>,
    /// The runtime binding at admission, checked again immediately before dispatch.
    provider: Option<RunProvider>,
    tool_call_id: Option<String>,
    edit_follow_up: Option<ApprovalEditFollowUp>,
    correction_of: Option<ApprovalRequestId>,
    rule_scopes: Vec<RememberedScopeKind>,
    is_provider_flagged: bool,
    is_asked_by_rule: bool,
    command_rule: Option<CommandRuleOffer>,
    /// Canceled once the provider takes the ask back.
    withdrawal: CancellationToken,
    /// Where it stands.
    state: HeldAskState,
}

/// The held asks by run and the provider's request id.
type HeldAsks = HashMap<(RunId, String), HeldAsk>;

/// One answer as [`PermissionAsks::resolve`] recorded it: what the client is answered and, for an
/// orphaned answer, kept because no live call held its card, the session and run whose continue
/// owes it.
#[derive(Clone, Debug)]
pub struct ResolvedCard {
    /// What the client is answered.
    pub response: ApprovalResolveResponse,
    /// The card's session and run where this answer is orphaned.
    pub orphaned: Option<(SessionId, RunId)>,
}

/// What the intake raises cards through and answers providers with.
pub struct PermissionAsksDeps {
    /// Where the run's provider is read.
    pub reads: Arc<DatabaseReadPool>,
    /// Records answers and cancels asks.
    pub approvals: Arc<ApprovalService>,
    /// Decides each ask.
    pub check: Arc<PermissionCheck>,
    /// Records the rule an answer made.
    pub rules: Arc<ApprovalRules>,
    /// The drivers that answer their providers.
    pub providers: Arc<ProviderRegistry>,
}

/// Takes each admitted provider ask and carries each card's answer back; shared by `Arc`.
pub struct PermissionAsks {
    /// The approval and rule stores shared with server removal.
    pub(crate) deps: PermissionAsksDeps,
    held: Mutex<HeldAsks>,
    settlements: KeyedLock<ApprovalRequestId>,
}

impl PermissionAsks {
    /// The intake over `deps`, holding no ask.
    pub fn new(deps: PermissionAsksDeps) -> Self {
        Self {
            deps,
            held: Mutex::new(HashMap::new()),
            settlements: KeyedLock::new(),
        }
    }

    /// Answers or raises a card, reusing earlier deliveries only under the same policy.
    /// Refuses the call if the approval check or recovery fails.
    pub(crate) async fn take_ask(
        &self,
        mut ask: ProviderPermissionAsk,
    ) -> Result<(), PermissionAskError> {
        set_tool_target(&mut ask);
        let key = (ask.run_id, ask.request_id.clone());
        let input_digest = card_input_digest(&ask);
        let ask_id =
            NonEmptyText::new(mint_uuid_v7().to_string()).expect("a minted UUID is not empty");
        let incoming = HeldAsk::waiting(&ask, ask_id.clone(), input_digest.clone());
        let withdrawal = incoming.withdrawal.clone();
        let Some(replay::Admission {
            previous,
            same_call,
        }) = self.admit(&ask, &key, incoming).await?
        else {
            return Ok(());
        };
        // A server removal or revoke must see the entire check and rule-based delivery.
        let hold = if ask.mcp_tool.is_some()
            || !ask.rule_scopes.is_empty()
            || matches!(ask.action, ProviderAskAction::Network { .. })
        {
            Some(self.deps.rules.hold_write().await)
        } else {
            None
        };
        if withdrawal.is_cancelled() {
            return Ok(());
        }
        if ask.mcp_tool.as_ref().is_some_and(|tool| !tool.is_current()) {
            let result = self
                .hand_answer(&key, &ask_id, refusal(REMOVED_SERVER_REFUSAL))
                .await;
            self.let_go(&key, &ask_id);
            return result;
        }
        if same_call {
            let previous = previous.expect("the previous delivery matched");
            if matches!(
                previous.state,
                HeldAskState::Answered {
                    delivery: AnswerDelivery::Unsent,
                    ..
                }
            ) {
                match self
                    .deps
                    .approvals
                    .read_ask_request(ask.run_id, previous.ask_id.clone())
                    .await
                {
                    Ok(Some(card)) if self.attach(&key, &ask_id, &previous.ask_id) => {
                        return self
                            .hand_card_answer(&card, ask.run_id, &previous.ask_id, hold)
                            .await;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        return Err(self.refuse_unchecked(&ask, &ask_id, error.into()).await);
                    }
                }
            }
            match previous.replay(&ask, hold.as_ref()).await {
                Ok(Some((answer, grant))) => {
                    self.keep_answer(&key, &ask_id, Some(&answer), grant);
                    return self.hand_answer(&key, &ask_id, answer).await;
                }
                Ok(None) => {}
                Err(failure) => return Err(self.refuse_unchecked(&ask, &ask_id, failure).await),
            }
        } else if previous.is_none() {
            match self
                .recover_card(&ask, &key, &ask_id, input_digest.clone())
                .await
            {
                Ok(Some(card)) => {
                    if card.resolution.is_none() {
                        return Ok(());
                    }
                    let id = card.ask_id.as_ref().expect("only provider asks match");
                    return self.hand_card_answer(&card, ask.run_id, id, hold).await;
                }
                Ok(None) => {}
                Err(failure) => return Err(self.refuse_unchecked(&ask, &ask_id, failure).await),
            }
        }
        if withdrawal.is_cancelled() {
            return Ok(());
        }
        let verdict = match self
            .deps
            .check
            .check_provider_ask(&ask, &ask_id, input_digest, &withdrawal)
            .await
        {
            Ok(verdict) => verdict,
            Err(failure) => {
                if withdrawal.is_cancelled() || matches!(failure, PermissionCheckError::Withdrawn) {
                    return Ok(());
                }
                return Err(self.refuse_unchecked(&ask, &ask_id, failure.into()).await);
            }
        };
        let spent_correction =
            ask.correction_of.is_some() && matches!(verdict, ProviderAskVerdict::Allowed);
        let answer = match verdict {
            ProviderAskVerdict::CardRaised(card) => {
                // Withdrawn while the card was raised: the card is canceled once it stands.
                if withdrawal.is_cancelled() {
                    self.deps
                        .approvals
                        .withdraw(card.approval_request_id)
                        .await?;
                }
                return Ok(());
            }
            ProviderAskVerdict::Allowed => allow(None, None),
            ProviderAskVerdict::AgentNote(grant) => allow(None, Some(grant)),
            ProviderAskVerdict::AnsweredByRule(rule) => allow(Some(rule), None),
            ProviderAskVerdict::Denied { refusal: reason } => refusal(reason),
        };
        // The correction's one use was spent by this call. Rechecking the same
        // delivery would spend it twice.
        self.keep_answer(&key, &ask_id, spent_correction.then_some(&answer), None);
        if withdrawal.is_cancelled() {
            return Ok(());
        }
        let is_allowed = matches!(answer, ProviderPermissionAnswer::Allow { .. });
        self.hand_answer(&key, &ask_id, answer).await?;
        if is_allowed {
            self.deps
                .approvals
                .mark_working_folder_stale(ask.session_id)
                .await;
        }
        Ok(())
    }

    /// Settles the card of an ask its provider took back, canceled; an answered one keeps its
    /// answer. Fails as the read of its card or the cancel fails.
    pub(crate) async fn withdraw_ask(
        &self,
        withdrawal: ProviderPermissionAskWithdrawal,
    ) -> Result<(), PermissionAskError> {
        let taken_back = {
            let held = self.lock_held();
            held.iter().find_map(|(key, ask)| {
                (key.1 == withdrawal.request_id && ask.session_id == withdrawal.session_id).then(
                    || {
                        ask.withdrawal.cancel();
                        (key.clone(), ask.ask_id.clone(), ask.pending_id().clone())
                    },
                )
            })
        };
        let Some((key, ask_id, pending_id)) = taken_back else {
            return Ok(());
        };
        self.cancel_card(key.0, pending_id).await?;
        self.let_go(&key, &ask_id);
        Ok(())
    }

    /// Records an answer for a live or orphaned call, handing it again only if no previous
    /// attempt reached the provider. Returns `approval.rule.notKept` if only the rule failed.
    pub async fn resolve(
        &self,
        request: &ApprovalResolveRequest,
        device_id: DeviceId,
    ) -> Result<ResolvedCard, PermissionAskError> {
        // Hold the writer before the answer can be claimed or published. A daemon rule commits
        // with its answer, so a late retry cannot recreate it after a server removal.
        let answer = ResolveAnswer::of(request);
        let hold = if answer.remembered_scope.is_some() {
            Some(self.deps.rules.hold_write().await)
        } else {
            None
        };
        // Reattachment must observe either a pending card or its committed orphaned
        // answer. Never let a stale pending read bypass the durable call claim.
        let settlement = self.settlements.acquire(answer.approval_request_id).await;
        self.deps.check.check_edit(&answer).await?;
        let ResolvedAnswer {
            response,
            request: stored,
            is_orphaned,
        } = self
            .deps
            .approvals
            .resolve(request, device_id, hold.as_ref(), |run_id, ask_id| {
                self.lock_held()
                    .iter()
                    .any(|((run, _), ask)| *run == run_id && ask.pending_id() == ask_id)
            })
            .await?;
        let resolved = ResolvedCard {
            response,
            orphaned: stored
                .holder
                .run_id()
                .filter(|_| is_orphaned)
                .map(|run_id| (stored.session_id, run_id)),
        };
        let Some(ask_id) = stored.ask_id.clone() else {
            return Ok(resolved);
        };
        let run_id = stored
            .holder
            .run_id()
            .expect("only a provider's run holds a provider ask");
        drop(settlement);
        if is_orphaned {
            return Ok(resolved);
        }
        self.hand_card_answer(&stored, run_id, &ask_id, hold)
            .await?;
        Ok(resolved)
    }

    // Claim one delivery. Record the rule only after the driver confirms it.
    async fn hand_card_answer(
        &self,
        card: &StoredApprovalRequest,
        run_id: RunId,
        ask_id: &NonEmptyText,
        hold: Option<RuleWriteHold<'_>>,
    ) -> Result<(), PermissionAskError> {
        let hold = match hold {
            None if card.resource_descriptor.tool_server.is_some()
                || matches!(
                    card.resource_descriptor.action,
                    Some(ProviderAskAction::Network { .. })
                )
                || card.asked_scope().is_some() =>
            {
                Some(self.deps.rules.hold_write().await)
            }
            other => other,
        };
        let Some((request_id, mut answer)) = self.claim_hand(card, run_id, ask_id) else {
            return Ok(());
        };
        let key = (run_id, request_id);
        let mut claim = AnswerClaim {
            asks: self,
            key: &key,
            ask_id,
            outcome: AnswerDelivery::Unsent,
        };
        // A later block takes precedence even over an already recorded allow.
        if matches!(answer, ProviderPermissionAnswer::Allow { .. })
            && let (Some(hold), Some(action)) = (&hold, &card.resource_descriptor.action)
            && hold.blocks_network(card.session_id, action).await?
        {
            self.keep_answer(&key, ask_id, None, None);
            return self
                .hand(&mut claim, refusal(BLOCKED_BY_RULE_REFUSAL))
                .await;
        }
        let made_rule = self.deps.rules.answer_rule(card).await?;
        // The provider receives only the decision for a withheld grant.
        if let Some(native) = made_rule
            .as_ref()
            .filter(|made| !covers_destructive_git(&made.rule))
        {
            match &mut answer {
                ProviderPermissionAnswer::Allow { made_rule, .. }
                | ProviderPermissionAnswer::Refuse { made_rule, .. } => {
                    *made_rule = Some(native.clone());
                }
            }
        }
        match self.hand(&mut claim, answer).await {
            Ok(()) => {
                if let Some(made) = made_rule {
                    let hold = hold.expect("a rule answer holds the writer before its claim");
                    self.deps
                        .rules
                        .record(hold, card, &made)
                        .await
                        .map_err(|error| {
                            approval_rule_not_kept(
                                card.approval_request_id,
                                error.record_failure(&made),
                                None,
                                error,
                            )
                        })?;
                }
                Ok(())
            }
            Err(PermissionAskError::Driver(DriverError::RuleNotKept(not_kept))) => {
                Err(provider_rule_not_kept(card.approval_request_id, not_kept).into())
            }
            Err(error) => Err(error),
        }
    }

    /// Lets go of the asks of a run that ended, whose cards its end cancels.
    pub(crate) fn forget_run(&self, run_id: RunId) {
        self.lock_held().retain(|(held_run_id, _), ask| {
            let is_kept = *held_run_id != run_id;
            if !is_kept {
                ask.withdrawal.cancel();
            }
            is_kept
        });
    }

    // Claim before preparing the answer. A retry reads fresh project targets.
    fn claim_hand(
        &self,
        stored: &StoredApprovalRequest,
        run_id: RunId,
        ask_id: &NonEmptyText,
    ) -> Option<(String, ProviderPermissionAnswer)> {
        let mut held = self.lock_held();
        let ((_, request_id), ask) = held.iter_mut().find(|((run, _), ask)| {
            *run == run_id && ask.ask_id == *ask_id && !ask.withdrawal.is_cancelled()
        })?;
        if matches!(
            ask.state,
            HeldAskState::Answered {
                delivery: AnswerDelivery::Sending | AnswerDelivery::Sent,
                ..
            }
        ) {
            return None;
        }
        let resolution = stored
            .resolution
            .as_ref()
            .expect("a settled ask holds its answer");
        let answer = compose_answer(stored.approval_request_id, resolution);
        ask.state = HeldAskState::Answered {
            answer: Some(answer.clone()),
            grant: stored.asked_scope().map(|_| stored.approval_request_id),
            delivery: AnswerDelivery::Sending,
        };
        Some((request_id.clone(), answer))
    }

    /// Discards live and replayable decisions for the removed binding and returns only the
    /// calls still waiting for a provider response.
    pub(crate) fn forget_server(&self, binding: &McpServerBindingRef) -> Vec<(RunId, String)> {
        let mut waiting = Vec::new();
        self.lock_held().retain(|key, ask| {
            if ask.mcp_tool.as_ref().and_then(|tool| tool.binding.as_ref()) != Some(binding) {
                return true;
            }
            if ask.withdrawal.is_cancelled() {
                return false;
            }
            ask.withdrawal.cancel();
            if !matches!(
                ask.state,
                HeldAskState::Answered {
                    delivery: AnswerDelivery::Sending | AnswerDelivery::Sent,
                    ..
                }
            ) {
                waiting.push(key.clone());
            }
            false
        });
        waiting
    }

    // A failed automatic response never reopens a previously accepted card.
    async fn hand_answer(
        &self,
        key: &(RunId, String),
        ask_id: &NonEmptyText,
        answer: ProviderPermissionAnswer,
    ) -> Result<(), PermissionAskError> {
        let mut claim = AnswerClaim {
            asks: self,
            key,
            ask_id,
            outcome: AnswerDelivery::Sent,
        };
        self.hand(&mut claim, answer).await
    }

    async fn read_provider(
        &self,
        run_id: RunId,
        session_id: SessionId,
        requires_open_session: bool,
    ) -> Result<RunProvider, PermissionAskError> {
        self.deps
            .reads
            .read(ReadLength::Short, move |connection| {
                let snapshot = connection.unchecked_transaction()?;
                if run_statement(&snapshot, &run_live_statement(&session_id, &run_id))?.row_count
                    == 0
                    || (requires_open_session
                        && run_statement(&snapshot, &session_open_statement(&session_id))?
                            .row_count
                            == 0)
                {
                    return Err(PermissionCheckError::Withdrawn.into());
                }
                let provider = read_run_provider(&snapshot, &run_id)?
                    .ok_or(PermissionAskError::NoProvider { run_id })?;
                snapshot.commit()?;
                Ok(provider)
            })
            .await
    }

    // A run can change bindings while a card waits. Never route the old answer to
    // a different driver or a replacement request.
    async fn hand(
        &self,
        claim: &mut AnswerClaim<'_>,
        mut answer: ProviderPermissionAnswer,
    ) -> Result<(), PermissionAskError> {
        let run_id = claim.key.0;
        let (session_id, syntax) = self
            .lock_held()
            .get(claim.key)
            .filter(|ask| ask.ask_id == *claim.ask_id)
            .map(|ask| (ask.session_id, ask.action.command_syntax()))
            .ok_or(PermissionCheckError::Withdrawn)?;
        // A recovered decision can predate the command restrictions in force today.
        if let Some(syntax) = syntax
            && let ProviderPermissionAnswer::Allow {
                correction: Some(edit),
                ..
            } = &answer
            && let Some(reason) = self
                .deps
                .check
                .edited_command_refusal(syntax, &edit.edited_action)
                .await?
        {
            self.keep_answer(claim.key, claim.ask_id, None, None);
            answer = refusal(reason);
        }
        // A plain refusal can still release the driver after its session closed.
        let requires_live = !matches!(
            answer,
            ProviderPermissionAnswer::Refuse {
                made_rule: None,
                ..
            }
        );
        let provider = self
            .read_provider(run_id, session_id, requires_live)
            .await?;
        let driver = self.deps.providers.lookup(&provider.provider)?;
        if !self.lock_held().get(claim.key).is_some_and(|ask| {
            ask.ask_id == *claim.ask_id
                && !ask.withdrawal.is_cancelled()
                && (ask.provider.as_ref() == Some(&provider)
                    || (!requires_live && ask.provider.is_none()))
                && (!requires_live || ask.mcp_tool.as_ref().is_none_or(|tool| tool.is_current()))
        }) {
            return Err(PermissionCheckError::Withdrawn.into());
        }
        // From the first poll of the driver a canceled future may have written.
        let before = claim.outcome;
        claim.outcome = AnswerDelivery::Sent;
        let result = driver
            .respond_to_request(RespondToRequestParams {
                run_id,
                request_id: claim.key.1.clone(),
                response: ProviderRequestAnswer::Permission(answer),
            })
            .await;
        if let Err(failure) = result {
            // Both drivers distinguish a failed write from a partial or substituted answer.
            if !matches!(
                failure,
                DriverError::RuleNotKept(_) | DriverError::Unanswered(_)
            ) {
                claim.outcome = before;
            }
            return Err(failure.into());
        }
        Ok(())
    }

    async fn refuse_unchecked(
        &self,
        ask: &ProviderPermissionAsk,
        ask_id: &NonEmptyText,
        check_failure: PermissionAskError,
    ) -> PermissionAskError {
        let key = (ask.run_id, ask.request_id.clone());
        let refused = self
            .hand_answer(&key, ask_id, refusal(CHECK_FAILED_REFUSAL))
            .await;
        // A failed cancellation must not expose an unowned card to recovery.
        // A later withdrawal or replacement can finish canceling it.
        let mut held = self.lock_held();
        if let Some(current) = held.get(&key).filter(|ask| ask.ask_id == *ask_id) {
            current.withdrawal.cancel();
            if current.retiring.is_none() {
                held.remove(&key);
            }
        }
        match refused {
            Ok(()) => check_failure,
            Err(refusal_failure) => PermissionAskError::Unrefused(Box::new(CleanupFailures::new(
                check_failure,
                vec![refusal_failure],
                "refusing a call whose check failed",
            ))),
        }
    }

    async fn cancel_card(
        &self,
        run_id: RunId,
        ask_id: NonEmptyText,
    ) -> Result<(), PermissionAskError> {
        if let Some(stored) = self.deps.approvals.read_ask_request(run_id, ask_id).await? {
            self.deps
                .approvals
                .withdraw(stored.approval_request_id)
                .await?;
        }
        Ok(())
    }

    // Keep a replayable answer only for this admission.
    fn keep_answer(
        &self,
        key: &(RunId, String),
        ask_id: &NonEmptyText,
        answer: Option<&ProviderPermissionAnswer>,
        grant: Option<ApprovalRequestId>,
    ) {
        if let Some(ask) = self.lock_held().get_mut(key)
            && ask.ask_id == *ask_id
        {
            ask.state = HeldAskState::Answered {
                answer: answer.cloned(),
                grant,
                delivery: AnswerDelivery::Sending,
            };
        }
    }

    // Lets go of the delivery `ask_id` held under `key`, unless another delivery holds it now.
    fn let_go(&self, key: &(RunId, String), ask_id: &NonEmptyText) {
        let mut held = self.lock_held();
        if let Some(current) = held.get(key).filter(|ask| ask.ask_id == *ask_id) {
            current.withdrawal.cancel();
            held.remove(key);
        }
    }

    fn lock_held(&self) -> MutexGuard<'_, HeldAsks> {
        // The map holds whole entries only, so a panic elsewhere leaves nothing half written.
        lock(&self.held)
    }
}

impl PermissionAskPort for PermissionAsks {
    fn held_ask(&self, run: RunId, delivery: &str) -> Option<NonEmptyText> {
        self.lock_held()
            .get(&(run, delivery.to_owned()))
            .filter(|ask| {
                !ask.withdrawal.is_cancelled() && matches!(ask.state, HeldAskState::Waiting)
            })
            .map(|ask| ask.ask_id.clone())
    }

    fn take_ask(
        &self,
        ask: ProviderPermissionAsk,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        Box::pin(async move { Ok(PermissionAsks::take_ask(self, ask).await?) })
    }

    fn withdraw_ask(
        &self,
        withdrawal: ProviderPermissionAskWithdrawal,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        Box::pin(async move { Ok(PermissionAsks::withdraw_ask(self, withdrawal).await?) })
    }
}

impl From<PermissionAskError> for HandlerError {
    /// A refusal answers by its code, a service's, a rule's or a driver's failure as each answers;
    /// the rest are faults in the daemon.
    fn from(error: PermissionAskError) -> Self {
        match error {
            PermissionAskError::Refused(refusal) => Self::Refused(refusal),
            PermissionAskError::Service(service) => Self::from(service),
            PermissionAskError::Rule(rule) => Self::from(rule),
            PermissionAskError::Driver(driver) => Self::from(driver),
            fault @ (PermissionAskError::Check(_)
            | PermissionAskError::Read(_)
            | PermissionAskError::Pool(_)
            | PermissionAskError::NoProvider { .. }
            | PermissionAskError::Unrefused(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

fn allow(
    answered_by_rule: Option<ProviderAskRule>,
    agent_notes: Option<Arc<AgentNoteGrant>>,
) -> ProviderPermissionAnswer {
    ProviderPermissionAnswer::Allow {
        agent_notes,
        correction: None,
        made_rule: None,
        answered_by_rule,
    }
}

fn refusal(reason: &str) -> ProviderPermissionAnswer {
    ProviderPermissionAnswer::Refuse {
        reason: Some(reason.to_owned()),
        made_rule: None,
    }
}

// The provider's answer to card `approval_request_id`'s stored answer: an allow with the
// correction it carries, or a refusal with the decline's words.
fn compose_answer(
    approval_request_id: ApprovalRequestId,
    resolution: &StoredApprovalResolution,
) -> ProviderPermissionAnswer {
    match resolution.decision {
        ApprovalDecision::Approved => ProviderPermissionAnswer::Allow {
            correction: resolution.edited_action.as_ref().map(|edited_action| {
                ProviderAnswerCorrection {
                    edited_action: edited_action.as_str().to_owned(),
                    approval_request_id,
                }
            }),
            made_rule: None,
            answered_by_rule: None,
            agent_notes: None,
        },
        ApprovalDecision::Rejected => ProviderPermissionAnswer::Refuse {
            reason: resolution
                .decline_reason
                .as_ref()
                .map(|reason| reason.as_str().to_owned()),
            made_rule: None,
        },
    }
}

#[cfg(test)]
pub(crate) mod tests;
