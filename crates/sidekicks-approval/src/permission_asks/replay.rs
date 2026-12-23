//! Reattach calls to pending cards and consume orphaned answers after a restart.

use sidekicks_contracts::approval::RememberedScopeKind;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::port::permission_ask::{ProviderPermissionAnswer, ProviderPermissionAsk};
use tokio_util::sync::CancellationToken;

use super::{HeldAsk, HeldAskState, PermissionAskError, PermissionAsks};
use crate::ask_description::{allows_replay, tool_binding};
use crate::permission_check::card_tool_call_id;
use crate::store::StoredApprovalRequest;

/// Recheck remembered MCP grants against the current rules, including any revoke.
pub(super) fn can_replay(ask: &ProviderPermissionAsk, answer: &ProviderPermissionAnswer) -> bool {
    allows_replay(ask)
        && (ask.mcp_tool.is_none()
            || matches!(
                answer,
                ProviderPermissionAnswer::Allow {
                    made_rule: None,
                    answered_by_rule: None,
                    ..
                } | ProviderPermissionAnswer::Refuse {
                    made_rule: None,
                    ..
                }
            ))
}

impl HeldAsk {
    /// Captures the identity and rule offer of this delivery.
    pub(super) fn waiting(
        ask: &ProviderPermissionAsk,
        ask_id: NonEmptyText,
        input_digest: Option<Sha256Hex>,
    ) -> Self {
        let can_remember = !ask.rule_scopes.is_empty() && allows_replay(ask);
        Self {
            session_id: ask.session_id,
            ask_id,
            action: ask.action.clone(),
            input_digest,
            mcp_tool: ask.mcp_tool.clone().map(Box::new),
            can_remember,
            command_rule: ask.command_rule.clone(),
            can_remember_project: can_remember
                && ask.rule_scopes.contains(&RememberedScopeKind::Project),
            withdrawal: CancellationToken::new(),
            state: HeldAskState::Waiting,
        }
    }

    /// A provider may reuse an id with changed arguments, binding or approval requirements.
    pub(super) fn is_same_call(&self, other: &Self) -> bool {
        self.action == other.action
            && self.matches_input(other.input_digest.as_ref())
            && self.mcp_tool == other.mcp_tool
            && self.command_rule == other.command_rule
            && self.can_remember == other.can_remember
            && self.can_remember_project == other.can_remember_project
    }

    fn matches_input(&self, digest: Option<&Sha256Hex>) -> bool {
        self.input_digest.as_ref() == digest && (digest.is_some() || self.mcp_tool.is_none())
    }
}

impl PermissionAsks {
    /// Reattaches to a pending card by tool call or input digest. A new policy that invalidates
    /// the old prompt withdraws it before the fresh check.
    pub(super) async fn hold_pending_card(
        &self,
        ask: &ProviderPermissionAsk,
        key: &(RunId, String),
        input_digest: Option<Sha256Hex>,
    ) -> Result<bool, PermissionAskError> {
        let tool_call_id = card_tool_call_id(ask);
        if tool_call_id.is_none() && input_digest.is_none() {
            return Ok(false);
        }
        let cards = self
            .deps
            .approvals
            .read_pending_call_requests(ask.run_id, tool_call_id, input_digest.clone())
            .await?;
        let stale = {
            let mut held = self.lock_held();
            if held.contains_key(key) {
                return Ok(false);
            }
            let Some(card) = cards.into_iter().find(|stored| {
                stored
                    .ask_id
                    .as_ref()
                    .is_some_and(|ask_id| !held.values().any(|other| other.ask_id == *ask_id))
                    && stored.resource_descriptor.action.as_ref() == Some(&ask.action)
                    && stored.resource_descriptor.tool_server.as_ref() == tool_binding(ask)
            }) else {
                return Ok(false);
            };
            let waiting = HeldAsk::waiting(
                ask,
                card.ask_id.expect("only provider asks match"),
                input_digest,
            );
            if waiting.matches_input(card.input_digest.as_ref())
                && waiting.command_rule == card.resource_descriptor.command_rule
                && allows_replay(ask)
                && (!card.standing_allow_offered || waiting.can_remember)
                && (!card.project_scope_offered || waiting.can_remember_project)
            {
                held.insert(key.clone(), waiting);
                return Ok(true);
            }
            card.approval_request_id
        };
        self.deps.approvals.withdraw(stale).await?;
        Ok(false)
    }

    /// Claims the oldest matching orphaned answer once, discarding it if this delivery
    /// no longer permits the answer.
    pub(super) async fn claim_orphaned_card(
        &self,
        ask: &ProviderPermissionAsk,
        key: &(RunId, String),
        input_digest: Option<Sha256Hex>,
    ) -> Result<Option<(StoredApprovalRequest, NonEmptyText)>, PermissionAskError> {
        let Some(input_digest) = input_digest else {
            return Ok(None);
        };
        let orphaned_answers = self.deps.approvals.orphaned_answers();
        for card in orphaned_answers
            .read_call_requests(ask.run_id, input_digest)
            .await?
        {
            let Some(ask_id) = card.ask_id.clone() else {
                continue;
            };
            if card.resource_descriptor.action.as_ref() != Some(&ask.action)
                || card.resource_descriptor.tool_server.as_ref() != tool_binding(ask)
            {
                continue;
            }
            let is_delivered = self.lock_held().contains_key(key);
            if is_delivered {
                return Ok(None);
            }
            if !orphaned_answers
                .claim_call(card.approval_request_id)
                .await?
            {
                continue;
            }
            if !allows_replay(ask)
                || ask.command_rule != card.resource_descriptor.command_rule
                || card
                    .asked_scope()
                    .is_some_and(|scope| !ask.rule_scopes.contains(&scope.kind))
            {
                return Ok(None);
            }
            self.lock_held().entry(key.clone()).or_insert_with(|| {
                HeldAsk::waiting(ask, ask_id.clone(), card.input_digest.clone())
            });
            return Ok(Some((card, ask_id)));
        }
        Ok(None)
    }
}
