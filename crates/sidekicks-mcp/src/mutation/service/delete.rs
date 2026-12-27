//! Removing a server, its rules and its last sign-in.

use std::error::Error;
use std::path::PathBuf;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sidekicks_contracts::approval::RememberedRuleId;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::mcp::server::requests::{McpServerDeleteRequest, McpServerDeleteResponse};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::mcp_server::write::{McpServerObservedEntry, McpServerWrite};
use sidekicks_store::database::statement::WriteStatement;

use super::removal_sign_out::McpRemovalSignOutHold;
use super::{
    McpMutationParts, McpMutationService, McpMutationStart, McpOperation, McpReceiptOperation,
    before_digest, bindings_of, observe_before, response_of, response_value,
};
use crate::binding::store::{McpBindingKey, remove_binding_statement};
use crate::errors::McpRefusal;
use crate::inventory_service::failure_reason_text;
use crate::mutation::preflight::{McpMutationCheck, check_mutation};
use crate::mutation::receipts::{McpIntentReceipt, McpMutationReceipts};
use crate::mutation::reconciler::McpIntentSettlement;
use crate::mutation::saved_answer::McpSavedAnswer;
use crate::mutation::settle::{observe_entry, rebuilt_binding, saved_value, store_unavailable};

/// A recorded rule and a working folder whose file contained it before the removal.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct McpProjectRule {
    /// The ask that made the rule.
    pub rule_id: RememberedRuleId,
    /// The folder the provider checks for its project rule.
    pub folder: PathBuf,
}

/// The rules in force when a delete starts or recovers. Hold their write lock until settlement.
pub trait McpRemovalRules: Send + Sync {
    /// Reads the binding recorded on each ask. Fails if its rules cannot be read or drafted.
    fn prepare<'a>(
        &'a self,
        binding: McpServerBindingRef,
        driver: &'a dyn ProviderDriver,
    ) -> BoxFuture<'a, Result<McpRemoval<'a>, DomainError>>;
}

/// File changes and the single commit for the rules over one binding.
pub trait McpRuleRemoval: Send + Sync {
    /// Lists only recorded rules actually present in project files. Fails on an unreadable file.
    fn present(&self) -> BoxFuture<'_, Result<Vec<McpProjectRule>, DomainError>>;

    /// Removes each exact entry under the driver's file lock. An absent entry is already removed.
    fn remove(&self) -> BoxFuture<'_, Result<(), DomainError>>;

    /// Restores only previously present rules if a file or the provider refused the deletion.
    fn restore<'a>(&'a self, files: &'a [McpProjectRule])
    -> BoxFuture<'a, Result<(), DomainError>>;

    /// Commits the receipt, binding, rule revocations and ask cancellations in one write.
    fn commit(&mut self, rows: Vec<WriteStatement>) -> BoxFuture<'_, Result<(), DomainError>>;

    /// Refreshes live sessions after the commit. Fails if any provider cannot refresh.
    fn refresh(&self) -> BoxFuture<'_, Result<(), DomainError>>;
}

/// The binding writes and the matching rules for one removal, live or recovered.
#[derive(Default)]
pub struct McpRemoval<'a> {
    /// Rows that commit with the binding's removal.
    pub rows: Vec<WriteStatement>,
    /// The approval writer's hold for a service that manages rules.
    pub(super) rules: Option<Box<dyn McpRuleRemoval + 'a>>,
    undo: Vec<McpProjectRule>,
}

impl<'a> McpRemoval<'a> {
    /// A removal that holds the approval writer through the provider edit and commit.
    pub fn with_rules(rules: Box<dyn McpRuleRemoval + 'a>) -> Self {
        Self {
            rules: Some(rules),
            ..Self::default()
        }
    }

