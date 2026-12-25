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
use sidekicks_contracts::approval::{
    ApprovalDecision, ApprovalRequestId, ApprovalResolveRequest, ApprovalResolveResponse,
    ApprovalRuleSaveFailure, RememberedScope, RememberedScopeKind,
};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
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
    CommandRuleOffer, McpToolAsk, PermissionAskPort, ProviderAnswerCorrection, ProviderAnswerRule,
    ProviderAskAction, ProviderPermissionAnswer, ProviderPermissionAsk,
    ProviderPermissionAskWithdrawal,
};
use sidekicks_session::run::read::read_run_provider;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use tokio_util::sync::CancellationToken;

use self::replay::can_replay;
use crate::ask_description::{rule_action, set_tool_target};
use crate::permission_check::{
    PermissionCheck, PermissionCheckError, ProviderAskVerdict, card_input_digest,
};
use crate::refusals::approval_rule_not_kept;
use crate::rules::{ApprovalRuleError, ApprovalRules, RuleWriteHold};
use crate::service::{ApprovalService, ApprovalServiceError, ResolveAnswer, ResolvedAnswer};
use crate::store::{StoredApprovalRequest, StoredApprovalResolution};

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
    /// SQLite refused the read of the run's provider.
    #[error("the run's provider could not be read")]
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

/// Where a held ask stands.
enum HeldAskState {
    /// Its check runs or its card waits for the person.
    Waiting,
    /// Its card or the daemon answered it: the answer, the rule it made, and whether a hand of it
    /// is under way or reached the provider, so no second hand goes out blind.
    Answered {
        answer: ProviderPermissionAnswer,
        // Boxed, since a project rule carries its folders and sessions.
        made_rule: Option<Box<ProviderAnswerRule>>,
        is_handed: bool,
    },
}

/// A provider's ask from its arrival until its run ends or its provider takes it back.
struct HeldAsk {
    /// The session.
    session_id: SessionId,
    /// The daemon's own id for the ask, which its card carries; minted per delivery, or its
    /// pending card's for a delivery held again under that card.
    ask_id: NonEmptyText,
    /// What the held call would do.
    action: ProviderAskAction,
    /// The action names the tool, while its input distinguishes calls to different targets.
    input_digest: Option<Sha256Hex>,
    /// Keep the binding and settings off the common path for calls without a server.
    mcp_tool: Option<Box<McpToolAsk>>,
    /// Whether the provider permits a standing answer on this delivery.
    can_remember: bool,
    command_rule: Option<CommandRuleOffer>,
    /// The project offer can disappear independently of the session offer.
    can_remember_project: bool,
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
}

impl PermissionAsks {
    /// The intake over `deps`, holding no ask.
    pub fn new(deps: PermissionAsksDeps) -> Self {
        Self {
            deps,
            held: Mutex::new(HashMap::new()),
        }
    }

