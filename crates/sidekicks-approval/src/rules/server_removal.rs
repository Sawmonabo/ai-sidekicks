//! Ends a binding's asks and rules together with the receipt that removes it.

use std::collections::HashSet;
use std::error::Error;
use std::sync::LazyLock;

use futures::future::BoxFuture;
use sidekicks_contracts::approval::{InvalidationTrigger, RememberedRuleId};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_mcp::errors::McpRefusal;
use sidekicks_mcp::mutation::service::{
    McpProjectRule, McpRemoval, McpRemovalRules, McpRuleRemoval,
};
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::params_and_results::{
    ProviderRequestAnswer, RespondToRequestParams,
};
use sidekicks_provider::driver::session_control::{
    RefreshRulesParams, RevokeRuleParams, RuleFileChange,
};
use sidekicks_provider::port::permission_ask::ProviderPermissionAnswer;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::session::appender::SessionEventDraft;

use super::{
    ApprovalRuleError, NOT_REVOKED_SQL, RULE_SELECT_LIST_SQL, RULE_SOURCE_SQL, RuleRow,
    RuleWriteHold, is_project_rule, provider_rule_of, revoked_payload, revoked_rule_of,
    rule_row_of,
};
use crate::permission_asks::{PermissionAsks, REMOVED_SERVER_REFUSAL};
use crate::refusals::approval_rule_revoke_not_kept;

// Narrow the read by server name. The typed comparison below also checks provider and scope.
static OTHER_PROJECT_GRANTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {RULE_SELECT_LIST_SQL} {}
    AND origin.project_id = (SELECT project_id FROM approval_rule_origins WHERE rule_id=?1)
    AND {}",
        *RULE_SOURCE_SQL, *NOT_REVOKED_SQL
    )
});

static SELECT_SERVER_RULES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {RULE_SELECT_LIST_SQL} {}
    AND json_extract(request.resource_descriptor, '$.toolServer.serverName') = ?1
    AND {}
  ORDER BY remembered.session_id, remembered.sequence",
        *RULE_SOURCE_SQL, *NOT_REVOKED_SQL
    )
});

struct ServerRemoval<'a> {
    binding: McpServerBindingRef,
    asks: &'a PermissionAsks,
    // A project rule outlives its originating session. Its recorded binding names the driver
    // even when the session has been archived and has no live lead.
    driver: &'a dyn ProviderDriver,
    hold: RuleWriteHold<'a>,
    revocations: Vec<SessionEventDraft>,
    local_revocations: Vec<WriteStatement>,
    files: Vec<ProjectEntry>,
    refresh: Vec<RefreshRulesParams>,
    refusals: Vec<(RunId, String)>,
}

struct ProjectEntry {
    id: RememberedRuleId,
    params: RevokeRuleParams,
}

impl McpRemovalRules for PermissionAsks {
    fn prepare<'a>(
        &'a self,
        binding: McpServerBindingRef,
        driver: &'a dyn ProviderDriver,
    ) -> BoxFuture<'a, Result<McpRemoval<'a>, DomainError>> {
        Box::pin(async move {
            let rules = &self.deps.rules;
            let hold = rules.hold_write().await;
            let name = binding.server_name().as_str().to_owned();
            let rows: Vec<RuleRow> = rules
                .read(move |connection| {
                    connection
                        .prepare_cached(&SELECT_SERVER_RULES_SQL)?
                        .query_map([name], rule_row_of)?
                        .collect()
                })
                .await
                .map_err(unavailable)?;
            let mut removal = ServerRemoval {
                binding,
                asks: self,
                driver,
                hold,
                revocations: Vec::new(),
                local_revocations: Vec::new(),
                files: Vec::new(),
                refresh: Vec::new(),
                refusals: Vec::new(),
            };
            for row in rows {
                if row.tool_server.as_ref() == Some(&removal.binding) {
                    removal.add(&row).await?;
                }
            }
            Ok(McpRemoval::with_rules(Box::new(removal)))
        })
    }
}

