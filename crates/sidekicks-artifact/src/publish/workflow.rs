//! Item attachments and large step payloads. Each manifest has its own id, even when a
//! second run copies a step and the content store keeps just one copy of its bytes.

mod stream;

use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use rusqlite::Connection;
use serde_json::json;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::artifacts::manifest::ArtifactType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::{UuidText, mint_uuid_v7};
use sidekicks_contracts::workflow::definition::item::WorkflowBinaryRef;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, json_list_binding, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{
    closed_word, returned_text, safe_int_column, text_column, unsigned_integer_column,
};
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::appender::SessionEventDraft;
use sidekicks_workflow::engine::ports::artifacts::{
    ArtifactStream, RunPayloadCleanup, StepArtifact, StepPayloadSource,
};
use sidekicks_workflow::engine::ports::{PortError, StepPayloadArtifacts};

use super::{ArtifactPublishService, DaemonPayload};
use crate::id::mint_artifact_id;
use crate::manifest_write::published_manifest_write;
use crate::payload_store::ContentHash;
use crate::read::read_step_attachment;
use crate::refusals::ArtifactError;
use crate::schema::{kept_manifest_sql, step_manifest_sql};
use crate::validation::MANIFEST_FILE_NAME_SQL;

/// Detach the exact artifacts a workflow still keeps in the transaction that purges their
/// session. The producing run may already be gone. Their references keep the bytes alive.
pub fn detach_kept_values_statement(session: SessionId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Owned(format!(
            "UPDATE artifact_manifests SET session_id = NULL
             WHERE session_id = @session AND {} AND EXISTS (
                 SELECT 1 FROM workflow_node_state AS kept
                 WHERE kept.artifact_id = artifact_manifests.id AND kept.node_id = ''
                   AND kept.kept_by_run_id = json_extract(artifact_manifests.metadata,
                                                          '$.workflowRunId'))",
            kept_manifest_sql()
        )),
        bindings: StatementBindings::Named(vec![text_binding("@session", session.text().as_str())]),
        expected_row_count: None,
    }
}

static SAVED_OUTPUTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT manifests.id, refs.media_type, {MANIFEST_FILE_NAME_SQL},
                manifests.size_bytes
           FROM artifact_manifests AS manifests
           JOIN artifact_payload_refs AS refs ON refs.manifest_id = manifests.id
          WHERE manifests.created_by IS NULL AND manifests.artifact_type = ?1
            AND json_extract(manifests.metadata, '$.workflowOutput.workflowRunId') = ?2
            AND json_extract(manifests.metadata, '$.saved') = 1
          ORDER BY manifests.created_at, manifests.id"
    )
});

// Both statements must copy every original in the post. If a purge won the race, the append
// fails without leaving dangling references.
const COPY_MANIFESTS_SQL: &str = "INSERT INTO artifact_manifests
    (id, session_id, artifact_type, content_hash, size_bytes, metadata, created_at)
  SELECT json_extract(alias.value, '$.manifest'), @session, original.artifact_type,
         original.content_hash, original.size_bytes,
         json_remove(original.metadata, '$.workflowOutput', '$.saved'),
         original.created_at
    FROM json_each(@aliases) AS alias
    JOIN artifact_manifests AS original
      ON original.id = json_extract(alias.value, '$.source')
   WHERE original.created_by IS NULL AND original.artifact_type = @kind
     AND json_extract(original.metadata, '$.saved') = 1";
const COPY_REFERENCES_SQL: &str = "INSERT INTO artifact_payload_refs
    (id, manifest_id, storage_path, media_type, size_bytes, pixel_width, pixel_height,
     created_at)
  SELECT json_extract(alias.value, '$.reference'), json_extract(alias.value, '$.manifest'),
         original.storage_path, original.media_type, original.size_bytes,
         original.pixel_width, original.pixel_height, original.created_at
    FROM json_each(@aliases) AS alias
    JOIN artifact_payload_refs AS original
      ON original.manifest_id = json_extract(alias.value, '$.source')";

