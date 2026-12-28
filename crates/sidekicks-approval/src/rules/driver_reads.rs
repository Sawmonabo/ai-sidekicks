//! What a driver reads of the rules: the rules in force on a session, which it hands its
//! provider, and the revoked rule a provider that cannot drop one itself holds the next call on.

use std::error::Error;
use std::sync::LazyLock;

use futures::future::BoxFuture;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_policy::destructive_git::covers_destructive_git;
use sidekicks_policy::shell_commands::ShellLineReading;
use sidekicks_provider::port::permission_ask::{McpToolAsk, ProviderAskAction};
use sidekicks_provider::port::session_rules::{RecordedTool, SessionRuleCheck, SessionRulePort};

use super::{
    APPLICABLE_RULES_SQL, ApprovalRuleError, ApprovalRules, NOT_REVOKED_SQL, RuleRow,
    SELECT_RULES_IN_FORCE_SQL, provider_rule_of, provider_subject, query_rule_rows, rule_over,
};
use crate::ask_description::{action_subject, read_command_line, rule_action};

// The rules made in a session and revoked since, oldest first.
static SELECT_REVOKED_IN_SESSION_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{}
    AND remembered.session_id = @session_id
    AND NOT {}
  ORDER BY remembered.occurred_at, remembered.sequence",
        *APPLICABLE_RULES_SQL, *NOT_REVOKED_SQL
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
                .filter(|row| row.provider_run.is_some())
                .map(provider_rule_of)
                .filter(|rule| !covers_destructive_git(rule))
                .collect())
        })
    }

    fn check_rule(
        &self,
        session_id: SessionId,
        action: ProviderAskAction,
        mcp_tool: Option<McpToolAsk>,
    ) -> BoxFuture<'_, Result<SessionRuleCheck, Box<dyn Error + Send + Sync>>> {
        Box::pin(async move {
            let kind = rule_action(&action);
            let words = read_command_line(&self.shell_lines, &action, |_, reading| {
                reading.and_then(ShellLineReading::plain_command_words)
            })
            .await
            .map_err(ApprovalRuleError::from)?;
            let Some(subject) = action_subject(&action) else {
                return Ok(SessionRuleCheck::Continue);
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
                        rows.into_iter()
                            .filter(|row| row.provider_run.is_some())
                            .collect()
                    };
                    Ok((provider_kept(in_force), provider_kept(revoked)))
                })
                .await?;
            // A provider can retain a grant by spelling after the effective binding changes.
            let matches = |row: &RuleRow| {
                row.action == kind
                    && (provider_subject(row) == subject
                        || words
                            .as_deref()
                            .is_some_and(|words| provider_rule_of(row).matches_command(words)))
                    && !covers_destructive_git(&provider_rule_of(row))
            };
            let has_server_grant = || {
                in_force
                    .iter()
                    .chain(&revoked)
                    .any(|row| row.tool_server.is_some() && matches(row))
            };
            if let Some(tool) = mcp_tool
                && let Some(binding) = tool.binding.as_ref()
                && let Some(name) = tool.tool_name.as_ref()
            {
                let name = name.as_str();
                return Ok(
                    if rule_over(&in_force, kind, name, Some(binding)).is_none()
                        && (rule_over(&revoked, kind, name, Some(binding)).is_some()
                            || has_server_grant())
                    {
                        SessionRuleCheck::Prompt
                    } else {
                        SessionRuleCheck::Continue
                    },
                );
            }
            // Only use a join made by this session, and never resolve a collision by age.
            if has_server_grant() {
                let mut recorded = in_force.iter().chain(&revoked).filter(|row| matches(row));
                if let Some(first) = recorded.next()
                    && first.session_id == session_id
                    && first.delivered_name.is_some()
                    && let Some(binding) = &first.tool_server
                    && recorded.all(|other| {
                        other.tool_server.as_ref() == Some(binding)
                            && other.remembered_scope.pattern == first.remembered_scope.pattern
                    })
                    && let Ok(name) = sidekicks_contracts::mcp::server::McpToolName::new(
                        first.remembered_scope.pattern.as_str().to_owned(),
                    )
                {
                    return Ok(SessionRuleCheck::Recorded {
                        is_active: rule_over(&in_force, kind, name.as_str(), Some(binding))
                            .is_some(),
                        tool: Box::new(RecordedTool {
                            binding: binding.clone(),
                            name,
                        }),
                    });
                }
                return Ok(SessionRuleCheck::Prompt);
            }
            let has_replacement = in_force
                .iter()
                .any(|row| row.tool_server.is_none() && matches(row));
            Ok(if !has_replacement && revoked.iter().any(matches) {
                SessionRuleCheck::Prompt
            } else {
                SessionRuleCheck::Continue
            })
        })
    }
}