impl ServerRemoval<'_> {
    async fn add(&mut self, row: &RuleRow) -> Result<(), DomainError> {
        let binding = &self.binding;
        let payload = revoked_payload(row, InvalidationTrigger::ServerRemoved, None);
        if let Some(statement) = self
            .hold
            .local_revocation(row, &payload, &WireInstant::now())
            .await
            .map_err(unavailable)?
        {
            self.local_revocations.push(statement);
            if !is_project_rule(row) {
                return Ok(());
            }
        } else {
            self.revocations.push(
                SessionEventDraft::new(payload, SessionEvent::ApprovalRuleRevoked)
                    .map_err(unavailable)?,
            );
        }
        if row.provider_run.is_none() {
            return Ok(());
        }
        let revoked = revoked_rule_of(row);
        let refresh = |session_id| RefreshRulesParams {
            session_id,
            revoked: Some(revoked.clone()),
        };
        if !is_project_rule(row) {
            self.refresh.push(refresh(row.session_id));
            return Ok(());
        }
        let rules = self.hold.rules;
        let reached = rules
            .read_project_sessions(row.session_id, Some(row.rule_id))
            .await
            .map_err(unavailable)?;
        self.refresh.extend(reached.into_iter().map(refresh));
        // A single provider entry can stand for two scoped bindings in the same project.
        let grant = row.rule_id;
        let in_force = rules
            .read(move |reader| {
                reader
                    .prepare_cached(&OTHER_PROJECT_GRANTS_SQL)?
                    .query_map([grant.text().as_str()], rule_row_of)?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .await
            .map_err(unavailable)?;
        if in_force.iter().any(|other| {
            other.provider_run.is_some()
                && other.tool_server.as_ref() != Some(binding)
                && other
                    .tool_server
                    .as_ref()
                    .is_none_or(|server| server.provider() == binding.provider())
                && provider_rule_of(other) == revoked.rule
        }) {
            return Ok(());
        }
        for folder in rules
            .read_project_folders(row.session_id, Some(row.rule_id))
            .await
            .map_err(unavailable)?
        {
            self.files.push(ProjectEntry {
                id: row.rule_id,
                params: RevokeRuleParams {
                    session_id: row.session_id,
                    provider_account_id: None,
                    rule: revoked.rule.clone(),
                    project_folder: folder,
                    file_change: RuleFileChange::InspectKept,
                },
            });
        }
        Ok(())
    }

    async fn edit(
        &self,
        entry: &ProjectEntry,
        change: RuleFileChange,
    ) -> Result<bool, DomainError> {
        let params = RevokeRuleParams {
            file_change: change,
            ..entry.params.clone()
        };
        self.driver
            .revoke_rule(params)
            .await
            .map_err(|error| approval_rule_revoke_not_kept(entry.id, error))
    }
}

impl McpRuleRemoval for ServerRemoval<'_> {
    fn present(&self) -> BoxFuture<'_, Result<Vec<McpProjectRule>, DomainError>> {
        Box::pin(async move {
            let mut files = Vec::new();
            for entry in &self.files {
                if self.edit(entry, RuleFileChange::InspectKept).await? {
                    files.push(McpProjectRule {
                        rule_id: entry.id,
                        folder: entry.params.project_folder.clone(),
                    });
                }
            }
            Ok(files)
        })
    }

    fn remove(&self) -> BoxFuture<'_, Result<(), DomainError>> {
        Box::pin(async move {
            for entry in &self.files {
                self.edit(entry, RuleFileChange::RemoveKept).await?;
            }
            Ok(())
        })
    }

    fn restore<'a>(
        &'a self,
        files: &'a [McpProjectRule],
    ) -> BoxFuture<'a, Result<(), DomainError>> {
        Box::pin(async move {
            let present: HashSet<_> = files
                .iter()
                .map(|file| (file.rule_id, &file.folder))
                .collect();
            let mut failures = Vec::new();
            for entry in self.files.iter().rev() {
                if present.contains(&(entry.id, &entry.params.project_folder))
                    && let Err(error) = self.edit(entry, RuleFileChange::RestoreKept).await
                {
                    failures.push(error);
                }
            }
            finish_all(failures, "restoring project approvals")
        })
    }

    fn commit(&mut self, mut rows: Vec<WriteStatement>) -> BoxFuture<'_, Result<(), DomainError>> {
        Box::pin(async move {
            rows.extend_from_slice(&self.local_revocations);
            self.asks
                .deps
                .approvals
                .commit_server_removal(&self.binding, &rows, &self.revocations)
                .await
                .map_err(unavailable)?;
            self.refusals = self.asks.forget_server(&self.binding);
            Ok(())
        })
    }

    fn refresh(&self) -> BoxFuture<'_, Result<(), DomainError>> {
        Box::pin(async move {
            let mut failures = Vec::new();
            for (run_id, request_id) in &self.refusals {
                let refusal = ProviderPermissionAnswer::Refuse {
                    reason: Some(REMOVED_SERVER_REFUSAL.to_owned()),
                    made_rule: None,
                };
                let params = RespondToRequestParams {
                    run_id: *run_id,
                    request_id: request_id.clone(),
                    response: ProviderRequestAnswer::Permission(refusal),
                };
                if let Err(error) = self.driver.respond_to_request(params).await {
                    failures.push(ApprovalRuleError::Provider(error));
                }
            }
            for params in &self.refresh {
                if let Err(error) = self.hold.rules.refresh_session(params.clone()).await {
                    failures.push(error);
                }
            }
            finish_all(failures, "refreshing revoked approvals")
        })
    }
}

fn finish_all<Failure: Error + Send + Sync + 'static>(
    failures: Vec<Failure>,
    operation: &'static str,
) -> Result<(), DomainError> {
    let mut failures = failures.into_iter();
    if let Some(first) = failures.next() {
        return Err(unavailable(CleanupFailures::new(
            first,
            failures.collect(),
            operation,
        )));
    }
    Ok(())
}

fn unavailable(error: impl Error + Send + Sync + 'static) -> DomainError {
    McpRefusal::BindingStoreUnavailable {
        cause: None,
        source: Some(Box::new(error)),
    }
    .into()
}
