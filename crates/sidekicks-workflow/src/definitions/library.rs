//! Reads of the one workflow library: a definition with its document at a version, the list of
//! every workflow not deleted with its paging cursor, and whether a name is held, compared by its
//! case fold. The statements a write runs inside itself to check a name and a workflow are built
//! here too.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, Row, named_params};
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::record::Record;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::builder::{
    WorkflowWebhookActivity, WorkflowWebhookDates, WorkflowWebhookGenerationId,
    WorkflowWebhookLastFire,
};
use sidekicks_contracts::workflow::definition::document::{
    WORKFLOW_NAME_MAX_LEN, WorkflowDefinitionId, WorkflowDocument, WorkflowDocumentHashedBody,
    WorkflowName, WorkflowTriggerNode, WorkflowVersionId,
};
use sidekicks_contracts::workflow::definition::item::WorkflowPinnedItem;
use sidekicks_contracts::workflow::definition::methods::{
    WorkflowDefinitionLastRun, WorkflowDefinitionListCursor, WorkflowDefinitionListRequest,
    WorkflowDefinitionListResponse, WorkflowDefinitionReadRequest, WorkflowDefinitionReadResponse,
    WorkflowDefinitionReadWithWebhookToken, WorkflowDefinitionReadWithoutWebhookToken,
    WorkflowDefinitionSummary, WorkflowSkippedFire,
};
use sidekicks_contracts::workflow::definition::versions::WorkflowCodePackageWarning;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::status::WorkflowRunStatus;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::text_cut::cut_to_code_points;
use sidekicks_store::database::connection::read_pool::DatabaseReadError;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, safe_int_column, text_column,
};
use sidekicks_store::database::writer::messages::WriteRead;

use crate::definitions::errors::DefinitionTooLarge;
use crate::definitions::stored_document::{
    StoredDocumentError, StoredWorkflowDocumentColumns, parse_stored_workflow_body,
    read_stored_workflow_document,
};
use crate::not_found::{WorkflowNotFound, WorkflowVersionAddress};
use crate::packages::locks::CodeLocks;
use crate::runs::invalid_cursor::{UnresolvableCursorReason, WorkflowCursorUnresolvable};
use crate::runs::record::column;

/// The name holder, document and webhook reads, list and cursor check, changed row and feed filter.
pub const WORKFLOW_LIBRARY_STATEMENT_CAPACITY: usize = 7;

// A definition never has the empty id, so binding it excludes no workflow.
const NO_DEFINITION_EXCLUDED: &str = "";

const NAME_HOLDER_SQL: &str = "SELECT id FROM workflow_definitions
  WHERE name_folded = @name_folded AND deleted_at IS NULL AND id <> @except_definition_id
  LIMIT 1";

const LIVE_DEFINITION_SQL: &str =
    "SELECT 1 FROM workflow_definitions WHERE id = @definition_id AND deleted_at IS NULL";

// One row for any workflow ever created, deleted or not: a deleted workflow keeps its row, so the
// cursor naming the last of a page still finds it.
const CREATED_DEFINITION_SQL: &str = "SELECT 1 FROM workflow_definitions WHERE id = @definition_id";

// The inspector follows live calls without copying the workflow document, layout or locks.
const WEBHOOK_SQL: &str = "SELECT version.id AS version_id,
    definition.webhook_last_fire_at, definition.webhook_last_fire_outcome,
    token.generation_id, token.created_at AS webhook_token_created_at,
    token.last_used_at AS webhook_token_last_used_at
  FROM workflow_definitions definition
  JOIN workflow_versions version ON version.definition_id = definition.id
  LEFT JOIN workflow_webhook_tokens token ON token.definition_id = definition.id
  WHERE definition.id = @definition_id AND definition.deleted_at IS NULL
    AND json_extract(definition.definition_body, '$.trigger.kind') = 'trigger.webhook'
  ORDER BY version.version_number DESC LIMIT 1";

