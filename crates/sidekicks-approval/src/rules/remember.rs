//! Commit a daemon rule with its answer and a provider rule once the driver has kept it.

use std::borrow::Cow;
use std::slice;
use std::sync::LazyLock;

use sidekicks_contracts::approval::events::ApprovalRuleRememberedPayload;
use sidekicks_contracts::approval::{
    ApprovalRequestId, ApprovalRuleSaveFailure, InvalidationTrigger, RememberedRuleSense,
    RememberedScope, RememberedScopeKind,
};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_policy::destructive_git::covers_destructive_git;
use sidekicks_provider::driver::session_control::RevokedRule;
use sidekicks_provider::port::permission_ask::{ProviderAnswerRule, ProviderAskAction};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};

use super::provider::finish_changes;
use super::{
    ApprovalRuleError, ApprovalRules, RuleRow, RuleWriteHold, SELECT_RULES_IN_FORCE_SQL,
    provider_rule, read_rule, revoked_payload, revoked_rule_of, rule_id_of, rule_over,
};
use crate::ask_description::rule_action;
use crate::store::{StoredApprovalRequest, remembered_scope_statement};

static RECORD_GRANT_ORIGIN: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO approval_rule_origins (rule_id, session_id, project_id)
     VALUES (@rule, @session, CASE WHEN @kind = '{}' THEN {} END)",
        <&'static str>::from(RememberedScopeKind::Project),
        super::session_project_sql("@session")
    )
});

impl RuleWriteHold<'_> {
    /// A network block can be made in another session while a card waits.
    /// Reuse the provider check's lookup under the same hold as delivery.
    pub(crate) async fn blocks_network(
        &self,
        session_id: SessionId,
        action: &ProviderAskAction,
    ) -> Result<bool, ApprovalRuleError> {
        let ProviderAskAction::Network { host, .. } = action else {
            return Ok(false);
        };
        Ok(self
            .rules
            .find_rule(session_id, rule_action(action), host, None, false)
            .await?
            .is_some_and(|rule| rule.sense == RememberedRuleSense::Block))
    }

    /// Check the original grant and any overriding block in the same snapshot.
    /// The caller keeps this hold through delivery.
    pub(crate) async fn permits_replay(
        &self,
        session_id: SessionId,
        request_id: ApprovalRequestId,
    ) -> Result<bool, ApprovalRuleError> {
        let mut rows = self
            .rules
            .read_rule_rows(&SELECT_RULES_IN_FORCE_SQL, session_id)
            .await?;
        rows.retain(|row| row.provider_run.is_some());
        let rule_id = rule_id_of(request_id);
        let Some(original) = rows.iter().find(|row| row.rule_id == rule_id) else {
            return Ok(false);
        };
        Ok(rule_over(
            &rows,
            original.action,
            original.remembered_scope.pattern.as_str(),
            original.tool_server.as_ref(),
        )
        .is_some_and(|effective| effective.rule_id == original.rule_id))
    }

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
            if let Some(statement) = self
                .local_revocation(&row, &payload, &WireInstant::now())
                .await?
            {
                appends[0].1.transactional_prelude.push(statement);
            } else {
                let draft = SessionEventDraft::new(payload, SessionEvent::ApprovalRuleRevoked)?;
                appends.push((draft, SessionEventLinkage::default()));
            }
        }
        Ok(appends)
    }
}

impl ApprovalRuleError {
    /// Distinguish a failed append from cleanup after the new rule was committed.
    pub(crate) fn record_failure(&self, made: &ProviderAnswerRule) -> ApprovalRuleSaveFailure {
        let Self::NotRecorded(failures) = self else {
            return ApprovalRuleSaveFailure::UpdateFailed;
        };
        // A refresh can succeed without evicting a native session grant. Only
        // permissions withheld from the provider are known not to persist.
        if !covers_destructive_git(&made.rule) || !failures.cleanup_failures().is_empty() {
            ApprovalRuleSaveFailure::RollbackFailed
        } else {
            ApprovalRuleSaveFailure::RecordingFailed
        }
    }
}

