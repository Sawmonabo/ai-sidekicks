//! Each press takes its key before checking the saved result. Only a fresh request
//! can be canceled. Once the intent goes to the writer, settlement owns the result.

use std::error::Error;
use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::mcp_server::write::McpWriteFailureWords;
use sidekicks_std::keyed_lock::KeyHold;
use tokio_util::sync::CancellationToken;

use super::{McpMutationService, McpReceiptOperation, stored_answer_unreadable};
use crate::binding::store::McpBindingKey;
use crate::errors::McpRefusal;
use crate::mutation::receipts::{
    McpIntentReceipt, McpMutationReceipts, McpReceiptDigest, McpReceiptKey, McpSavedCheck,
};
use crate::mutation::saved_answer::McpSavedAnswer;
use crate::mutation::settle::store_unavailable;

/// A retry's saved or settled answer, or a fresh request ready for its preflight.
pub(super) enum McpMutationStart<'lock> {
    /// The original response.
    Answered(Value),
    /// Locks held through the new operation.
    Fresh(Box<McpAdmission<'lock>>),
}

/// Keep both locks through the response, including any live application and rollback.
pub(super) struct McpAdmission<'lock> {
    /// The key for declaration and selection digests.
    pub(super) receipt_key: Arc<McpReceiptKey>,
    /// The request that spent this idempotency key.
    pub(super) request_digest: McpReceiptDigest,
    _binding: KeyHold<'lock, McpBindingKey>,
    _press: KeyHold<'lock, ClientUuid>,
    cancellation: CancellationToken,
    receipts: &'lock McpMutationReceipts,
}

impl McpAdmission<'_> {
    /// A fresh request can still be canceled until its intent goes to the writer.
    pub(super) fn check(&self) -> Result<(), HandlerError> {
        if self.cancellation.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        Ok(())
    }

    /// A cancellation during preflight takes precedence even when the read failed.
    pub(super) fn after_read<T>(
        &self,
        result: Result<T, impl Into<HandlerError>>,
    ) -> Result<T, HandlerError> {
        self.check()?;
        result.map_err(Into::into)
    }

    /// The last cancellation check follows all reads and precedes the durable intent.
    pub(super) async fn begin(&self, intent: &McpIntentReceipt) -> Result<(), HandlerError> {
        self.check()?;
        self.receipts
            .begin(intent)
            .await
            .map_err(store_unavailable)?;
        Ok(())
    }
}

impl McpMutationService {
    /// Replay or settle under the idempotency lock. A fresh change then takes its
    /// binding lock before reading the declaration or the provider's config.
    pub(super) async fn start(
        &self,
        operation: McpReceiptOperation,
        cancellation: CancellationToken,
        idempotency_key: &ClientUuid,
        request: &impl Serialize,
        binding: &McpServerBindingRef,
    ) -> Result<McpMutationStart<'_>, HandlerError> {
        let receipt_key = self
            .receipt_keys
            .read(&self.key_locks)
            .await
            .map_err(McpRefusal::from)?;
        self.pending.request_if_owed();
        let hold = self.key_locks.acquire(idempotency_key.clone()).await;
        let request = serde_json::to_value(request).expect("a request writes as JSON");
        let request_digest = receipt_key
            .digest_request(idempotency_key, operation.method(), &request)
            .map_err(|error| {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "an MCP change's request has no canonical form, so it is not made"
                );
                McpRefusal::ServerConfigInvalid {
                    reason: McpWriteFailureWords::service("the request has no canonical form"),
                }
            })?;
        let saved = self
            .parts
            .receipts
            .check_saved(idempotency_key, &request_digest)
            .await
            .map_err(store_unavailable)?;
        match saved {
            McpSavedCheck::Saved(saved) => {
                let saved: McpSavedAnswer =
                    serde_json::from_value(saved).map_err(stored_answer_unreadable)?;
                return Ok(McpMutationStart::Answered(saved.into_domain_error()?));
            }
            McpSavedCheck::Conflict => {
                return Err(McpRefusal::IdempotencyConflict {
                    binding: Box::new(binding.clone()),
                }
                .into());
            }
            McpSavedCheck::Pending(intent) => match operation {
                McpReceiptOperation::Mutation(operation) => {
                    let _binding_hold = self
                        .parts
                        .binding_locks
                        .acquire(intent.binding.clone())
                        .await;
                    let (settlement, reload) = self
                        .parts
                        .settlement(operation, &intent, &receipt_key)
                        .await;
                    let answer = self
                        .parts
                        .commit_settlement(operation, &intent, settlement, reload)
                        .await?;
                    return Ok(McpMutationStart::Answered(answer));
                }
                McpReceiptOperation::Command(_) => {
                    self.parts
                        .receipts
                        .expire(idempotency_key)
                        .await
                        .map_err(store_unavailable)?;
                }
            },
            McpSavedCheck::Fresh => {}
        }
        let binding_hold = cancellation
            .run_until_cancelled(self.parts.binding_locks.acquire(McpBindingKey::of(binding)))
            .await
            .ok_or(HandlerError::Canceled)?;
        let admission = Box::new(McpAdmission {
            receipt_key,
            request_digest,
            _binding: binding_hold,
            _press: hold,
            cancellation,
            receipts: &self.parts.receipts,
        });
        admission.check()?;
        Ok(McpMutationStart::Fresh(admission))
    }
}
