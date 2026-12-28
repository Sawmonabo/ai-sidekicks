//! A tool override replaces only the facets supplied. Native changes are composed over the
//! original server settings and recovered with the same receipt as a declaration write.

use serde::Serialize;
use sidekicks_contracts::error::ERROR_MESSAGE_MAX_LEN;
use sidekicks_contracts::mcp::server::inventory::{McpToolOverride, McpToolOverrideFacet};
use sidekicks_contracts::mcp::server::requests::{
    McpDaemonEnforcedGrade, McpToolOverrideApplication, McpToolOverrideClearRequest,
    McpToolOverrideMutationResponse, McpToolOverrideUpdateRequest,
};
use sidekicks_contracts::mcp::server::{
    McpApplicationGrade, McpServerBindingRef, McpToolName, McpWritableBindingRef,
};
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::mcp_server::write::{McpServerObservedEntry, McpServerWrite};
use tokio_util::sync::CancellationToken;

use super::upsert::digest_entry;
use super::{
    McpMutationParts, McpMutationService, McpMutationStart, McpOperation, McpReceiptOperation,
    ROW_UNREAD_WORDS, before_digest, observe_before, response_of, response_value,
};
use crate::binding::binding_fields;
use crate::binding::store::{McpBindingKey, McpBindingLanding, McpToolChange};
use crate::errors::McpRefusal;
use crate::inventory_service::McpInventoryError;
use crate::mutation::receipts::McpIntentReceipt;
use crate::mutation::reconciler::McpIntentSettlement;
use crate::mutation::settle::McpLandedCommit;
use crate::mutation::write_refusal::mcp_refusal_of_write;

enum FacetEdit<'a> {
    Update(&'a McpToolOverride),
    Clear(&'a McpToolName, McpToolOverrideFacet),
}

impl FacetEdit<'_> {
    fn operation(&self) -> McpOperation {
        match self {
            Self::Update(_) => McpOperation::UpdateOverride,
            Self::Clear(..) => McpOperation::ClearOverride,
        }
    }

    fn applied(&self, grade: McpApplicationGrade) -> McpToolOverrideApplication {
        let (enabled, approval, class) = match self {
            Self::Update(update) => (
                update.enabled.is_some(),
                update.approval_mode.is_some(),
                update.idempotency_class.is_some(),
            ),
            Self::Clear(_, facet) => (
                *facet == McpToolOverrideFacet::Enabled,
                *facet == McpToolOverrideFacet::ApprovalMode,
                *facet == McpToolOverrideFacet::IdempotencyClass,
            ),
        };
        McpToolOverrideApplication {
            enabled: enabled.then_some(grade),
            approval_mode: approval.then_some(grade),
            idempotency_class: class.then_some(McpDaemonEnforcedGrade::Value),
        }
    }

    fn merge(&self, overrides: &[McpToolOverride]) -> McpToolOverride {
        let name = match self {
            Self::Update(update) => &update.tool_name,
            Self::Clear(name, _) => *name,
        };
        let mut tool = overrides
            .iter()
            .find(|tool| tool.tool_name == *name)
            .cloned()
            .unwrap_or_else(|| McpToolOverride {
                tool_name: name.clone(),
                enabled: None,
                approval_mode: None,
                idempotency_class: None,
            });
        match self {
            Self::Update(update) => {
                tool.enabled = update.enabled.or(tool.enabled);
                tool.approval_mode = update.approval_mode.or(tool.approval_mode);
                tool.idempotency_class = update.idempotency_class.or(tool.idempotency_class);
            }
            Self::Clear(_, McpToolOverrideFacet::Enabled) => tool.enabled = None,
            Self::Clear(_, McpToolOverrideFacet::ApprovalMode) => tool.approval_mode = None,
            Self::Clear(_, McpToolOverrideFacet::IdempotencyClass) => tool.idempotency_class = None,
        }
        tool
    }
}

impl McpMutationService {
    /// Sets the submitted facets of one tool, refusing an unreadable binding or a failed write.
    pub async fn update_tool_override(
        &self,
        request: McpToolOverrideUpdateRequest,
        cancellation: CancellationToken,
    ) -> Result<McpToolOverrideMutationResponse, HandlerError> {
        let (key, update) = binding_fields!(
            McpToolOverrideUpdateRequest,
            &request,
            client_idempotency_key,
            r#override
        );
        self.edit_tool(
            &request,
            &request.binding(),
            key,
            FacetEdit::Update(update),
            cancellation,
        )
        .await
    }

    /// Clears one facet to its original server value. Refuses as an update does.
    pub async fn clear_tool_override(
        &self,
        request: McpToolOverrideClearRequest,
        cancellation: CancellationToken,
    ) -> Result<McpToolOverrideMutationResponse, HandlerError> {
        let (key, name, facet) = binding_fields!(
            McpToolOverrideClearRequest,
            &request,
            client_idempotency_key,
            tool_name,
            facet
        );
        self.edit_tool(
            &request,
            &request.binding(),
            key,
            FacetEdit::Clear(name, *facet),
            cancellation,
        )
        .await
    }