// One statement, so the definition, its version and its token are read from one snapshot. The
// latest document carries live layout, pins and tags. An older document follows the immutable
// version read, including its own layout and no later pins or tags.
const READ_DEFINITION_SQL: &str = "WITH latest AS (
    SELECT MAX(version_number) AS number FROM workflow_versions WHERE definition_id = @definition_id
  )
  SELECT definition.layout_json AS definition_layout_json,
    CASE WHEN version.version_number = latest.number
      THEN definition.pin_data_json END AS pin_data_json,
    CASE WHEN version.version_number = latest.number THEN definition.tags END AS tags,
    definition.permission_level, definition.background_browser, definition.provider,
    definition.webhook_last_fire_at, definition.webhook_last_fire_outcome,
    definition.created_at, definition.deleted_at,
    version.id AS version_id, version.version_number, version.content_hash, version.code_locks_json,
    version.schema_version, version.definition_body, version.layout_json AS version_layout_json,
    version.created_at AS version_created_at,
    latest.number AS latest_version_number, version.version_number = latest.number AS is_latest,
    token.generation_id, token.created_at AS webhook_token_created_at,
    token.last_used_at AS webhook_token_last_used_at
  FROM latest
  JOIN workflow_definitions definition ON definition.id = @definition_id
  JOIN workflow_versions version ON version.definition_id = definition.id
    AND version.version_number = COALESCE(@version_number, latest.number)
  LEFT JOIN workflow_webhook_tokens token ON token.definition_id = definition.id";

// The row opens the last run started. The failure filter follows the last finish instead:
// overlapping runs can end in either order, and a parked failure has no finish yet.
const DEFINITION_ROWS: &str = "SELECT definition.id, definition.name,
    definition.content_hash, definition.tags, definition.created_at,
    json_extract(definition.definition_body, '$.trigger') AS trigger_node,
    latest.id AS latest_version_id, latest.version_number AS latest_version_number,
    definition.updated_at,
    armed.config_hash, armed.enabled,
    armed.next_fire_at, armed.last_skipped_at, armed.running_since, armed.last_missed_fire_json,
    (SELECT COUNT(*) FROM workflow_runs run
      JOIN workflow_versions run_version ON run_version.id = run.workflow_version_id
      WHERE run_version.definition_id = definition.id) AS run_count,
    (SELECT run.status FROM workflow_runs run
      JOIN workflow_versions run_version ON run_version.id = run.workflow_version_id
      WHERE run_version.definition_id = definition.id AND run.finished_at IS NOT NULL
      ORDER BY run.finished_at DESC, run.started_at DESC, run.id DESC LIMIT 1
    ) AS last_terminal_status,
    last_run.id AS last_run_id, last_run.status AS last_run_status,
    last_run.started_at AS last_run_started_at
  FROM workflow_definitions definition
  JOIN workflow_versions latest ON latest.id = (
    SELECT id FROM workflow_versions WHERE definition_id = definition.id
    ORDER BY version_number DESC LIMIT 1
  )
  LEFT JOIN workflow_triggers armed ON armed.definition_id = definition.id
    AND armed.node_id = json_extract(definition.definition_body, '$.trigger.id')
  LEFT JOIN workflow_runs last_run ON last_run.id = (
    SELECT run.id FROM workflow_runs run
      JOIN workflow_versions run_version ON run_version.id = run.workflow_version_id
      WHERE run_version.definition_id = definition.id
      ORDER BY run.started_at DESC, run.id DESC LIMIT 1
  )
  WHERE definition.deleted_at IS NULL";

static LIST_DEFINITIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{DEFINITION_ROWS} AND (@cursor IS NULL OR definition.id > @cursor)
     ORDER BY definition.id LIMIT @row_limit"
    )
});
static SUMMARY_SQL: LazyLock<String> =
    LazyLock::new(|| format!("{DEFINITION_ROWS} AND definition.id = @definition_id"));

// SQLite reads a negative limit as no limit.
const NO_ROW_LIMIT: i64 = -1;