    /// Answers or raises a card, reusing earlier deliveries only under the same policy.
    /// Refuses the call if the approval check or recovery fails.
    pub(crate) async fn take_ask(
        &self,
        mut ask: ProviderPermissionAsk,
    ) -> Result<(), PermissionAskError> {
        set_tool_target(&mut ask);
        // A delete sees the whole delivery, including any reattachment and cached reply.
        let hold = if let Some(tool) = &ask.mcp_tool {
            let hold = self.deps.rules.hold_write().await;
            if !tool.is_current() {
                return self
                    .hand(
                        ask.run_id,
                        ask.request_id,
                        ProviderPermissionAnswer::Refuse {
                            reason: Some(REMOVED_SERVER_REFUSAL.to_owned()),
                            made_rule: None,
                        },
                    )
                    .await;
            }
            Some(hold)
        } else {
            None
        };
        let key = (ask.run_id, ask.request_id.clone());
        let input_digest = card_input_digest(&ask);
        let is_held = self.lock_held().contains_key(&key);
        if !is_held {
            match self
                .hold_pending_card(&ask, &key, input_digest.clone())
                .await
            {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(failure) => return Err(self.refuse_unchecked(&ask, failure).await),
            }
            match self
                .claim_orphaned_card(&ask, &key, input_digest.clone())
                .await
            {
                Ok(Some((card, ask_id))) => {
                    return self
                        .hand_card_answer(&card, ask.run_id, &ask_id, hold)
                        .await;
                }
                Ok(None) => {}
                Err(failure) => return Err(self.refuse_unchecked(&ask, failure).await),
            }
        }
        let ask_id =
            NonEmptyText::new(mint_uuid_v7().to_string()).expect("a minted UUID is not empty");
        let incoming = HeldAsk::waiting(&ask, ask_id.clone(), input_digest.clone());
        let withdrawal = incoming.withdrawal.clone();
        let (redelivered, replaced) = {
            let mut held = self.lock_held();
            match held.get_mut(&key) {
                Some(previous) if previous.is_same_call(&incoming) => match &mut previous.state {
                    HeldAskState::Waiting => return Ok(()),
                    HeldAskState::Answered {
                        answer, is_handed, ..
                    } if can_replay(&ask, answer) => {
                        *is_handed = true;
                        (Some(answer.clone()), None)
                    }
                    HeldAskState::Answered { .. } => {
                        // A rule may have been revoked since its first delivery.
                        *previous = incoming;
                        (None, None)
                    }
                },
                Some(_) | None => (None, held.insert(key.clone(), incoming)),
            }
        };
        // It was answered: the provider asks again for the answer it may have lost.
        if let Some(answer) = redelivered {
            return self.hand_answer(&key, answer).await;
        }
        // One request id names one ask while it is held, so another action under it is another
        // ask, and an answer kept for the one held never goes to it.
        if let Some(replaced) = replaced {
            tracing::warn!(
                run_id = %ask.run_id,
                request_id = %ask.request_id,
                "permission_ask_redelivered_with_another_action"
            );
            if matches!(replaced.state, HeldAskState::Waiting)
                && let Err(failure) = self.cancel_held(ask.run_id, replaced).await
            {
                self.let_go(&key, &ask_id);
                return Err(self.refuse_unchecked(&ask, failure).await);
            }
        }
        let verdict = match self
            .deps
            .check
            .check_provider_ask(&ask, &ask_id, input_digest, &withdrawal)
            .await
        {
            Ok(verdict) => verdict,
            Err(failure) => {
                self.let_go(&key, &ask_id);
                if matches!(failure, PermissionCheckError::Withdrawn) {
                    return Ok(());
                }
                return Err(self.refuse_unchecked(&ask, failure.into()).await);
            }
        };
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
            ProviderAskVerdict::Allowed => allow(None),
            ProviderAskVerdict::AnsweredByRule(rule) => allow(Some(rule)),
            ProviderAskVerdict::Denied { refusal } => ProviderPermissionAnswer::Refuse {
                reason: Some(refusal.to_owned()),
                made_rule: None,
            },
        };
        self.keep_answer(&key, &ask_id, &answer);
        if withdrawal.is_cancelled() {
            return Ok(());
        }
        let is_allowed = matches!(answer, ProviderPermissionAnswer::Allow { .. });
        self.hand_answer(&key, answer).await?;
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
            let mut held = self.lock_held();
            let key = held
                .iter()
                .find(|((_, request_id), ask)| {
                    *request_id == withdrawal.request_id && ask.session_id == withdrawal.session_id
                })
                .map(|(key, _)| key.clone());
            key.and_then(|key| held.remove(&key).map(|ask| (key.0, ask)))
        };
        let Some((run_id, ask)) = taken_back else {
            return Ok(());
        };
        self.cancel_held(run_id, ask).await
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
        let hold = if ResolveAnswer::of(request).remembered_scope.is_some() {
            Some(self.deps.rules.hold_write().await)
        } else {
            None
        };
        let ResolvedAnswer {
            response,
            request: stored,
            is_orphaned,
        } = self
            .deps
            .approvals
            .resolve(request, device_id, hold.as_ref(), |run_id, ask_id| {
                self.find_held(run_id, ask_id).is_some()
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
        // An orphaned answer goes only to an ask held under its card since, the call made again,
        // once its call hand is claimed, so a call made again that claims it first is not handed
        // twice.
        if is_orphaned
            && (self.find_held(run_id, &ask_id).is_none()
                || !self
                    .deps
                    .approvals
                    .orphaned_answers()
                    .claim_call(stored.approval_request_id)
                    .await?)
        {
            return Ok(resolved);
        }
        self.hand_card_answer(&stored, run_id, &ask_id, hold)
            .await?;
        Ok(resolved)
    }

    // Hands the stored answer of `card`, which `run_id` holds, to the ask held under its `ask_id`
    // where one is and no hand of it is under way or reached its provider, then records the rule
    // it made once the provider kept it. Fails with `approval.rule.notKept` when the provider could
    // not keep the rule, and as reaching the provider or recording the rule fails.
    async fn hand_card_answer(
        &self,
        card: &StoredApprovalRequest,
        run_id: RunId,
        ask_id: &NonEmptyText,
        hold: Option<RuleWriteHold<'_>>,
    ) -> Result<(), PermissionAskError> {
        let hold = match hold {
            None if card.resource_descriptor.tool_server.is_some()
                || card.asked_scope().is_some() =>
            {
                Some(self.deps.rules.hold_write().await)
            }
            other => other,
        };
        let Some((request_id, answer, made_rule)) = self.claim_hand(card, run_id, ask_id).await?
        else {
            return Ok(());
        };
        match self.hand_answer(&(run_id, request_id), answer).await {
            Ok(()) => {
                if let Some(made_rule) = made_rule {
                    let hold = hold.expect("a rule answer holds the writer before its claim");
                    self.deps.rules.record(hold, card, &made_rule).await?;
                }
                Ok(())
            }
            Err(PermissionAskError::Driver(DriverError::RuleNotKept(not_kept))) => {
                Err(approval_rule_not_kept(
                    card.approval_request_id,
                    ApprovalRuleSaveFailure::ProviderSaveFailed,
                    not_kept,
                )
                .into())
            }
            Err(failure) => Err(failure),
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

    // Keeps the stored answer with the held ask and claims its hand: the answer to hand, its
    // request id and the rule the stored answer asked for, or `None` where no ask is held for it,
    // or a hand of it is under way or reached its provider. This in-memory state serves the hands
    // to a live call; the orphaned answer's row serves the call made again after its ask was let
    // go.
    async fn claim_hand(
        &self,
        stored: &StoredApprovalRequest,
        run_id: RunId,
        ask_id: &NonEmptyText,
    ) -> Result<
        Option<(String, ProviderPermissionAnswer, Option<ProviderAnswerRule>)>,
        PermissionAskError,
    > {
        let Some((request_id, action)) = self.find_held(run_id, ask_id) else {
            return Ok(None);
        };
        let made_rule = match stored.asked_scope() {
            Some(scope) => {
                let mut rule = rule_of(scope, rule_action(&action));
                if let Some(offer) = &stored.resource_descriptor.command_rule {
                    rule.command_patterns = offer.patterns().to_vec();
                }
                if stored.resource_descriptor.tool_server.is_some()
                    && let Some(delivered) = &stored.resource_descriptor.tool_name
                {
                    rule.subject = delivered.as_str().to_owned();
                }
                let (project_folders, project_sessions) =
                    if scope.kind == RememberedScopeKind::Project && !covers_destructive_git(&rule)
                    {
                        let rules = &self.deps.rules;
                        tokio::try_join!(
                            rules.read_project_folders(stored.session_id, false),
                            rules.read_project_sessions(stored.session_id),
                        )?
                    } else {
                        (Vec::new(), Vec::new())
                    };
                Some(ProviderAnswerRule {
                    rule,
                    project_folders,
                    project_sessions,
                })
            }
            None => None,
        };
        let resolution = stored
            .resolution
            .as_ref()
            .expect("an ask the service settled holds its answer");
        // Keep a broad grant for the record but hand the provider only this answer.
        let native = made_rule
            .as_ref()
            .filter(|made| !covers_destructive_git(&made.rule))
            .cloned();
        let composed = compose_answer(stored.approval_request_id, resolution, native);
        let mut held = self.lock_held();
        let Some(ask) = held.get_mut(&(run_id, request_id.clone())) else {
            return Ok(None);
        };
        // A provider can reuse its id while a project rule's folders are being read.
        if ask.ask_id != *ask_id {
            return Ok(None);
        }
        let claimed = match &mut ask.state {
            HeldAskState::Answered {
                is_handed: true, ..
            } => None,
            HeldAskState::Answered {
                answer,
                made_rule,
                is_handed,
            } => {
                *is_handed = true;
                Some((answer.clone(), made_rule.as_deref().cloned()))
            }
            HeldAskState::Waiting => {
                ask.state = HeldAskState::Answered {
                    answer: composed.clone(),
                    made_rule: made_rule.clone().map(Box::new),
                    is_handed: true,
                };
                Some((composed, made_rule))
            }
        };
        Ok(claimed.map(|(answer, made_rule)| (request_id, answer, made_rule)))
    }

    /// Discards live and replayable decisions for the removed binding and returns only the
    /// calls still waiting for a provider response.
    pub(crate) fn forget_server(&self, binding: &McpServerBindingRef) -> Vec<(RunId, String)> {
        let mut waiting = Vec::new();
        self.lock_held().retain(|key, ask| {
            if ask.mcp_tool.as_ref().and_then(|tool| tool.binding.as_ref()) != Some(binding) {
                return true;
            }
            ask.withdrawal.cancel();
            if !matches!(
                ask.state,
                HeldAskState::Answered {
                    is_handed: true,
                    ..
                }
            ) {
                waiting.push(key.clone());
            }
            false
        });
        waiting
    }

    // Hands a held ask's kept answer, its hand already claimed. A failure before the provider took
    // it lets the hand be claimed again; one after which the provider may have taken it, or kept
    // it without its rule, never does, so no second hand goes out blind.
    async fn hand_answer(
        &self,
        key: &(RunId, String),
        answer: ProviderPermissionAnswer,
    ) -> Result<(), PermissionAskError> {
        let handed = self.hand(key.0, key.1.clone(), answer).await;
        if let Err(failure) = &handed
            && !matches!(
                failure,
                PermissionAskError::Driver(
                    DriverError::RuleNotKept(_) | DriverError::Unanswered(_)
                )
            )
            && let Some(HeldAsk {
                state: HeldAskState::Answered { is_handed, .. },
                ..
            }) = self.lock_held().get_mut(key)
        {
            *is_handed = false;
        }
        handed
    }

    // Hands `answer` to the driver of the run's provider.
    async fn hand(
        &self,
        run_id: RunId,
        request_id: String,
        answer: ProviderPermissionAnswer,
    ) -> Result<(), PermissionAskError> {
        let provider = self
            .deps
            .reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, PermissionAskError>(read_run_provider(connection, &run_id)?)
            })
            .await?
            .ok_or(PermissionAskError::NoProvider { run_id })?;
        let driver = self.deps.providers.lookup(&provider.provider)?;
        driver
            .respond_to_request(RespondToRequestParams {
                run_id,
                request_id,
                response: ProviderRequestAnswer::Permission(answer),
            })
            .await?;
        Ok(())
    }

    // Refuses the call the check could not decide, then answers the check's failure, with the
    // refusal's beside it when that failed too.
    async fn refuse_unchecked(
        &self,
        ask: &ProviderPermissionAsk,
        check_failure: PermissionAskError,
    ) -> PermissionAskError {
        let refusal = ProviderPermissionAnswer::Refuse {
            reason: Some(CHECK_FAILED_REFUSAL.to_owned()),
            made_rule: None,
        };
        match self.hand(ask.run_id, ask.request_id.clone(), refusal).await {
            Ok(()) => check_failure,
            Err(refusal_failure) => PermissionAskError::Unrefused(Box::new(CleanupFailures::new(
                check_failure,
                vec![refusal_failure],
                "refusing a call whose check failed",
            ))),
        }
    }

    // Cancels a held ask its provider took back or another ask replaced, and its card while that
    // waits; an answered card keeps its answer.
    async fn cancel_held(&self, run_id: RunId, ask: HeldAsk) -> Result<(), PermissionAskError> {
        ask.withdrawal.cancel();
        if let Some(stored) = self
            .deps
            .approvals
            .read_ask_request(run_id, ask.ask_id)
            .await?
        {
            self.deps
                .approvals
                .withdraw(stored.approval_request_id)
                .await?;
        }
        Ok(())
    }

    // Keeps the daemon's answer with the delivery `ask_id` held under `key`, its hand claimed, as a
    // card's answer is kept, so a redelivery gets it again and no second check runs.
    fn keep_answer(
        &self,
        key: &(RunId, String),
        ask_id: &NonEmptyText,
        answer: &ProviderPermissionAnswer,
    ) {
        if let Some(ask) = self.lock_held().get_mut(key)
            && ask.ask_id == *ask_id
        {
            ask.state = HeldAskState::Answered {
                answer: answer.clone(),
                made_rule: None,
                is_handed: true,
            };
        }
    }

    // Lets go of the delivery `ask_id` held under `key`, unless another delivery holds it now.
    fn let_go(&self, key: &(RunId, String), ask_id: &NonEmptyText) {
        let mut held = self.lock_held();
        if held.get(key).is_some_and(|ask| ask.ask_id == *ask_id) {
            held.remove(key);
        }
    }

    // The request id and action of the ask held on the run under `ask_id`.
    fn find_held(
        &self,
        run_id: RunId,
        ask_id: &NonEmptyText,
    ) -> Option<(String, ProviderAskAction)> {
        self.lock_held()
            .iter()
            .find(|((held_run_id, _), ask)| *held_run_id == run_id && ask.ask_id == *ask_id)
            .map(|((_, request_id), ask)| (request_id.clone(), ask.action.clone()))
    }

    fn lock_held(&self) -> MutexGuard<'_, HeldAsks> {
        // The map holds whole entries only, so a panic elsewhere leaves nothing half written.
        lock(&self.held)
    }
}

