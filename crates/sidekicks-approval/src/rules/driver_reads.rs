//! What a driver reads of the rules: the rules in force on a session, which it hands its
//! provider, and the revoked rule a provider that cannot drop one itself holds the next call on.

use std::error::Error;
use std::sync::LazyLock;

use futures::future::BoxFuture;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_provider::port::permission_ask::{McpToolAsk, ProviderAskAction};
use sidekicks_provider::port::session_rules::{RevokedRule, SessionRulePort};

use super::{
    ApprovalRuleError, ApprovalRules, NOT_REVOKED_SQL, RULE_SELECT_LIST_SQL, RULE_SOURCE_SQL,
    RuleRow, SELECT_RULES_IN_FORCE_SQL, provider_rule_of, provider_subject, query_rule_rows,
    rule_over, rule_with_subject,
};
use crate::ask_description::{derive_rule_subject, read_command_line};

// The rules made in a session and revoked since, oldest first.
static SELECT_REVOKED_IN_SESSION_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {RULE_SELECT_LIST_SQL} {}
    AND remembered.session_id = @session_id
    AND NOT {}
  ORDER BY remembered.occurred_at, remembered.sequence",
        *RULE_SOURCE_SQL, *NOT_REVOKED_SQL
    )
});

impl SessionRulePort for ApprovalRules {
    fn read_session_rules(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<Vec<ProviderAskRule>, Box<dyn Error + Send + Sync>>> {
        Box::pin(async move {
            let in_force = self
                .read_rule_rows(&SELECT_RULES_IN_FORCE_SQL, session_id)
                .await?;
            Ok(in_force
                .iter()
                .filter(|row| !row.is_daemon_kept)
                .map(provider_rule_of)
                .collect())
        })
    }

    fn find_revoked_rule(
        &self,
        session_id: SessionId,
        action: ProviderAskAction,
        mcp_tool: Option<McpToolAsk>,
    ) -> BoxFuture<'_, Result<Option<RevokedRule>, Box<dyn Error + Send + Sync>>> {
        Box::pin(async move {
            let kind = action.rule_kind();
            let read_action = action.clone();
            let subject = read_command_line(&self.shell_lines, &action, move |_, reading| {
                derive_rule_subject(reading, &read_action)
            })
            .await
            .map_err(ApprovalRuleError::from)?;
            let Some(subject) = subject else {
                return Ok(None);
            };
            let (in_force, revoked) = self
                .read(move |connection| {
                    // One snapshot, so a rule revoked between the two reads is seen once.
                    let snapshot = connection.unchecked_transaction()?;
                    let in_force =
                        query_rule_rows(&snapshot, &SELECT_RULES_IN_FORCE_SQL, session_id)?;
                    let revoked =
                        query_rule_rows(&snapshot, &SELECT_REVOKED_IN_SESSION_SQL, session_id)?;
                    snapshot.commit()?;
                    // The providers hold none of the rules the daemon keeps alone.
                    let provider_kept = |rows: Vec<RuleRow>| -> Vec<RuleRow> {
                        rows.into_iter().filter(|row| !row.is_daemon_kept).collect()
                    };
                    Ok((provider_kept(in_force), provider_kept(revoked)))
                })
                .await?;
            if let Some(tool) = mcp_tool
                && let Some(binding) = tool.binding.as_ref()
            {
                let name = tool
                    .tool_name
                    .as_ref()
                    .map_or(subject.as_str(), |name| name.as_str());
                return Ok(
                    if rule_over(&in_force, kind, name, Some(binding)).is_some() {
                        None
                    } else {
                        rule_over(&revoked, kind, name, Some(binding)).map(revoked_rule)
                    },
                );
            }
            // Before an item starts, a hook may supply only its model-visible name. Match
            // the exact spelling on the original ask, including after a daemon restart.
            let matches = |row: &RuleRow| row.action == kind && provider_subject(row) == subject;
            Ok(if in_force.iter().any(matches) {
                None
            } else {
                revoked
                    .iter()
                    .rev()
                    .find(|row| matches(row))
                    .map(revoked_rule)
            })
        })
    }
}

fn revoked_rule(row: &RuleRow) -> RevokedRule {
    RevokedRule {
        rule: rule_with_subject(row, row.remembered_scope.pattern.as_str()),
        tool_server: row.tool_server.clone(),
    }
}