/// Why a library read failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WorkflowLibraryError {
    /// No workflow, or no version of it, answers to the request (`workflow.definition.notFound`,
    /// `workflow.version.notFound`).
    #[error(transparent)]
    NotFound(#[from] WorkflowNotFound),
    /// The list cursor is not one this library wrote, or names no workflow it holds
    /// (`workflow.cursorUnresolvable`).
    #[error(transparent)]
    CursorUnresolvable(#[from] WorkflowCursorUnresolvable),
    /// The stored document did not read as its contract type.
    #[error("the stored workflow document does not read")]
    StoredDocument(#[from] StoredDocumentError),
    /// A stored document could not be encoded for export.
    #[error("the stored workflow cannot be exported")]
    Export(#[from] sidekicks_contracts::canonical_json::CanonicalizationRefusal),
    /// The pool could not provide a read connection.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// SQLite failed the read, or a stored value did not read as its type.
    #[error("reading the workflow library failed")]
    Database(#[from] rusqlite::Error),
}

impl From<WorkflowLibraryError> for HandlerError {
    fn from(error: WorkflowLibraryError) -> Self {
        match error {
            WorkflowLibraryError::NotFound(missing) => Self::Refused(missing.into()),
            WorkflowLibraryError::CursorUnresolvable(cursor) => Self::Refused(cursor.into()),
            fault @ (WorkflowLibraryError::Export(_)
            | WorkflowLibraryError::Pool(_)
            | WorkflowLibraryError::StoredDocument(_)
            | WorkflowLibraryError::Database(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

/// The statement a save runs first, inside its own write, to refuse a name another workflow in the
/// library holds; the write is refused unless it returns no row. `except_definition_id` is the
/// workflow being saved, whose own name is no conflict.
pub(crate) fn name_holder_statement(
    name_folded: &str,
    except_definition_id: Option<WorkflowDefinitionId>,
) -> WriteStatement {
    let except_text = except_definition_id.map(|id| id.text());
    WriteStatement {
        sql: Cow::Borrowed(NAME_HOLDER_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@name_folded", name_folded),
            text_binding(
                "@except_definition_id",
                except_text
                    .as_ref()
                    .map_or(NO_DEFINITION_EXCLUDED, |text| text.as_str()),
            ),
        ]),
        expected_row_count: Some(0),
    }
}

/// The statement a write to a saved workflow runs first, inside that write, so a delete cannot
/// land between the check and the change; the write is refused unless it returns the one row a
/// workflow in the library returns.
pub(crate) fn live_definition_statement(definition_id: WorkflowDefinitionId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(LIVE_DEFINITION_SQL),
        bindings: StatementBindings::Named(vec![text_binding(
            "@definition_id",
            definition_id.text().as_str(),
        )]),
        expected_row_count: Some(1),
    }
}

/// The statement a write runs first, inside that write, to refuse a workflow never created; the
/// write is refused unless it returns the one row every workflow ever created returns, deleted or
/// not.
pub(crate) fn created_definition_statement(definition_id: WorkflowDefinitionId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(CREATED_DEFINITION_SQL),
        bindings: StatementBindings::Named(vec![text_binding(
            "@definition_id",
            definition_id.text().as_str(),
        )]),
        expected_row_count: Some(1),
    }
}

/// True for every workflow that ever existed, even after deletion.
pub(super) fn definition_was_created(
    reader: &Connection,
    definition_id: WorkflowDefinitionId,
) -> rusqlite::Result<bool> {
    reader
        .prepare_cached(CREATED_DEFINITION_SQL)?
        .exists(named_params! { "@definition_id": definition_id.text().as_str() })
}

/// The selected document and its position, without the inspector's webhook or package metadata.
pub(crate) struct DocumentVersion {
    /// The immutable version used for a start or a comparison.
    pub(crate) id: WorkflowVersionId,
    /// The selected version number.
    pub(crate) number: SafeInt<1>,
    /// The latest version number in the same snapshot.
    pub(crate) latest_number: SafeInt<1>,
    /// The workflow including the layout for this version.
    pub(crate) document: WorkflowDocument,
}

/// Reads the one workflow library on one of the daemon's read connections, which sees each write
/// once it has committed.
pub(crate) struct WorkflowLibrary<'connection> {
    /// A read-only connection.
    reader: &'connection Connection,
}

impl<'connection> WorkflowLibrary<'connection> {
    /// A library reading through `reader`, one of the daemon's read-only connections.
    pub(crate) fn new(reader: &'connection Connection) -> Self {
        Self { reader }
    }

    /// The workflow holding `name`, compared by its case fold, excluding the one being edited.
    pub(crate) fn name_holder(
        &self,
        name: &str,
        except_definition_id: Option<WorkflowDefinitionId>,
    ) -> rusqlite::Result<Option<WorkflowDefinitionId>> {
        let except_text = except_definition_id.map(|id| id.text());
        let mut statement = self.reader.prepare_cached(NAME_HOLDER_SQL)?;
        statement
            .query_row(
                named_params! {
                    "@name_folded": fold_name(name),
                    "@except_definition_id": except_text
                        .as_ref()
                        .map_or(NO_DEFINITION_EXCLUDED, |text| text.as_str()),
                },
                |row| text_column(row, 0, |text| WorkflowDefinitionId::new(&text)),
            )
            .optional()
    }

    /// The first of `<name> copy`, `<name> copy 2`, `<name> copy 3` and on that no workflow holds,
    /// `name` cut short where the whole would pass a workflow name's bound. Fails only when SQLite
    /// fails a read.
    pub(crate) fn first_free_duplicate_name(&self, name: &str) -> rusqlite::Result<WorkflowName> {
        let mut suffix = String::from(" copy");
        let mut ordinal: u64 = 2;
        loop {
            // The suffix is ASCII, so its byte length is its count of code points.
            let base = cut_to_code_points(name, WORKFLOW_NAME_MAX_LEN - suffix.len());
            let candidate = format!("{base}{suffix}");
            if self.name_holder(&candidate, None)?.is_none() {
                return Ok(WorkflowName::new(candidate)
                    .expect("a cut name and its suffix fit a workflow name's bound"));
            }
            suffix = format!(" copy {ordinal}");
            ordinal += 1;
        }
    }

    /// One definition at the version the request names, else at its latest, with its document,
    /// permission level, background browser, provider, last webhook fire and webhook token dates;
    /// a deleted workflow still reads. Fails with [`WorkflowLibraryError::NotFound`] when no such
    /// workflow or version exists, [`WorkflowLibraryError::StoredDocument`] when the stored
    /// document does not read, and [`WorkflowLibraryError::Database`] when SQLite fails or a
    /// stored value does not read.
    pub(crate) fn read(
        &self,
        request: &WorkflowDefinitionReadRequest,
    ) -> Result<WorkflowDefinitionReadResponse, WorkflowLibraryError> {
        self.with_version(request, |row| {
            read_definition_from_row(request.definition_id, row, None)
        })
    }

    /// Reads just the document and its identity for tools and expression preview.
    /// Fails if the workflow or version is absent, or its stored fields are unreadable.
    pub(crate) fn document_version(
        &self,
        definition_id: WorkflowDefinitionId,
        version: Option<SafeInt<1>>,
    ) -> Result<DocumentVersion, WorkflowLibraryError> {
        let request = WorkflowDefinitionReadRequest {
            definition_id,
            version,
        };
        match self.with_version(&request, |row| {
            Ok(DocumentVersion {
                id: version_id_from_row(row)?,
                number: safe_int_column(row, column(row, "version_number")?)?,
                latest_number: safe_int_column(row, column(row, "latest_version_number")?)?,
                document: document_from_row(row, None)?,
            })
        }) {
            // Keep the tool's distinct missing-workflow reply even for a numbered request.
            Err(WorkflowLibraryError::NotFound(WorkflowNotFound::Version(_)))
                if !definition_was_created(self.reader, definition_id)? =>
            {
                Err(WorkflowNotFound::Definition { definition_id }.into())
            }
            result => result,
        }
    }

    /// Resolves an earlier version for a diff without decoding its body twice.
    /// Fails if the version is missing or its stored identity is invalid.
    pub(crate) fn version_id(
        &self,
        definition_id: WorkflowDefinitionId,
        number: SafeInt<1>,
    ) -> Result<WorkflowVersionId, WorkflowLibraryError> {
        self.with_version(
            &WorkflowDefinitionReadRequest {
                definition_id,
                version: Some(number),
            },
            |row| Ok(version_id_from_row(row)?),
        )
    }

    /// Reads the saved webhook, refusing a removed workflow or a different trigger.
    pub(crate) fn webhook(
        &self,
        definition_id: WorkflowDefinitionId,
    ) -> Result<WorkflowWebhookActivity, WorkflowLibraryError> {
        Ok(self
            .reader
            .prepare_cached(WEBHOOK_SQL)?
            .query_row(
                named_params! { "@definition_id": definition_id.text().as_str() },
                |row| webhook_from_row(definition_id, row),
            )
            .optional()?
            .ok_or(WorkflowNotFound::Definition { definition_id })?)
    }

    /// Reads the requested version with its current or historical layout from one snapshot.
    pub(super) fn with_version<T>(
        &self,
        request: &WorkflowDefinitionReadRequest,
        read: impl FnOnce(&Row<'_>) -> Result<T, WorkflowLibraryError>,
    ) -> Result<T, WorkflowLibraryError> {
        let definition_id = request.definition_id;
        let definition_text = definition_id.text();
        let mut statement = self.reader.prepare_cached(READ_DEFINITION_SQL)?;
        let mut rows = statement.query(named_params! {
            "@definition_id": definition_text.as_str(),
            "@version_number": request.version.map(i64::from),
        })?;
        let Some(row) = rows.next()? else {
            return Err(match request.version {
                None => WorkflowNotFound::Definition { definition_id },
                Some(version_number) => WorkflowNotFound::Version(WorkflowVersionAddress::Number {
                    definition_id,
                    version_number,
                }),
            }
            .into());
        };
        read(row)
    }

    /// Whether the definition can be followed in the current library.
    pub(crate) fn contains(&self, definition_id: WorkflowDefinitionId) -> rusqlite::Result<bool> {
        self.reader
            .prepare_cached(LIVE_DEFINITION_SQL)?
            .exists([definition_id.text().as_str()])
    }

    /// Reads a changed library row at delivery time. A later delete supersedes the change.
    pub(crate) fn summary(
        &self,
        definition_id: WorkflowDefinitionId,
    ) -> rusqlite::Result<Option<WorkflowDefinitionSummary>> {
        self.reader
            .prepare_cached(&SUMMARY_SQL)?
            .query_row([definition_id.text().as_str()], library_entry_from_row)
            .optional()
    }

    /// One page of every workflow not deleted, in id order, after the workflow the request's cursor
    /// names; with no limit the page holds every workflow after it. Fails with
    /// [`WorkflowLibraryError::CursorUnresolvable`] for a cursor that is not a workflow id in the
    /// form this library writes, or one no workflow row holds, and with
    /// [`WorkflowLibraryError::Database`] when SQLite fails or a stored value does not read.
    pub(crate) fn list(
        &self,
        request: &WorkflowDefinitionListRequest,
    ) -> Result<WorkflowDefinitionListResponse, WorkflowLibraryError> {
        let after = request
            .cursor
            .as_ref()
            .map(|cursor| self.resolve_list_cursor(cursor))
            .transpose()?;
        let after_text = after.map(|id| id.text());
        let page_size = request.limit.map(|limit| {
            usize::try_from(limit.get()).expect("a safe integer limit fits the platform's sizes")
        });
        // One row past the page says whether another page follows.
        let row_limit = request
            .limit
            .map_or(NO_ROW_LIMIT, |limit| i64::from(limit).saturating_add(1));
        let mut statement = self.reader.prepare_cached(&LIST_DEFINITIONS_SQL)?;
        let mut rows = statement.query(named_params! {
            "@cursor": after_text.as_ref().map(UuidText::as_str),
            "@row_limit": row_limit,
        })?;
        let mut definitions = Vec::new();
        let mut has_more = false;
        while let Some(row) = rows.next()? {
            if page_size.is_some_and(|page_size| definitions.len() == page_size) {
                has_more = true;
                break;
            }
            definitions.push(library_entry_from_row(row)?);
        }
        let next_cursor = if has_more {
            definitions
                .last()
                .map(|last: &WorkflowDefinitionSummary| encode_list_cursor(last.id))
        } else {
            None
        };
        Ok(WorkflowDefinitionListResponse {
            definitions,
            next_cursor,
        })
    }

    // The workflow a list cursor names. The cursor must be an id in the lowercase form the
    // library writes, since ids compare as text, and a workflow row must hold it.
    fn resolve_list_cursor(
        &self,
        cursor: &WorkflowDefinitionListCursor,
    ) -> Result<WorkflowDefinitionId, WorkflowLibraryError> {
        let refuse = |reason| WorkflowCursorUnresolvable::new(cursor.as_str(), reason);
        let definition_id = WorkflowDefinitionId::new(cursor.as_str())
            .map_err(|_not_an_id| refuse(UnresolvableCursorReason::NotWritten))?;
        if encode_list_cursor(definition_id).as_str() != cursor.as_str() {
            return Err(refuse(UnresolvableCursorReason::NotWritten).into());
        }
        if definition_was_created(self.reader, definition_id)? {
            Ok(definition_id)
        } else {
            Err(refuse(UnresolvableCursorReason::NoDefinition).into())
        }
    }
}

// The cursor naming the workflow a page ended on, which a later page starts after.
fn encode_list_cursor(definition_id: WorkflowDefinitionId) -> WorkflowDefinitionListCursor {
    WorkflowDefinitionListCursor::new(definition_id.text().as_str().to_owned())
        .expect("a workflow id's 36 characters lie inside the cursor's bound")
}

/// The latest canvas includes layout-only edits. Older versions retain their snapshots.
pub(super) fn layout_column(row: &Row<'_>) -> rusqlite::Result<usize> {
    let is_latest: bool = row.get(column(row, "is_latest")?)?;
    let alias = if is_latest {
        "definition_layout_json"
    } else {
        "version_layout_json"
    };
    column(row, alias)
}

fn version_id_from_row(row: &Row<'_>) -> rusqlite::Result<WorkflowVersionId> {
    text_column(row, column(row, "version_id")?, |text| {
        WorkflowVersionId::new(&text)
    })
}

fn document_from_row(
    row: &Row<'_>,
    bound: Option<WorkflowDocumentHashedBody>,
) -> Result<WorkflowDocument, WorkflowLibraryError> {
    let layout_json: Option<String> = row.get(layout_column(row)?)?;
    let pin_data_json: Option<String> = row.get(column(row, "pin_data_json")?)?;
    let tags_json: Option<String> = row.get(column(row, "tags")?)?;
    let schema_version: String = row.get(column(row, "schema_version")?)?;
    let body = match bound {
        Some(body) => body,
        None => {
            parse_stored_workflow_body(&row.get::<_, String>(column(row, "definition_body")?)?)?
        }
    };
    Ok(read_stored_workflow_document(
        StoredWorkflowDocumentColumns {
            schema_version: &schema_version,
            body,
            layout_json: layout_json.as_deref(),
            pin_data_json: pin_data_json.as_deref(),
            tags_json: tags_json.as_deref(),
        },
    )?)
}

fn read_definition_from_row(
    definition_id: WorkflowDefinitionId,
    row: &Row<'_>,
    prepared: Option<PreparedVersion>,
) -> Result<WorkflowDefinitionReadResponse, WorkflowLibraryError> {
    let (document, package_warnings) = match prepared {
        Some(version) => (
            document_from_row(row, Some(version.body))?,
            version.warnings,
        ),
        None => {
            let document = document_from_row(row, None)?;
            let locks: CodeLocks = text_column(row, column(row, "code_locks_json")?, |text| {
                serde_json::from_str(&text)
            })?;
            let warnings = locks.warnings(&document.nodes);
            (document, warnings)
        }
    };
    let webhook = webhook_from_row(definition_id, row)?;
    let is_webhook = row.get::<_, bool>(column(row, "is_latest")?)?
        && document.trigger.kind.0.as_str() == "trigger.webhook";
    let read = WorkflowDefinitionReadWithoutWebhookToken {
        package_warnings,
        id: definition_id,
        name: NonEmptyText::new(document.name.as_str().to_owned())
            .expect("a workflow name has at least one character"),
        version_number: safe_int_column(row, column(row, "version_number")?)?,
        workflow_version_id: webhook.workflow_version_id,
        content_hash: text_column(row, column(row, "content_hash")?, closed_word)?,
        document,
        permission_level: text_column(row, column(row, "permission_level")?, closed_word)?,
        background_browser: text_column(row, column(row, "background_browser")?, closed_word)?,
        provider: optional_text_column(row, column(row, "provider")?, closed_word::<ProviderId>)?,
        created_at: text_column(row, column(row, "created_at")?, WireInstant::try_from)?,
        webhook_last_fire: if is_webhook { webhook.last_fire } else { None },
        deleted_at: optional_text_column(row, column(row, "deleted_at")?, WireInstant::try_from)?,
        webhook_token_created_at: None,
        webhook_token_last_used_at: None,
    };
    Ok(match webhook.dates.filter(|_| is_webhook) {
        None => WorkflowDefinitionReadResponse::WithoutWebhookToken(read),
        Some(dates) => WorkflowDefinitionReadResponse::WithWebhookToken(
            WorkflowDefinitionReadWithWebhookToken {
                id: read.id,
                name: read.name,
                version_number: read.version_number,
                workflow_version_id: read.workflow_version_id,
                content_hash: read.content_hash,
                document: read.document,
                package_warnings: read.package_warnings,
                permission_level: read.permission_level,
                background_browser: read.background_browser,
                provider: read.provider,
                created_at: read.created_at,
                webhook_last_fire: read.webhook_last_fire,
                deleted_at: read.deleted_at,
                webhook_token_created_at: dates.created_at,
                webhook_token_last_used_at: dates.last_used_at,
            },
        ),
    })
}

/// The immutable parts of a save, prepared before admission to avoid parsing the body
/// and potentially large lock graph again on the writer.
pub(super) struct PreparedVersion {
    body: WorkflowDocumentHashedBody,
    warnings: Vec<WorkflowCodePackageWarning>,
}

impl PreparedVersion {
    /// Parse the same canonical bytes the next read will see. Number spellings in
    /// the author's request can change when the body is canonicalized.
    pub(super) fn new(
        canonical_body: &str,
        locks: &CodeLocks,
    ) -> Result<Self, StoredDocumentError> {
        let body = parse_stored_workflow_body(canonical_body)?;
        Ok(Self {
            warnings: locks.warnings(&body.nodes),
            body,
        })
    }
}

/// The version a committed save returns, including any pins retained in the write.
pub(super) struct SavedVersion {
    /// New or retained version.
    pub(super) workflow_version_id: WorkflowVersionId,
    /// Position in the history.
    pub(super) version_number: SafeInt<1>,
    /// Original save time of this version.
    pub(super) created_at: WireInstant,
    /// Pins after merging any draft changes.
    pub(super) pin_data: Record<String, Vec<WorkflowPinnedItem>>,
    /// Warnings included in the checked reply.
    pub(super) package_warnings: Vec<WorkflowCodePackageWarning>,
}

/// Check the ordinary read inside this write's savepoint. A competing layout edit,
/// retained pins and a save that keeps the previous version all affect the actual reply.
pub(super) fn checked_definition(
    reader: WriteRead<'_>,
    definition_id: WorkflowDefinitionId,
    prepared: Option<PreparedVersion>,
    field: &'static str,
) -> rusqlite::Result<SavedVersion> {
    reader.query_row(
        READ_DEFINITION_SQL,
        named_params! {
            "@definition_id": definition_id.text().as_str(),
            "@version_number": None::<i64>,
        },
        |row| {
            let index = column(row, "definition_body")?;
            let response =
                read_definition_from_row(definition_id, row, prepared).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        index,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?;
            if !response.fits_after_edits() {
                return Err(rusqlite::Error::FromSqlConversionFailure(
                    index,
                    rusqlite::types::Type::Text,
                    Box::new(DefinitionTooLarge(field)),
                ));
            }
            let (workflow_version_id, version_number, pins, package_warnings) = match response {
                WorkflowDefinitionReadResponse::WithWebhookToken(read) => (
                    read.workflow_version_id,
                    read.version_number,
                    read.document.pin_data,
                    read.package_warnings,
                ),
                WorkflowDefinitionReadResponse::WithoutWebhookToken(read) => (
                    read.workflow_version_id,
                    read.version_number,
                    read.document.pin_data,
                    read.package_warnings,
                ),
            };
            Ok(SavedVersion {
                workflow_version_id,
                version_number,
                created_at: text_column(
                    row,
                    column(row, "version_created_at")?,
                    WireInstant::try_from,
                )?,
                pin_data: pins.unwrap_or_default(),
                package_warnings,
            })
        },
    )
}

fn webhook_from_row(
    definition_id: WorkflowDefinitionId,
    row: &Row<'_>,
) -> rusqlite::Result<WorkflowWebhookActivity> {
    // The table keeps the two last-fire columns both set or both null.
    let last_fire = match optional_text_column(
        row,
        column(row, "webhook_last_fire_at")?,
        WireInstant::try_from,
    )? {
        None => None,
        Some(at) => Some(WorkflowWebhookLastFire {
            at,
            outcome: text_column(row, column(row, "webhook_last_fire_outcome")?, closed_word)?,
        }),
    };
    let dates = match optional_text_column(
        row,
        column(row, "webhook_token_created_at")?,
        WireInstant::try_from,
    )? {
        None => None,
        Some(created_at) => Some(WorkflowWebhookDates {
            generation_id: text_column(row, column(row, "generation_id")?, |id| {
                WorkflowWebhookGenerationId::new(&id)
            })?,
            created_at,
            last_used_at: optional_text_column(
                row,
                column(row, "webhook_token_last_used_at")?,
                WireInstant::try_from,
            )?,
        }),
    };
    Ok(WorkflowWebhookActivity {
        definition_id,
        workflow_version_id: version_id_from_row(row)?,
        dates,
        last_fire,
    })
}

fn library_entry_from_row(row: &Row<'_>) -> rusqlite::Result<WorkflowDefinitionSummary> {
    // A run's status and start are never null, so a run found reads all three.
    let last_run = match optional_text_column(row, column(row, "last_run_id")?, |text| {
        WorkflowRunId::new(&text)
    })? {
        None => None,
        Some(workflow_run_id) => Some(WorkflowDefinitionLastRun {
            workflow_run_id,
            status: text_column(row, column(row, "last_run_status")?, closed_word)?,
            started_at: text_column(
                row,
                column(row, "last_run_started_at")?,
                WireInstant::try_from,
            )?,
        }),
    };
    let index = column(row, "trigger_node")?;
    let trigger: WorkflowTriggerNode = text_column(row, index, |text| serde_json::from_str(&text))?;
    // Disarming keeps the last skip. A later save can replace the trigger under the same node id.
    let current = match row.get::<_, Option<String>>(column(row, "config_hash")?)? {
        None => false,
        Some(hash) => {
            hash == crate::triggers::trigger_config_hash(&trigger).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, error)
            })?
        }
    };
    let enabled = current && trigger.disabled != Some(true) && row.get(column(row, "enabled")?)?;
    let schedule = if trigger.kind.0.as_str() == "trigger.schedule" {
        let next = optional_text_column(row, column(row, "next_fire_at")?, WireInstant::try_from)?;
        crate::triggers::schedule::describe(&trigger.params, next.filter(|_| enabled))
    } else {
        None
    };
    let last_missed_fire = if current {
        optional_text_column(row, column(row, "last_missed_fire_json")?, |text| {
            serde_json::from_str(&text)
        })?
    } else {
        None
    };
    let last_skipped_fire = if current {
        match optional_text_column(row, column(row, "last_skipped_at")?, WireInstant::try_from)? {
            None => None,
            Some(scheduled_at) => Some(WorkflowSkippedFire {
                scheduled_at,
                running_since: text_column(
                    row,
                    column(row, "running_since")?,
                    WireInstant::try_from,
                )?,
            }),
        }
    } else {
        None
    };
    Ok(WorkflowDefinitionSummary {
        enabled,
        schedule,
        last_missed_fire,
        last_skipped_fire,
        id: text_column(row, column(row, "id")?, |text| {
            WorkflowDefinitionId::new(&text)
        })?,
        name: text_column(row, column(row, "name")?, closed_word)?,
        latest_version_number: safe_int_column(row, column(row, "latest_version_number")?)?,
        latest_workflow_version_id: text_column(row, column(row, "latest_version_id")?, |text| {
            WorkflowVersionId::new(&text)
        })?,
        content_hash: text_column(row, column(row, "content_hash")?, closed_word)?,
        argument_hint: crate::kinds::chat_argument_hint(&trigger),
        trigger_kind: trigger.kind,
        last_run,
        last_terminal_run_failed: optional_text_column(
            row,
            column(row, "last_terminal_status")?,
            closed_word::<WorkflowRunStatus>,
        )? == Some(WorkflowRunStatus::Failed),
        tags: text_column(row, column(row, "tags")?, |text| {
            serde_json::from_str(&text)
        })?,
        run_count: safe_int_column(row, column(row, "run_count")?)?,
        created_at: text_column(row, column(row, "created_at")?, WireInstant::try_from)?,
        updated_at: text_column(row, column(row, "updated_at")?, WireInstant::try_from)?,
    })
}