    async fn edit_tool(
        &self,
        request: &impl Serialize,
        binding: &McpServerBindingRef,
        idempotency_key: &ClientUuid,
        edit: FacetEdit<'_>,
        cancellation: CancellationToken,
    ) -> Result<McpToolOverrideMutationResponse, HandlerError> {
        let operation = edit.operation();
        let admission = match self
            .start(
                McpReceiptOperation::Mutation(operation),
                cancellation,
                idempotency_key,
                request,
                binding,
            )
            .await?
        {
            McpMutationStart::Answered(answer) => return response_of(answer),
            McpMutationStart::Fresh(admission) => admission,
        };
        let key = McpBindingKey::of(binding);
        let driver = self.parts.driver(binding)?;
        let row = self
            .parts
            .inventory
            .resolve_for_change(binding, driver)
            .await
            .map_err(|error| match error {
                McpInventoryError::Refused(reason) => reason,
                error @ (McpInventoryError::Projects(_)
                | McpInventoryError::ProjectRoot(_)
                | McpInventoryError::Accounts(_)
                | McpInventoryError::AccountId { .. }
                | McpInventoryError::SignIns(_)
                | McpInventoryError::IncompleteProvider(_)
                | McpInventoryError::Driver { .. }) => McpRefusal::BindingStoreUnavailable {
                    cause: None,
                    source: Some(Box::new(error)),
                },
            });
        let row = admission.after_read(row)?;
        let mut stored = row.stored.ok_or(McpRefusal::BindingStoreUnavailable {
            cause: None,
            source: None,
        })?;
        let mut change = McpToolChange {
            tool: edit.merge(&stored.tool_overrides),
            baseline: stored.native_tool_baseline,
            applied: edit.applied(McpApplicationGrade::DaemonEnforced),
        };
        let mut intent = McpIntentReceipt {
            idempotency_key: idempotency_key.clone(),
            operation: operation.method().to_owned(),
            binding: key,
            request_digest: admission.request_digest,
            selection_digest: None,
            before_digest: None,
            after_digest: None,
            wanted_enabled: None,
            project_root: None,
            tool_change: None,
            has_secret_args: None,
        };
        if (change.applied.enabled.is_some() || change.applied.approval_mode.is_some())
            && !row.declaration.is_read_only
            && let Some(writable) = writable_binding(binding.clone())
            && let Some(settings) = driver.native_mcp_tool_settings()
        {
            let before = observe_before(driver, binding, &admission).await?;
            let unreadable = || McpRefusal::ServerConfigUnreadable {
                binding: Box::new(binding.clone()),
            };
            let McpServerObservedEntry::Present(entry) = &before.entry else {
                return Err(unreadable().into());
            };
            let baseline = change
                .baseline
                .take()
                .or_else(|| settings.mcp_tool_baseline(binding, entry))
                .ok_or_else(unreadable)?;
            change.apply(&mut stored.tool_overrides);
            let entry = settings
                .compose_mcp_tool_overrides(entry, &baseline, &stored.tool_overrides)
                .map_err(|refusal| mcp_refusal_of_write(binding, refusal, &before))?;
            if stored
                .tool_overrides
                .iter()
                .any(|tool| tool.enabled.is_some() || tool.approval_mode.is_some())
            {
                change.baseline = Some(baseline);
            }
            change.applied = edit.applied(self.parts.config_grade(binding));
            intent.before_digest = before_digest(
                &admission.receipt_key,
                idempotency_key,
                &intent.binding,
                &before,
                binding,
            )?;
            intent.after_digest = Some(digest_entry(
                &admission.receipt_key,
                idempotency_key,
                &intent.binding,
                &entry,
            )?);
            intent.tool_change = Some(Box::new(change));
            let write = McpServerWrite::Upsert {
                binding: writable,
                entry,
            };
            return response_of(
                self.parts
                    .write_and_settle(operation, driver, intent, &admission, write, before)
                    .await?,
            );
        }
        intent.tool_change = Some(Box::new(change));
        admission.begin(&intent).await?;
        response_of(
            self.parts
                .commit_settlement(operation, &intent, McpIntentSettlement::Landed, None)
                .await?,
        )
    }
}

impl McpMutationParts {
    /// Reads back the changed tool with its original defaults while preparing the same rows.
    pub(super) async fn landed_tool_override(
        &self,
        intent: &McpIntentReceipt,
        binding: &McpServerBindingRef,
        reload_failure: Option<FreeFormText<ERROR_MESSAGE_MAX_LEN>>,
    ) -> Result<McpLandedCommit, DomainError> {
        let change = intent
            .tool_change
            .as_deref()
            .ok_or(McpRefusal::BindingStoreUnavailable {
                cause: None,
                source: None,
            })?;
        let landing = McpBindingLanding {
            binding,
            tool_change: Some(change),
            has_secret_args: None,
        };
        let server = self
            .read_row(binding, Some(landing), ROW_UNREAD_WORDS)
            .await?;
        Ok(McpLandedCommit {
            response: response_value(&McpToolOverrideMutationResponse {
                server,
                applied: change.applied.clone(),
                reload_failure,
            }),
            rows: change.statements(&intent.binding),
        })
    }
}

fn writable_binding(binding: McpServerBindingRef) -> Option<McpWritableBindingRef> {
    match binding {
        McpServerBindingRef::User {
            provider,
            server_name,
        } => Some(McpWritableBindingRef::User {
            provider,
            server_name,
        }),
        McpServerBindingRef::Project {
            provider,
            scope_ref,
            place,
            server_name,
        } => Some(McpWritableBindingRef::Project {
            provider,
            scope_ref,
            place,
            server_name,
        }),
        McpServerBindingRef::Local {
            provider,
            scope_ref,
            place,
            server_name,
        } => Some(McpWritableBindingRef::Local {
            provider,
            scope_ref,
            place,
            server_name,
        }),
        McpServerBindingRef::Plugin { .. }
        | McpServerBindingRef::Connector { .. }
        | McpServerBindingRef::Managed { .. } => None,
    }
}