    /// Persists the provider entries that need restoring before taking the first one out.
    pub(super) async fn withdraw(
        &mut self,
        receipts: &McpMutationReceipts,
        intent: &McpIntentReceipt,
    ) -> Result<(), DomainError> {
        if let Some(rules) = &self.rules {
            let present = rules.present().await?;
            if !present.is_empty() {
                receipts
                    .save_rule_undo(&intent.idempotency_key, &present)
                    .await
                    .map_err(store_unavailable)?;
                self.undo = present;
                rules.remove().await?;
            }
        }
        Ok(())
    }

    /// Commits the receipt, the binding writes and any event drafts as one transaction.
    pub(in crate::mutation) async fn commit(
        &mut self,
        receipts: &McpMutationReceipts,
        mut statements: Vec<WriteStatement>,
    ) -> Result<(), DomainError> {
        statements.append(&mut self.rows);
        if let Some(rules) = &mut self.rules {
            rules.commit(statements).await
        } else {
            receipts.write(statements).await.map_err(store_unavailable)
        }
    }

    /// Undoes only the changes this delete owed, leaving previously absent entries alone.
    pub(super) async fn restore(&self) -> Result<(), DomainError> {
        if let Some(rules) = &self.rules
            && !self.undo.is_empty()
        {
            rules.restore(&self.undo).await?;
        }
        Ok(())
    }

    /// Repeats the file operation chosen by the provider's observed config after interruption.
    pub(super) async fn recover(
        &mut self,
        receipts: &McpMutationReceipts,
        intent: &McpIntentReceipt,
        settlement: McpIntentSettlement,
    ) -> Result<(), DomainError> {
        if let Some(rules) = &self.rules {
            match settlement {
                McpIntentSettlement::Landed => rules.remove().await?,
                McpIntentSettlement::Unlanded | McpIntentSettlement::ChangedByAnother => {
                    self.undo = receipts
                        .read_rule_undo(&intent.idempotency_key)
                        .await
                        .map_err(store_unavailable)?;
                }
                McpIntentSettlement::BindingGone
                | McpIntentSettlement::Unsettled
                | McpIntentSettlement::NoDriver => {}
            }
        }
        Ok(())
    }
}

impl McpMutationParts {
    // A failed live refresh must never make the caller repeat a committed removal.
    pub(super) async fn report_removal_warning(
        &self,
        intent: &McpIntentReceipt,
        response: Value,
        warning: &str,
    ) -> Value {
        let mut answer: McpServerDeleteResponse = serde_json::from_value(response)
            .expect("a landed removal constructs a delete response");
        let reason = match answer.reload_failure {
            Some(previous) => format!("{warning} {}", previous.as_str()),
            None => warning.to_owned(),
        };
        answer.reload_failure = failure_reason_text(&reason);
        let response = response_value(&answer);
        let saved = saved_value(&McpSavedAnswer::Served {
            response: response.clone(),
        });
        if let Err(error) = self.receipts.record_reload_failure(intent, &saved).await {
            tracing::error!(
                error = &error as &(dyn Error + 'static),
                "could not save the live refresh warning on a committed server removal"
            );
        }
        response
    }

    /// A delete needs only the original selection and presence of the entry.
    /// Keep the recovery data intact if that selection cannot be verified.
    pub(in crate::mutation) async fn recover_lost_delete(
        &self,
        intent: &McpIntentReceipt,
        refusal: WriteStatement,
    ) -> Result<(), DomainError> {
        let binding = rebuilt_binding(intent)?;
        let driver = self.driver(&binding)?;
        let Some(observed) = observe_entry(driver, intent).await else {
            return Err(McpRefusal::ServerConfigUnreadable { binding }.into());
        };
        let mut removal = self.prepare_removal(McpOperation::Delete, intent).await?;
        if matches!(observed.entry, McpServerObservedEntry::Absent) {
            removal
                .recover(&self.receipts, intent, McpIntentSettlement::Landed)
                .await?;
            removal.commit(&self.receipts, vec![refusal]).await?;
            // A lost-key receipt keeps its refusal even if live sessions also failed to reload.
            let _ = self
                .refresh_after_commit(McpOperation::Delete, intent, &binding, removal)
                .await;
            Ok(())
        } else {
            removal
                .recover(&self.receipts, intent, McpIntentSettlement::Unlanded)
                .await?;
            removal.restore().await?;
            self.receipts
                .write(vec![refusal])
                .await
                .map_err(store_unavailable)
        }
    }

    /// Holds the recorded rules and prepares the removal of the binding for a delete only.
    pub(super) async fn prepare_removal(
        &self,
        operation: McpOperation,
        intent: &McpIntentReceipt,
    ) -> Result<McpRemoval<'_>, DomainError> {
        if operation != McpOperation::Delete {
            return Ok(McpRemoval::default());
        }
        let mut removal = if let Some(rules) = &self.removal_rows {
            let binding = *rebuilt_binding(intent)?;
            let driver = self.driver(&binding)?;
            rules.prepare(binding, driver).await?
        } else {
            McpRemoval::default()
        };
        removal.rows.push(remove_binding_statement(&intent.binding));
        Ok(removal)
    }
}

