//! Remove project files through the grant's own run. After the record commits, refresh
//! the affected sessions independently, including any whose lead has since changed.

use futures::future::join_all;
use sidekicks_contracts::approval::{RememberedRuleId, RememberedScopeKind};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_policy::destructive_git::covers_destructive_git;
use sidekicks_provider::driver::session_control::{RefreshRulesParams, RevokedRule};
use sidekicks_std::cleanup_failures::CleanupFailures;

use super::{
    ApprovalRuleError, ApprovalRules, ProviderRuleChange, RuleRow, RuleWriteHold,
    SELECT_OWN_RULES_SQL, WithdrawnProjectRules, is_project_rule, revoked_rule_of,
};

impl ApprovalRules {
    /// Remove the purged session's provider rules from the project files. Return the
    /// other sessions to refresh only after the purge has deleted the records.
    /// Fails on a read or file edit, before the purge.
    pub async fn withdraw_project_rules(
        &self,
        session_id: SessionId,
    ) -> Result<WithdrawnProjectRules, ApprovalRuleError> {
        let hold = self.hold_write().await;
        let own = self
            .read_rule_rows(&SELECT_OWN_RULES_SQL, session_id)
            .await?;
        let mut rules = Vec::new();
        for row in own
            .iter()
            .filter(|row| row.provider_run.is_some() && is_project_rule(row))
        {
            let revoked = revoked_rule_of(row);
            if !covers_destructive_git(&revoked.rule) {
                self.remove_from_project_files(&hold, row, &revoked, None)
                    .await?;
                let sessions = self
                    .read_project_sessions(session_id, Some(row.rule_id))
                    .await?
                    .into_iter()
                    .filter(|id| *id != session_id)
                    .collect();
                rules.push((revoked, sessions));
            }
        }
        Ok(WithdrawnProjectRules { rules })
    }

    /// Apply the committed purge to all peers. Reports each failure after all sessions
    /// have had the chance to drop every withdrawn rule.
    pub async fn hand_out_after_purge(
        &self,
        withdrawn: WithdrawnProjectRules,
    ) -> Result<(), ApprovalRuleError> {
        let hold = self.hold_write().await;
        let mut failures = Vec::new();
        for (rule, other_sessions) in withdrawn.rules {
            failures.extend(
                self.refresh_sessions(&hold, &other_sessions, Some(&rule))
                    .await,
            );
        }
        finish_changes(failures)
    }

    // Only provider cards wrote a file. An identical entry on a daemon card or a
    // withheld grant belongs to someone else.
    pub(super) async fn remove_from_project_files(
        &self,
        _hold: &RuleWriteHold<'_>,
        row: &RuleRow,
        revoked: &RevokedRule,
        repeated_by: Option<RunId>,
    ) -> Result<(), ApprovalRuleError> {
        let Some(run_id) = row.provider_run else {
            return Ok(());
        };
        if !is_project_rule(row) || covers_destructive_git(&revoked.rule) {
            return Ok(());
        }
        let folders = self
            .read_project_folders(row.session_id, Some(row.rule_id))
            .await?;
        if folders.is_empty() {
            return Ok(());
        }
        (self.change_provider_rules)(ProviderRuleChange::Remove {
            run_id,
            session_id: row.session_id,
            rule: revoked.rule.clone(),
            folders,
            repeated_by,
        })
        .await
        .map_err(ApprovalRuleError::Provider)
    }

    // Take the project's membership after the change. A session opened during the
    // provider's file write may have read the previous record.
    pub(super) async fn refresh_after_change(
        &self,
        hold: &RuleWriteHold<'_>,
        session_id: SessionId,
        grant: Option<RememberedRuleId>,
        kind: RememberedScopeKind,
        revoked: Option<RevokedRule>,
    ) -> Result<(), ApprovalRuleError> {
        let reached = match kind {
            RememberedScopeKind::Project => self.read_project_sessions(session_id, grant).await?,
            RememberedScopeKind::Session => vec![session_id],
        };
        finish_changes(
            self.refresh_sessions(hold, &reached, revoked.as_ref())
                .await,
        )
    }

    pub(super) async fn refresh_sessions(
        &self,
        _hold: &RuleWriteHold<'_>,
        reached: &[SessionId],
        revoked: Option<&RevokedRule>,
    ) -> Vec<ApprovalRuleError> {
        let sends = reached.iter().copied().map(|session_id| {
            self.refresh_session(RefreshRulesParams {
                session_id,
                revoked: revoked.cloned(),
            })
        });
        join_all(sends)
            .await
            .into_iter()
            .filter_map(Result::err)
            .collect()
    }

    pub(super) async fn refresh_session(
        &self,
        params: RefreshRulesParams,
    ) -> Result<(), ApprovalRuleError> {
        let session_id = params.session_id;
        (self.change_provider_rules)(ProviderRuleChange::Refresh(params))
            .await
            .map_err(|source| ApprovalRuleError::Refresh { session_id, source })
    }
}

// The record already stands. Keep the first failure and every later one.
pub(super) fn finish_changes(failures: Vec<ApprovalRuleError>) -> Result<(), ApprovalRuleError> {
    let mut failures = failures.into_iter();
    if let Some(first) = failures.next() {
        return Err(ApprovalRuleError::Update(Box::new(CleanupFailures::new(
            first,
            failures.collect(),
            "applying the recorded permissions",
        ))));
    }
    Ok(())
}
