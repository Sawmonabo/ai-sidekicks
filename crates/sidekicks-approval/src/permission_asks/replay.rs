//! Admit redeliveries, reattach pending cards and consume orphaned answers after a restart.

use sidekicks_contracts::approval::{ApprovalRequestId, ApprovalState, RememberedScopeKind};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::port::permission_ask::{ProviderPermissionAnswer, ProviderPermissionAsk};
use sidekicks_session::run::read::RunProvider;
use tokio_util::sync::CancellationToken;

use super::{AnswerDelivery, HeldAsk, HeldAskState, PermissionAskError, PermissionAsks};
use crate::ask_description::{allows_replay, tool_binding};
use crate::permission_check::card_tool_call_id;
use crate::rules::RuleWriteHold;
use crate::store::StoredApprovalRequest;

/// Only a first delivery may recover an unheld card. A live repeat can reuse
/// its previous answer only if the provider and call still match.
pub(super) struct Admission {
    pub(super) previous: Option<HeldAsk>,
    pub(super) same_call: bool,
}

impl HeldAsk {
    /// Captures the identity and rule offer of this delivery.
    pub(super) fn waiting(
        ask: &ProviderPermissionAsk,
        ask_id: NonEmptyText,
        input_digest: Option<Sha256Hex>,
    ) -> Self {
        Self {
            session_id: ask.session_id,
            ask_id,
            retiring: None,
            action: ask.action.clone(),
            input_digest,
            mcp_tool: ask.mcp_tool.clone().map(Box::new),
            provider: None,
            tool_call_id: ask.tool_call_id.clone(),
            edit_follow_up: ask.edit_follow_up,
            correction_of: ask.correction_of,
            command_rule: ask.command_rule.clone(),
            rule_scopes: ask.rule_scopes.clone(),
            is_provider_flagged: ask.is_provider_flagged,
            is_asked_by_rule: ask.is_asked_by_rule,
            withdrawal: CancellationToken::new(),
            state: HeldAskState::Waiting,
        }
    }

    /// Until cancellation completes the replacement has no card of its own.
    pub(super) fn pending_id(&self) -> &NonEmptyText {
        self.retiring.as_ref().unwrap_or(&self.ask_id)
    }

    /// An identical action alone cannot distinguish two calls or changed authorization.
    fn is_same_call(&self, other: &Self) -> bool {
        !self.withdrawal.is_cancelled()
            && self.session_id == other.session_id
            && self.tool_call_id == other.tool_call_id
            && self.correction_of == other.correction_of
            && self.edit_follow_up == other.edit_follow_up
            && self.action == other.action
            && self.input_digest.is_some()
            && self.input_digest == other.input_digest
            && self.mcp_tool == other.mcp_tool
            && self.command_rule == other.command_rule
            && self.rule_scopes == other.rule_scopes
            && self.is_provider_flagged == other.is_provider_flagged
            && self.is_asked_by_rule == other.is_asked_by_rule
    }

    /// Start delivery and save the optional answer for later replay checks.
    pub(super) fn record_answer(
        &mut self,
        answer: Option<Box<ProviderPermissionAnswer>>,
        grant: Option<ApprovalRequestId>,
    ) {
        self.state = HeldAskState::Answered {
            answer,
            grant,
            delivery: AnswerDelivery::Sending,
        };
    }

    /// An identical redelivery can take a saved decision, never a second grant.
    /// A fresh check owns automatic rule answers and any changed authorization.
    pub(super) async fn replay(
        self,
        ask: &ProviderPermissionAsk,
        hold: Option<&RuleWriteHold<'_>>,
    ) -> Result<
        Option<(Box<ProviderPermissionAnswer>, Option<ApprovalRequestId>)>,
        PermissionAskError,
    > {
        let HeldAskState::Answered {
            answer: Some(answer),
            grant,
            delivery: AnswerDelivery::Sent,
        } = self.state
        else {
            return Ok(None);
        };
        // A new delivery cannot steer or rewrite a call a second time. Only a known
        // unsent correction can reclaim its card through the retry path.
        if !allows_replay(ask)
            || matches!(
                answer.as_ref(),
                ProviderPermissionAnswer::Allow {
                    correction: Some(_),
                    ..
                }
            )
        {
            return Ok(None);
        }
        if let Some(hold) = hold
            && matches!(answer.as_ref(), ProviderPermissionAnswer::Allow { .. })
            && hold.blocks_network(ask.session_id, &ask.action).await?
        {
            // Let the permission check deliver the current policy decision.
            return Ok(None);
        }
        if let Some(id) = grant {
            let Some(hold) = hold else {
                return Ok(None);
            };
            if !hold.permits_replay(ask.session_id, id).await? {
                return Ok(None);
            }
        }
        Ok(Some((answer, grant)))
    }
}