impl PermissionAskPort for PermissionAsks {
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

fn allow(answered_by_rule: Option<ProviderAskRule>) -> ProviderPermissionAnswer {
    ProviderPermissionAnswer::Allow {
        correction: None,
        made_rule: None,
        answered_by_rule,
    }
}

// The rule `scope` names over an action of kind `action`.
fn rule_of(scope: &RememberedScope, action: ToolCallActionKind) -> ProviderAskRule {
    ProviderAskRule {
        command_patterns: Vec::new(),
        kind: scope.kind,
        sense: scope.sense,
        action,
        subject: scope.pattern.as_str().to_owned(),
    }
}

// The provider's answer to card `approval_request_id`'s stored answer: an allow with the
// correction it carries, or a refusal with the decline's words, each with the rule it made.
fn compose_answer(
    approval_request_id: ApprovalRequestId,
    resolution: &StoredApprovalResolution,
    made_rule: Option<ProviderAnswerRule>,
) -> ProviderPermissionAnswer {
    match resolution.decision {
        ApprovalDecision::Approved => ProviderPermissionAnswer::Allow {
            correction: resolution.edited_action.as_ref().map(|edited_action| {
                ProviderAnswerCorrection {
                    edited_action: edited_action.as_str().to_owned(),
                    approval_request_id,
                }
            }),
            made_rule,
            answered_by_rule: None,
        },
        ApprovalDecision::Rejected => ProviderPermissionAnswer::Refuse {
            reason: resolution
                .decline_reason
                .as_ref()
                .map(|reason| reason.as_str().to_owned()),
            made_rule,
        },
    }
}

#[cfg(test)]
pub(crate) mod tests;