// Only aliases of PDFs with successful previews have matching page rows.
const COPY_PAGES_SQL: &str = "INSERT INTO artifact_manifests
    (id, session_id, artifact_type, content_hash, size_bytes, metadata,
     first_page_of, page_count, created_at)
  SELECT json_extract(alias.value, '$.page'), @session, page.artifact_type, page.content_hash,
         page.size_bytes, page.metadata, json_extract(alias.value, '$.manifest'),
         page.page_count, page.created_at
    FROM json_each(@aliases) AS alias
    JOIN artifact_manifests AS page ON page.first_page_of = json_extract(alias.value, '$.source')";

const COPY_PAGE_REFERENCES_SQL: &str = "INSERT INTO artifact_payload_refs
    (id, manifest_id, storage_path, media_type, size_bytes, pixel_width, pixel_height,
     created_at)
  SELECT json_extract(alias.value, '$.pageReference'), json_extract(alias.value, '$.page'),
         refs.storage_path, refs.media_type, refs.size_bytes, refs.pixel_width,
         refs.pixel_height, refs.created_at
    FROM json_each(@aliases) AS alias
    JOIN artifact_manifests AS page ON page.first_page_of = json_extract(alias.value, '$.source')
    JOIN artifact_payload_refs AS refs ON refs.manifest_id = page.id";

/// The workflow engine's storage for large step values and its cleanup of uncommitted artifacts.
pub struct WorkflowPayloads {
    publisher: Arc<ArtifactPublishService>,
    writer: Arc<DatabaseWriter>,
}

impl WorkflowPayloads {
    /// Stores through the daemon's publisher and removes abandoned manifests through its writer.
    pub fn new(publisher: Arc<ArtifactPublishService>, writer: Arc<DatabaseWriter>) -> Self {
        Self { publisher, writer }
    }
}

impl StepPayloadArtifacts for WorkflowPayloads {
    /// Lists the outputs saved by the run in publication order, excluding intermediate attachments
    /// and client-made artifacts. Fails on a database read or a malformed stored reference.
    fn saved_outputs(
        &self,
        connection: &Connection,
        run_id: WorkflowRunId,
    ) -> rusqlite::Result<Vec<WorkflowBinaryRef>> {
        connection
            .prepare_cached(&SAVED_OUTPUTS_SQL)?
            .query_map(
                rusqlite::params![
                    <&'static str>::from(ArtifactType::WorkflowOutput),
                    run_id.text().as_str()
                ],
                |row| {
                    Ok(WorkflowBinaryRef {
                        artifact_id: text_column(row, 0, |text| ArtifactId::new(&text))?,
                        mime_type: text_column(row, 1, closed_word)?,
                        file_name: text_column(row, 2, closed_word)?,
                        size: safe_int_column(row, 3)?,
                    })
                },
            )?
            .collect()
    }

