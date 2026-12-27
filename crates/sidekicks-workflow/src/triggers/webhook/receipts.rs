//! The original webhook acknowledgment survives a missed HTTP reply, pause and restart.
//! A replacement bearer cannot read its predecessor's results or reuse its delivery key.

use axum::http::StatusCode;
use rusqlite::OptionalExtension as _;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::definition::builder::WorkflowWebhookGenerationId;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowVersionId,
};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};

use super::{Delivery, Reply, intake::WebhookDeliveryId};
use crate::engine::ports::PortError;

/// The authenticated request, independent of whether it starts now or enters a queue.
pub(in crate::triggers) struct Receipt {
    pub(super) id: WebhookDeliveryId,
    pub(super) generation: WorkflowWebhookGenerationId,
    pub(super) body: blake3::Hash,
}

impl Receipt {
    /// Only the worker queries and writes these, in the same order as token changes.
    pub(super) async fn prior(
        &self,
        pool: &DatabaseReadPool,
        workflow: WorkflowDefinitionId,
    ) -> Result<Option<Result<Delivery, Reply>>, PortError> {
        let id = self.id.as_str().to_owned();
        let saved = pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, PortError>(
                    reader
                        .prepare_cached(
                            "SELECT generation_id, body_hash, reply_json
                             FROM workflow_webhook_receipts
                             WHERE definition_id = ?1 AND delivery_key = ?2",
                        )?
                        .query_row([workflow.text().as_str(), &id], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                            ))
                        })
                        .optional()?,
                )
            })
            .await?;
        let Some((generation, body, reply)) = saved else {
            return Ok(None);
        };
        if generation != self.generation.text().as_str() || body != self.body.to_hex().as_str() {
            return Ok(Some(Err(super::empty(StatusCode::CONFLICT))));
        }
        Ok(Some(Ok(serde_json::from_str(&reply)?)))
    }

    /// Commits with the cursor advance and the run, waiting occurrence or skip.
    pub(in crate::triggers) fn statement(
        &self,
        id: WorkflowDefinitionId,
        version: WorkflowVersionId,
        at: &WireInstant,
        reply: &Delivery,
    ) -> Result<WriteStatement, serde_json::Error> {
        Ok(WriteStatement {
            sql: "INSERT INTO workflow_webhook_receipts
                    (definition_id, delivery_key, generation_id, workflow_version_id,
                     scheduled_at, body_hash, reply_json)
                  VALUES (@id, @key, @generation, @version, @at, @body, @reply)"
                .into(),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", id.text().as_str()),
                text_binding("@key", self.id.as_str()),
                text_binding("@generation", self.generation.text().as_str()),
                text_binding("@version", version.text().as_str()),
                text_binding("@at", at.as_str()),
                text_binding("@body", self.body.to_hex().as_str()),
                text_binding("@reply", &serde_json::to_string(reply)?),
            ]),
            expected_row_count: Some(1),
        })
    }
}
