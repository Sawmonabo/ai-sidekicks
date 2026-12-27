//! The builder's unsaved drafts, one per saved workflow and one for a new workflow, so a draft
//! survives a reload of the window. Saving a version clears its workflow's draft in the same write.

use std::borrow::Cow;
use std::sync::Arc;

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::builder::{
    NewWorkflowDraft, SavedWorkflowDraft, WorkflowDraft, WorkflowDraftReadResponse,
    WorkflowDraftUpdateRequest, WorkflowDraftUpdateResponse,
};
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowDraftDocument, WorkflowNodeId,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{optional_safe_int_column, text_column};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};

use crate::definitions::library::live_definition_statement;
use crate::not_found::WorkflowNotFound;

/// The statements the store's reads run: the held draft.
pub const WORKFLOW_DRAFT_STORE_STATEMENT_CAPACITY: usize = 1;

// The key of the new workflow's draft, which names no definition.
const NEW_WORKFLOW_DRAFT_KEY: &str = "";

const SELECT_DRAFT_SQL: &str = "SELECT based_on_version_number, restored_version_number,
    document_json, updated_at
  FROM workflow_drafts WHERE definition_id = @definition_id";

// The left join represents an absent draft with all NULLs. Every stored draft has a
// document and a timestamp, so an explicit expectation of absence never matches one.
const CHECK_DRAFT_SQL: &str = "SELECT 1
  FROM (SELECT MAX(version_number) AS latest FROM workflow_versions
    WHERE definition_id = @definition_id)
  LEFT JOIN workflow_drafts AS held ON held.definition_id = @definition_id
  WHERE (@version IS NULL OR latest = @version)
    AND held.based_on_version_number IS @expected_base
    AND held.restored_version_number IS @expected_restored
    AND held.document_json IS @expected_document
    AND held.updated_at IS @expected_time";

const UPSERT_DRAFT_SQL: &str = "INSERT INTO workflow_drafts
    (definition_id, based_on_version_number, restored_version_number, document_json, updated_at)
  VALUES (@definition_id, @based_on_version_number, @restored_version_number,
    @document_json, @updated_at)
  ON CONFLICT (definition_id) DO UPDATE SET
    based_on_version_number = excluded.based_on_version_number,
    restored_version_number = excluded.restored_version_number,
    document_json = excluded.document_json,
    updated_at = excluded.updated_at";

const DELETE_DRAFT_SQL: &str = "DELETE FROM workflow_drafts WHERE definition_id = @definition_id";

const CLEAR_DRAFT_PIN_SQL: &str = "UPDATE workflow_drafts
  SET document_json = json_patch(document_json, json_object('pinData', json_object(@node_id, NULL))),
      updated_at = @updated_at
  WHERE definition_id = @definition_id
    AND EXISTS (SELECT 1 FROM json_each(document_json, '$.pinData') WHERE key = @node_id)";

/// Supersede only the local override for the node pinned or unpinned on the definition.
pub(crate) fn clear_draft_pin_statement(
    definition_id: WorkflowDefinitionId,
    node_id: &WorkflowNodeId,
    updated_at: &WireInstant,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(CLEAR_DRAFT_PIN_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@definition_id", definition_id.text().as_str()),
            text_binding("@node_id", node_id.as_str()),
            text_binding("@updated_at", updated_at.as_str()),
        ]),
        expected_row_count: None,
    }
}