impl PermissionAsks {
    /// Reserve a replacement before withdrawing the old card. While checking a
    /// possible duplicate, the original admission continues to own the call.
    pub(super) async fn admit(
        &self,
        ask: &ProviderPermissionAsk,
        key: &(RunId, String),
        mut incoming: HeldAsk,
    ) -> Result<Option<Admission>, PermissionAskError> {
        let id = incoming.ask_id.clone();
        let mut observed: Option<(CancellationToken, Result<RunProvider, PermissionAskError>)> =
            None;
        let (previous, same_call, retiring, binding) = loop {
            let checking = {
                let mut held = self.lock_held();
                let other = held.get(key);
                let same_call = other.is_some_and(|old| old.is_same_call(&incoming));
                let binding = if let Some((token, read)) = observed {
                    if token.is_cancelled() {
                        return Ok(None);
                    }
                    match (read, other) {
                        (Ok(provider), Some(old)) if old.provider.as_ref() == Some(&provider) => {
                            return Ok(None);
                        }
                        // Never replace an in-flight or delivered answer with a blind refusal.
                        (Err(error), Some(old))
                            if matches!(old.state, HeldAskState::Answered { .. }) =>
                        {
                            return Err(error);
                        }
                        (read, _) => Some(read),
                    }
                } else {
                    None
                };
                if let Some(old) = other
                    && same_call
                    && matches!(
                        old.state,
                        HeldAskState::Waiting
                            | HeldAskState::Answered {
                                delivery: AnswerDelivery::Sending,
                                ..
                            }
                    )
                    && binding.is_none()
                {
                    // The first admission still owns recovery or an unsent answer.
                    // Share its initial binding read until there is a binding to compare.
                    if old.provider.is_none() {
                        return Ok(None);
                    }
                    old.withdrawal.clone()
                } else {
                    if let Some(old) = other {
                        old.withdrawal.cancel();
                        if matches!(old.state, HeldAskState::Waiting) {
                            incoming.retiring = Some(old.pending_id().clone());
                        }
                    }
                    let retiring = incoming.retiring.clone();
                    break (
                        held.insert(key.clone(), incoming),
                        same_call,
                        retiring,
                        binding,
                    );
                }
            };
            observed = Some((
                checking,
                self.read_provider(ask.run_id, ask.session_id, false).await,
            ));
        };
        let binding = match binding {
            Some(binding) => binding,
            None => self.read_provider(ask.run_id, ask.session_id, false).await,
        };
        let same_call = {
            let mut held = self.lock_held();
            let Some(current) = held.get_mut(key).filter(|current| current.ask_id == id) else {
                return Ok(None);
            };
            current.provider = binding.as_ref().ok().cloned();
            same_call
                && previous
                    .as_ref()
                    .is_some_and(|old| old.provider == current.provider)
        };
        if let Some(retiring) = retiring
            && let Err(error) = self.cancel_previous(key, &id, retiring).await
        {
            return Err(self.refuse_unchecked(ask, &id, error).await);
        }
        if let Err(error) = binding {
            return Err(self.refuse_unchecked(ask, &id, error).await);
        }
        Ok(Some(Admission {
            previous,
            same_call,
        }))
    }

    // A racing replacement inherits the outstanding cancellation. Only its
    // own completion can release the reservation on the old card.
    async fn cancel_previous(
        &self,
        key: &(RunId, String),
        admission: &NonEmptyText,
        previous: NonEmptyText,
    ) -> Result<(), PermissionAskError> {
        self.cancel_card(key.0, previous).await?;
        if let Some(current) = self.lock_held().get_mut(key)
            && current.ask_id == *admission
        {
            current.retiring = None;
        }
        Ok(())
    }