    /// Gives each posted file a manifest in the receiving session. Append these statements with
    /// the results event so either session can be purged independently without copying the bytes.
    fn post_files(
        &self,
        files: &mut [WorkflowBinaryRef],
        session_id: SessionId,
    ) -> Vec<WriteStatement> {
        if files.is_empty() {
            return Vec::new();
        }
        let aliases = files
            .iter_mut()
            .map(|file| {
                let source = file.artifact_id;
                file.artifact_id = mint_artifact_id();
                serde_json::json!({
                    "source": source,
                    "manifest": file.artifact_id,
                    "reference": mint_uuid_v7().to_string(),
                    "page": mint_artifact_id(),
                    "pageReference": mint_uuid_v7().to_string(),
                })
            })
            .collect::<Vec<_>>();
        let aliases = serde_json::to_string(&aliases).expect("artifact ids serialize to JSON");
        let count = Some(files.len());
        vec![
            WriteStatement {
                sql: Cow::Borrowed(COPY_MANIFESTS_SQL),
                bindings: StatementBindings::Named(vec![
                    text_binding("@session", session_id.text().as_str()),
                    text_binding("@aliases", &aliases),
                    text_binding("@kind", <&'static str>::from(ArtifactType::WorkflowOutput)),
                ]),
                expected_row_count: count,
            },
            WriteStatement {
                sql: Cow::Borrowed(COPY_REFERENCES_SQL),
                bindings: StatementBindings::Named(vec![text_binding("@aliases", &aliases)]),
                expected_row_count: count,
            },
            WriteStatement {
                sql: Cow::Borrowed(COPY_PAGES_SQL),
                bindings: StatementBindings::Named(vec![
                    text_binding("@session", session_id.text().as_str()),
                    text_binding("@aliases", &aliases),
                ]),
                expected_row_count: None,
            },
            WriteStatement {
                sql: Cow::Borrowed(COPY_PAGE_REFERENCES_SQL),
                bindings: StatementBindings::Named(vec![text_binding("@aliases", &aliases)]),
                expected_row_count: None,
            },
        ]
    }

    fn open(
        &self,
        session_id: SessionId,
        artifact_id: ArtifactId,
    ) -> BoxFuture<'_, Result<ArtifactStream, PortError>> {
        Box::pin(self.publisher.open_attachment(session_id, artifact_id))
    }

    fn publish<'call>(
        &'call self,
        session_id: SessionId,
        step: &'call WorkflowStepKey,
        output: StepArtifact,
    ) -> BoxFuture<'call, Result<WorkflowBinaryRef, PortError>> {
        Box::pin(self.publisher.publish_attachment(session_id, step, output))
    }

    fn write<'call>(
        &'call self,
        session_id: SessionId,
        step: &'call WorkflowStepKey,
        artifact_id: ArtifactId,
        source: StepPayloadSource,
        item_count: u64,
        on_start: Option<&'call mut Vec<SessionEventDraft>>,
    ) -> BoxFuture<'call, Result<(), PortError>> {
        Box::pin(async move {
            let owner = match &source {
                StepPayloadSource::Bytes(_) => step.workflow_run_id,
                StepPayloadSource::Reused { owner, .. } => *owner,
            };
            let publish = |manifest| async move {
                let publication = published_manifest_write(manifest, Some(owner));
                if let Some(events) = on_start {
                    // An unaccepted start can still be refused or held. Its reservation guards
                    // the bytes until the run commits or the start's cleanup removes them.
                    self.writer.write(publication.statements).await?;
                    events.push(
                        publication
                            .event
                            .with_occurred_at(publication.manifest.created_at),
                    );
                } else {
                    publication.append(&self.publisher.appender, None).await?;
                }
                Ok::<_, ArtifactError>(())
            };
            match source {
                StepPayloadSource::Bytes(bytes) => {
                    let payload = step_payload(
                        session_id,
                        owner,
                        step,
                        artifact_id,
                        bytes.into(),
                        item_count,
                    )?;
                    self.publisher
                        .store_daemon_payload(payload, publish)
                        .await?;
                }
                StepPayloadSource::Reused {
                    session_id: original_session,
                    artifact_id: original,
                    ..
                } => {
                    let (hash, size, _) =
                        read_step_attachment(&self.publisher.reads, original_session, original)
                            .await?;
                    let payload =
                        step_payload(session_id, owner, step, artifact_id, (), item_count)?;
                    let manifest = self.publisher.daemon_manifest(payload, &hash, size);
                    self.publisher
                        .pipeline
                        .store(None, manifest, publish)
                        .await?;
                }
            }
            Ok(())
        })
    }

    fn read<'call>(
        &'call self,
        artifact_id: &'call ArtifactId,
    ) -> BoxFuture<'call, Result<Vec<u8>, PortError>> {
        let artifact_id = *artifact_id;
        Box::pin(async move {
            let (hash, size) = self
                .publisher
                .reads
                .read(ReadLength::Short, move |connection| {
                    let sql = format!(
                        "SELECT content_hash, size_bytes FROM artifact_manifests
                     WHERE id = ?1 AND {}",
                        step_manifest_sql()
                    );
                    Ok::<_, ArtifactError>(connection.prepare_cached(&sql)?.query_row(
                        [artifact_id.text().as_str()],
                        |row| {
                            Ok((
                                text_column(row, 0, ContentHash::from_stored)?,
                                unsigned_integer_column(row, 1)?,
                            ))
                        },
                    )?)
                })
                .await?;
            Ok(self
                .publisher
                .pipeline
                .payloads
                .read_bytes(&hash, size, None)
                .await?)
        })
    }

    fn delete<'call>(
        &'call self,
        artifact_id: &'call ArtifactId,
        owner: Option<WorkflowRunId>,
    ) -> BoxFuture<'call, Result<(), PortError>> {
        Box::pin(async move {
            let owner = owner.map(|run| run.text());
            let statements = remove_step_payloads(
                "id = @id AND
                 (@owner IS NULL OR json_extract(metadata, '$.workflowRunId') = @owner)",
                vec![
                    text_binding("@id", artifact_id.text().as_str()),
                    nullable_text_binding("@owner", owner.as_ref().map(UuidText::as_str)),
                ],
            );
            let removed = self.writer.write(statements).await?;
            for row in &removed[0].rows {
                self.reclaim(returned_text(row, 0)?).await?;
            }
            Ok(())
        })
    }
}