impl McpMutationService {
    /// Removes `request`'s binding from its provider's config, committing the removal's rows in
    /// the receipt's write, and signs its server out where no binding still names it. Refuses as
    /// [`Self::upsert`] does, and where the provider declares no such binding.
    pub async fn delete(
        &self,
        request: McpServerDeleteRequest,
    ) -> Result<McpServerDeleteResponse, DomainError> {
        let binding = request.binding();
        let writable = request.writable_binding();
        let (McpServerDeleteRequest::User {
            client_idempotency_key: idempotency_key,
            ..
        }
        | McpServerDeleteRequest::Project {
            client_idempotency_key: idempotency_key,
            ..
        }
        | McpServerDeleteRequest::Local {
            client_idempotency_key: idempotency_key,
            ..
        }) = &request;
        let operation = McpOperation::Delete;
        let (receipt_key, request_digest, _hold) = match self
            .start(
                McpReceiptOperation::Mutation(operation),
                idempotency_key,
                &request,
                &binding,
            )
            .await?
        {
            McpMutationStart::Answered(answer) => return response_of(answer),
            McpMutationStart::Fresh {
                receipt_key,
                request_digest,
                hold,
            } => (receipt_key, request_digest, hold),
        };
        let _binding_hold = self
            .parts
            .binding_locks
            .acquire(McpBindingKey::of(&binding))
            .await;
        let read = self.parts.read_declarations(&binding).await?;
        let check = McpMutationCheck::Remove { binding: &writable };
        check_mutation(
            &check,
            self.parts.descriptor(&binding),
            &bindings_of(&read.declarations),
            &read.unread,
        )?;
        let driver = self.parts.driver(&binding)?;
        let before = observe_before(driver, &binding).await?;
        let owed = match &self.removal_sign_out {
            Some(removal_sign_out) => {
                let declaration = read
                    .declarations
                    .iter()
                    .find(|entry| entry.binding == binding)
                    .expect("removal checked the declared binding");
                let accounts =
                    crate::inventory_service::readable_accounts(&read.accounts, &read.unread);
                removal_sign_out
                    .owe_sign_out(declaration, accounts.as_deref())
                    .await?
            }
            None => McpRemovalSignOutHold::default(),
        };
        let key = McpBindingKey::of(&binding);
        let intent = McpIntentReceipt {
            idempotency_key: idempotency_key.clone(),
            operation: operation.method().to_owned(),
            selection_digest: None,
            before_digest: before_digest(&receipt_key, idempotency_key, &key, &before, &binding)?,
            binding: key,
            request_digest,
            after_digest: None,
            wanted_enabled: None,
            project_root: None,
            tool_change: None,
            has_secret_args: None,
        };
        let write = McpServerWrite::Remove { binding: writable };
        let answer = self
            .parts
            .write_and_settle(operation, driver, intent, &receipt_key, write, before)
            .await;
        drop(owed);
        if let Some(removal_sign_out) = &self.removal_sign_out {
            removal_sign_out.settle_owed_sign_outs().await;
        }
        response_of(answer?)
    }
}
