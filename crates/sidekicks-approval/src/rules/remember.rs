//! Commit a daemon rule with its answer and a provider rule once the driver has kept it.

use sidekicks_contracts::approval::events::ApprovalRuleRememberedPayload;
use sidekicks_contracts::approval::{InvalidationTrigger, RememberedScope};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_provider::port::permission_ask::ProviderAnswerRule;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};

use super::{
    ApprovalRuleError, ApprovalRules, KeptRule, RuleRow, RuleWriteHold, SELECT_RULES_IN_FORCE_SQL,
    kept_rule_of, read_rule, revoked_payload, rule_id_of,
};
use crate::ask_description::rule_action;
use crate::store::{StoredApprovalRequest, remembered_scope_statement};

impl RuleWriteHold<'_> {
    /// Drafts the daemon's rule and any replacements in the answer's own write. Fails as a read
    /// or draft fails, leaving the card pending for a retry or server removal.
    pub(crate) async fn daemon_rule_appends(
        &self,
        request: &StoredApprovalRequest,
        scope: &RememberedScope,
    ) -> Result<Vec<(SessionEventDraft, SessionEventLinkage)>, ApprovalRuleError> {
        let mut appends = vec![self.rules.remembered_append(request, scope)?];
        for row in self.rules.replaced_rules(request, scope).await? {
            let payload = revoked_payload(&row, InvalidationTrigger::Explicit, Some(request));
            let draft = SessionEventDraft::new(payload, SessionEvent::ApprovalRuleRevoked)?;
            appends.push((draft, SessionEventLinkage::default()));
        }
        Ok(appends)
    }
}

impl ApprovalRules {
    /// Records a rule its provider kept, then revokes any rules it replaces. A failed record
    /// takes the rule back out of the provider.
    pub(crate) async fn record(
        &self,
        hold: RuleWriteHold<'_>,
        request: &StoredApprovalRequest,
        made: &ProviderAnswerRule,
    ) -> Result<(), ApprovalRuleError> {
        let scope = request
            .asked_scope()
            .expect("a provider rule came from the stored answer");
        let record = async {
            let rule_id = rule_id_of(request.approval_request_id);
            if self
                .read(move |connection| read_rule(connection, rule_id))
                .await?
                .is_some()
            {
                return Ok(Vec::new());
            }
            let replaced = self.replaced_rules(request, scope).await?;
            let (draft, linkage) = self.remembered_append(request, scope)?;
            self.events.append(draft, linkage).await?;
            Ok::<_, ApprovalRuleError>(replaced)
        };
        let replaced_rows = match record.await {
            Ok(rows) => rows,
            Err(failure) => {
                return Err(self
                    .take_back_unrecorded(
                        &hold,
                        request.session_id,
                        &KeptRule {
                            rule: made.rule.clone(),
                            category: request.category,
                        },
                        failure,
                    )
                    .await);
            }
        };
        let mut replaced = Vec::with_capacity(replaced_rows.len());
        for row in replaced_rows {
            let replaced_rule = kept_rule_of(&row);
            // Repeating a prefix grant can leave the existing line in place. Revoking that
            // line here would also take the newly recorded grant out of the project file.
            if replaced_rule.rule != made.rule {
                self.remove_from_project_files(&hold, row.session_id, &replaced_rule)
                    .await?;
            }
            let payload = revoked_payload(&row, InvalidationTrigger::Explicit, Some(request));
            self.record_revoked(&hold, payload).await?;
            replaced.push(replaced_rule);
        }
        self.hand_out_rules(&hold, request.session_id, &replaced)
            .await
    }

    async fn replaced_rules(
        &self,
        request: &StoredApprovalRequest,
        scope: &RememberedScope,
    ) -> Result<Vec<RuleRow>, ApprovalRuleError> {
        let action = rule_action(
            request
                .resource_descriptor
                .action
                .as_ref()
                .ok_or(ApprovalRuleError::MissingAction)?,
        );
        let rules = self
            .read_rule_rows(&SELECT_RULES_IN_FORCE_SQL, request.session_id)
            .await?;
        Ok(rules
            .into_iter()
            .filter(|row| {
                row.is_daemon_kept == request.ask_id.is_none()
                    && row.remembered_scope.kind == scope.kind
                    && row.action == action
                    && row.command_rule.as_ref().map(std::mem::discriminant)
                        == request
                            .resource_descriptor
                            .command_rule
                            .as_ref()
                            .map(std::mem::discriminant)
                    && row.remembered_scope.pattern == scope.pattern
                    && row.tool_server == request.resource_descriptor.tool_server
            })
            .collect())
    }

    fn remembered_append(
        &self,
        request: &StoredApprovalRequest,
        scope: &RememberedScope,
    ) -> Result<(SessionEventDraft, SessionEventLinkage), ApprovalRuleError> {
        let payload = ApprovalRuleRememberedPayload {
            session_id: request.session_id,
            holder: request.holder.clone(),
            approval_request_id: request.approval_request_id,
            category: request.category,
            scope: request.scope.clone(),
            machine_id: self.machine_id.clone(),
            rule_id: rule_id_of(request.approval_request_id),
            remembered_scope: scope.clone(),
        };
        let draft = SessionEventDraft::new(payload, SessionEvent::ApprovalRuleRemembered)?;
        let linkage = SessionEventLinkage {
            transactional_prelude: vec![remembered_scope_statement(
                &request.approval_request_id,
                scope,
            )],
            ..SessionEventLinkage::default()
        };
        Ok((draft, linkage))
    }
}