// A reused payload names the step that computed it, but belongs to the run replaying it.
// The manifest's run column is reserved for agent runs.
fn step_payload<Payload>(
    session_id: SessionId,
    owner: WorkflowRunId,
    step: &WorkflowStepKey,
    artifact_id: ArtifactId,
    payload: Payload,
    item_count: u64,
) -> serde_json::Result<DaemonPayload<Payload>> {
    Ok(DaemonPayload {
        artifact_id,
        session_id,
        run_id: None,
        artifact_type: ArtifactType::WorkflowOutput,
        payload,
        media_type: "application/json".to_owned(),
        metadata: serde_json::from_value(json!({
            "workflowRunId": owner,
            "workflowStep": step,
            "itemCount": item_count,
        }))?,
    })
}

impl RunPayloadCleanup for WorkflowPayloads {
    fn release(&self, runs: &[WorkflowRunId]) -> Vec<WriteStatement> {
        // Values explicitly kept by a workflow outlive the producing run. Saved files and
        // attachments have their own manifests, even when their bytes share a storage key.
        remove_step_payloads(
            "json_extract(metadata, '$.workflowRunId') IN (SELECT value FROM json_each(@runs))",
            vec![json_list_binding("@runs", &runs)],
        )
    }

    fn reclaim<'call>(&'call self, key: &'call str) -> BoxFuture<'call, Result<(), PortError>> {
        Box::pin(async move {
            let hash = ContentHash::from_stored(key.to_owned())?;
            self.publisher
                .pipeline
                .payloads
                .reclaim(&self.publisher.reads, hash)
                .await?;
            Ok(())
        })
    }
}

// Step payloads and tab snapshots are always JSON, with no preview pages.
fn remove_step_payloads(
    condition: &str,
    bindings: Vec<(Cow<'static, str>, rusqlite::types::Value)>,
) -> Vec<WriteStatement> {
    let selection = format!(
        "{} AND {condition}
           AND NOT EXISTS (SELECT 1 FROM workflow_node_state AS kept
                           WHERE kept.artifact_id = artifact_manifests.id)",
        step_manifest_sql()
    );
    let bindings = StatementBindings::Named(bindings);
    [
        format!(
            "DELETE FROM artifact_payload_refs WHERE manifest_id IN
             (SELECT id FROM artifact_manifests WHERE {selection}) RETURNING storage_path"
        ),
        format!("DELETE FROM artifact_manifests WHERE {selection}"),
    ]
    .into_iter()
    .map(|sql| WriteStatement {
        sql: Cow::Owned(sql),
        bindings: bindings.clone(),
        expected_row_count: None,
    })
    .collect()
}