/// Why a draft was not read or stored; a refused store keeps nothing.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WorkflowDraftError {
    /// The saved workflow the draft names is not in the library (`workflow.definition.notFound`).
    #[error(transparent)]
    NotFound(#[from] WorkflowNotFound),
    /// Recovery found a newer version or a draft different from the one it read.
    #[error("The workflow or its draft changed")]
    Changed,
    /// The writer did not keep the draft.
    #[error("the workflow draft's write was not kept")]
    Write(#[from] WriteError),
    /// SQLite refused the read, or a stored value did not read as its type.
    #[error("a read of a workflow draft failed")]
    Database(#[from] rusqlite::Error),
    /// The read pool is closed, a connection did not open, or the read's blocking task did not
    /// finish.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
}

/// Holds the builder's drafts in `workflow_drafts`, reading through the daemon's read pool and
/// writing through its writer. Ordinary edits replace the draft whole. Recovery can require
/// the saved version and the exact draft it observed to still be current.
pub(crate) struct WorkflowDraftStore {
    pool: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
}

impl WorkflowDraftStore {
    /// The store reading through `pool` and writing through `writer`.
    pub(crate) fn new(pool: Arc<DatabaseReadPool>, writer: Arc<DatabaseWriter>) -> Self {
        Self { pool, writer }
    }

    /// The draft of the named workflow, or of the new workflow with no id; `draft` is `None` when
    /// none is held. Fails with [`WorkflowDraftError::Database`] or [`WorkflowDraftError::Pool`]
    /// when the read does.
    pub(crate) async fn read(
        &self,
        definition_id: Option<WorkflowDefinitionId>,
    ) -> Result<WorkflowDraftReadResponse, WorkflowDraftError> {
        let draft = self
            .pool
            .read(ReadLength::Short, move |connection| {
                Ok::<_, WorkflowDraftError>(read_draft(connection, definition_id)?)
            })
            .await?;
        Ok(WorkflowDraftReadResponse { draft })
    }

    /// Replaces the draft the request names and answers when it was stored, once committed. Fails
    /// with [`WorkflowDraftError::NotFound`] for a saved workflow that is not in the library,
    /// with [`WorkflowDraftError::Changed`] for a recovery whose inputs changed and
    /// with [`WorkflowDraftError::Write`] when the write is not kept.
    pub(crate) async fn update(
        &self,
        request: &WorkflowDraftUpdateRequest,
    ) -> Result<WorkflowDraftUpdateResponse, WorkflowDraftError> {
        let mut updated_at = WireInstant::now();
        // Even a retry of the same document must supersede an unanswered save.
        if let WorkflowDraftUpdateRequest::Saved(saved) = request
            && let Some(Some(held)) = &saved.expected_draft
            && held.updated_at.as_str() >= updated_at.as_str()
        {
            updated_at = held
                .updated_at
                .timestamp()
                .and_then(|time| time.checked_add(jiff::SignedDuration::from_millis(1)).ok())
                .and_then(WireInstant::from_timestamp)
                .ok_or(WorkflowDraftError::Changed)?;
        }
        let (definition_id, based_on_version_number, restored_version_number, document) =
            match request {
                WorkflowDraftUpdateRequest::Saved(saved) => (
                    Some(saved.definition_id),
                    saved.based_on_version_number,
                    saved.restored_version_number,
                    &saved.document,
                ),
                WorkflowDraftUpdateRequest::New(new) => (None, None, None, &new.document),
            };
        let document_json =
            serde_json::to_string(document).expect("a draft document writes as JSON");
        let definition_text = definition_id.map(|id| id.text());
        let version = |number| Value::Integer(i64::from(number));
        let upsert = WriteStatement {
            sql: Cow::Borrowed(UPSERT_DRAFT_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@definition_id", draft_key(definition_text.as_ref())),
                (
                    Cow::Borrowed("@based_on_version_number"),
                    based_on_version_number.map_or(Value::Null, version),
                ),
                (
                    Cow::Borrowed("@restored_version_number"),
                    restored_version_number.map_or(Value::Null, version),
                ),
                (Cow::Borrowed("@document_json"), Value::Text(document_json)),
                text_binding("@updated_at", updated_at.as_str()),
            ]),
            expected_row_count: None,
        };
        match request {
            WorkflowDraftUpdateRequest::New(_) => {
                self.writer.write(vec![upsert]).await?;
            }
            WorkflowDraftUpdateRequest::Saved(saved) => {
                let definition_id = saved.definition_id;
                let mut statements = vec![live_definition_statement(definition_id)];
                if let Some(held) = &saved.expected_draft {
                    let version = saved
                        .based_on_version_number
                        .ok_or(WorkflowDraftError::Changed)?;
                    statements.push(
                        check_saved_draft(definition_id, Some(version), held.as_deref())
                            .ok_or(WorkflowDraftError::Changed)?,
                    );
                }
                statements.push(upsert);
                match self.writer.write(statements).await {
                    Ok(_) => {}
                    Err(WriteError::Refused {
                        statement_index: 0, ..
                    }) => {
                        return Err(WorkflowNotFound::Definition { definition_id }.into());
                    }
                    Err(WriteError::Refused { .. }) => return Err(WorkflowDraftError::Changed),
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(WorkflowDraftUpdateResponse { updated_at })
    }
}

/// Guard a builder save or recovery write inside its transaction. A recovery also
/// checks the version here. A save already checked it when updating the definition.
pub(crate) fn check_saved_draft(
    definition_id: WorkflowDefinitionId,
    version: Option<SafeInt<1>>,
    held: Option<&SavedWorkflowDraft>,
) -> Option<WriteStatement> {
    if held.is_some_and(|draft| draft.definition_id != definition_id) {
        return None;
    }
    Some(check_draft_statement(
        definition_id.text().as_str(),
        version,
        held.and_then(|draft| draft.based_on_version_number),
        held.and_then(|draft| draft.restored_version_number),
        held.map(|draft| (&draft.document, &draft.updated_at)),
    ))
}

/// Guard creation against replacing the draft for another new workflow.
pub(crate) fn check_new_draft(held: Option<&NewWorkflowDraft>) -> WriteStatement {
    check_draft_statement(
        NEW_WORKFLOW_DRAFT_KEY,
        None,
        None,
        None,
        held.map(|draft| (&draft.document, &draft.updated_at)),
    )
}

fn check_draft_statement(
    key: &str,
    version: Option<SafeInt<1>>,
    base: Option<SafeInt<1>>,
    restored: Option<SafeInt<1>>,
    held: Option<(&WorkflowDraftDocument, &WireInstant)>,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(CHECK_DRAFT_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@definition_id", key),
            (
                Cow::Borrowed("@version"),
                Value::from(version.map(i64::from)),
            ),
            (
                Cow::Borrowed("@expected_base"),
                Value::from(base.map(i64::from)),
            ),
            (
                Cow::Borrowed("@expected_restored"),
                Value::from(restored.map(i64::from)),
            ),
            (
                Cow::Borrowed("@expected_document"),
                Value::from(held.map(|(document, _)| {
                    serde_json::to_string(document).expect("a draft document writes as JSON")
                })),
            ),
            (
                Cow::Borrowed("@expected_time"),
                Value::from(held.map(|(_, time)| time.as_str().to_owned())),
            ),
        ]),
        expected_row_count: Some(1),
    }
}

/// The held draft `definition_id` names, or the new workflow's with none.
pub(crate) fn read_draft(
    connection: &Connection,
    definition_id: Option<WorkflowDefinitionId>,
) -> rusqlite::Result<Option<WorkflowDraft>> {
    let definition_text = definition_id.map(|id| id.text());
    let mut statement = connection.prepare_cached(SELECT_DRAFT_SQL)?;
    statement
        .query_row(
            named_params! { "@definition_id": draft_key(definition_text.as_ref()) },
            |row| {
                let document: WorkflowDraftDocument =
                    text_column(row, 2, |text| serde_json::from_str(&text))?;
                let updated_at = text_column(row, 3, WireInstant::try_from)?;
                let Some(definition_id) = definition_id else {
                    return Ok(WorkflowDraft::New(NewWorkflowDraft {
                        definition_id: None,
                        based_on_version_number: None,
                        restored_version_number: None,
                        document,
                        updated_at,
                    }));
                };
                Ok(WorkflowDraft::Saved(SavedWorkflowDraft {
                    definition_id,
                    based_on_version_number: optional_safe_int_column(row, 0)?,
                    restored_version_number: optional_safe_int_column(row, 1)?,
                    document,
                    updated_at,
                }))
            },
        )
        .optional()
}

impl From<WorkflowDraftError> for HandlerError {
    /// Failed preconditions are refusals. Storage failures are faults in the daemon.
    fn from(error: WorkflowDraftError) -> Self {
        match error {
            WorkflowDraftError::NotFound(not_found) => Self::Refused(not_found.into()),
            WorkflowDraftError::Changed => Self::Refused(DomainError::new(
                error.to_string(),
                RefusalCode::WorkflowDraftChanged,
            )),
            fault @ (WorkflowDraftError::Write(_)
            | WorkflowDraftError::Database(_)
            | WorkflowDraftError::Pool(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

/// The statement that clears a saved workflow's draft, or with no id the new workflow's, for a save
/// or a delete to run inside its own write.
pub(crate) fn clear_workflow_draft_statement(
    definition_id: Option<WorkflowDefinitionId>,
) -> WriteStatement {
    let definition_text = definition_id.map(|id| id.text());
    WriteStatement {
        sql: Cow::Borrowed(DELETE_DRAFT_SQL),
        bindings: StatementBindings::Named(vec![text_binding(
            "@definition_id",
            draft_key(definition_text.as_ref()),
        )]),
        expected_row_count: None,
    }
}

// The key a draft is held under: its saved workflow's id, or the new workflow's key with none.
fn draft_key(definition_text: Option<&UuidText>) -> &str {
    definition_text.map_or(NEW_WORKFLOW_DRAFT_KEY, UuidText::as_str)
}