    /// Reattach the oldest unheld card or consume one committed orphaned answer.
    /// The same lock as resolve protects the pending-to-orphan transition.
    pub(super) async fn recover_card(
        &self,
        ask: &ProviderPermissionAsk,
        key: &(RunId, String),
        admission: &NonEmptyText,
        digest: Option<Sha256Hex>,
    ) -> Result<Option<StoredApprovalRequest>, PermissionAskError> {
        let call_id = card_tool_call_id(ask);
        if call_id.is_none() && digest.is_none() {
            return Ok(None);
        }
        let approvals = &self.deps.approvals;
        let pending = approvals
            .read_pending_call_requests(ask.run_id, call_id.clone(), digest.clone())
            .await?;
        for card in pending {
            let Some(id) = &card.ask_id else { continue };
            let same_action = matches_action(&card, ask);
            if !same_action && (call_id.is_none() || card.tool_call_id != call_id) {
                continue;
            }
            let _settling = approvals
                .settlements
                .acquire(card.approval_request_id)
                .await;
            if !approvals
                .read_request(card.approval_request_id)
                .await?
                .is_some_and(|current| current.state == ApprovalState::Pending)
                || !self.can_attach(key, admission, id)
            {
                continue;
            }
            if !same_action || !matches_offer(&card, ask, digest.as_ref()) {
                // Claim the stale card while its settlement is locked. A withdrawn
                // delivery cannot cancel it after another call has taken its place.
                {
                    let mut held = self.lock_held();
                    let Some(current) = held.get_mut(key).filter(|current| {
                        current.ask_id == *admission && !current.withdrawal.is_cancelled()
                    }) else {
                        return Ok(None);
                    };
                    current.retiring = Some(id.clone());
                }
                self.cancel_previous(key, admission, id.clone()).await?;
                return Ok(None);
            }
            if self.attach(key, admission, id) {
                return Ok(Some(card));
            }
        }
        let Some(digest) = digest else {
            return Ok(None);
        };
        let orphans = approvals.orphaned_answers();
        for card in orphans
            .read_call_requests(ask.run_id, digest.clone())
            .await?
        {
            let Some(id) = &card.ask_id else { continue };
            if !matches_action(&card, ask) {
                continue;
            }
            let _settling = approvals
                .settlements
                .acquire(card.approval_request_id)
                .await;
            if !self.can_attach(key, admission, id)
                || !orphans.claim_call(card.approval_request_id).await?
            {
                continue;
            }
            if !matches_offer(&card, ask, Some(&digest)) || !self.attach(key, admission, id) {
                return Ok(None);
            }
            return Ok(Some(card));
        }
        Ok(None)
    }

    fn can_attach(
        &self,
        key: &(RunId, String),
        admission: &NonEmptyText,
        id: &NonEmptyText,
    ) -> bool {
        let held = self.lock_held();
        held.get(key)
            .is_some_and(|ask| ask.ask_id == *admission && !ask.withdrawal.is_cancelled())
            && !held.values().any(|other| other.pending_id() == id)
    }

    /// Change only the card identity of the delivery that started recovery.
    pub(super) fn attach(
        &self,
        key: &(RunId, String),
        admission: &NonEmptyText,
        id: &NonEmptyText,
    ) -> bool {
        let mut held = self.lock_held();
        let Some(current) = held.get_mut(key) else {
            return false;
        };
        if current.ask_id != *admission || current.withdrawal.is_cancelled() {
            return false;
        }
        current.ask_id.clone_from(id);
        true
    }
}

fn matches_action(card: &StoredApprovalRequest, ask: &ProviderPermissionAsk) -> bool {
    card.session_id == ask.session_id
        && card.resource_descriptor.action.as_ref() == Some(&ask.action)
        && card.resource_descriptor.tool_server.as_ref() == tool_binding(ask)
}

fn matches_offer(
    card: &StoredApprovalRequest,
    ask: &ProviderPermissionAsk,
    digest: Option<&Sha256Hex>,
) -> bool {
    allows_replay(ask)
        && card.input_digest.as_ref() == digest
        && (digest.is_some() || ask.mcp_tool.is_none())
        && ask.edit_follow_up == card.resource_descriptor.edit_follow_up
        && ask.command_rule == card.resource_descriptor.command_rule
        && (!card.standing_allow_offered || !ask.rule_scopes.is_empty())
        && (!card.project_scope_offered || ask.rule_scopes.contains(&RememberedScopeKind::Project))
        && card
            .asked_scope()
            .is_none_or(|scope| ask.rule_scopes.contains(&scope.kind))
}