impl ApprovalRules {
    /// Prepare the provider grant from the accepted card and current project membership.
    /// Fails if the project cannot be read.
    pub(crate) async fn answer_rule(
        &self,
        stored: &StoredApprovalRequest,
    ) -> Result<Option<ProviderAnswerRule>, ApprovalRuleError> {
        let Some(scope) = stored.asked_scope() else {
            return Ok(None);
        };
        let descriptor = &stored.resource_descriptor;
        let action = descriptor
            .action
            .as_ref()
            .ok_or(ApprovalRuleError::MissingAction)?;
        let subject = descriptor
            .tool_name
            .as_ref()
            .filter(|_| descriptor.tool_server.is_some())
            .map_or_else(|| scope.pattern.as_str(), |name| name.as_str());
        let rule = provider_rule(
            scope,
            rule_action(action),
            subject,
            descriptor.command_rule.as_ref(),
        );
        let (project_folders, project_sessions) =
            if scope.kind == RememberedScopeKind::Project && !covers_destructive_git(&rule) {
                tokio::try_join!(
                    self.read_project_folders(stored.session_id, None),
                    self.read_project_sessions(stored.session_id, None),
                )?
            } else {
                (Vec::new(), Vec::new())
            };
        Ok(Some(ProviderAnswerRule {
            rule,
            project_folders,
            project_sessions,
        }))
    }

    /// Records a rule its provider kept, then revokes any rules it replaces. If the
    /// record fails, restore live permissions and report any remaining uncertainty.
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
                // Files may predate this answer. Restore the committed permissions
                // without deleting an entry of uncertain origin.
                let cleanup = if covers_destructive_git(&made.rule) {
                    Vec::new()
                } else {
                    let reached = match made.rule.kind {
                        RememberedScopeKind::Project => made.project_sessions.as_slice(),
                        RememberedScopeKind::Session => slice::from_ref(&request.session_id),
                    };
                    let revoked = RevokedRule {
                        rule: made.rule.clone(),
                        category: request.category,
                    };
                    self.refresh_sessions(&hold, reached, Some(&revoked)).await
                };
                return Err(ApprovalRuleError::NotRecorded(Box::new(
                    CleanupFailures::new(failure, cleanup, "recording the rule"),
                )));
            }
        };
        let mut failures = Vec::new();
        let mut revoked = None;
        for row in replaced_rows {
            let old = revoked_rule_of(&row);
            // A repeated grant can reuse the old line. Removing it here would
            // also take the new grant out of the file.
            let repeated_by = request.holder.run_id().filter(|_| old.rule == made.rule);
            match hold.retire(&row, &old, Some(request), repeated_by).await {
                Ok(_) if !covers_destructive_git(&old.rule) => revoked = Some(old),
                Ok(_) => {}
                Err(error) => failures.push(error),
            }
        }
        // The new record stands even if an old one could not be retired. Send the
        // final rules once, attributing a launch-held deny to its actual revoke.
        if (revoked.is_some()
            || (made.rule.kind == RememberedScopeKind::Project
                && !covers_destructive_git(&made.rule)))
            && let Err(error) = self
                .refresh_after_change(
                    &hold,
                    request.session_id,
                    Some(rule_id_of(request.approval_request_id)),
                    made.rule.kind,
                    revoked,
                )
                .await
        {
            failures.push(error);
        }
        finish_changes(failures)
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
                row.provider_run.is_none() == request.ask_id.is_none()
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
        let origin = WriteStatement {
            sql: Cow::Borrowed(RECORD_GRANT_ORIGIN.as_str()),
            bindings: StatementBindings::Named(vec![
                text_binding("@session", request.session_id.text().as_str()),
                text_binding("@rule", request.approval_request_id.text().as_str()),
                text_binding("@kind", <&'static str>::from(scope.kind)),
            ]),
            expected_row_count: Some(1),
        };
        let linkage = SessionEventLinkage {
            transactional_prelude: vec![
                remembered_scope_statement(&request.approval_request_id, scope),
                origin,
            ],
            ..SessionEventLinkage::default()
        };
        Ok((draft, linkage))
    }
}
