//! The portable document is the stored body, schema marker, optional canvas and package locks.
//! Pinned test data, tags, credentials and execution settings stay on this machine.

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde_json::{Map, Value, json};
use sidekicks_contracts::canonical_json::{CanonicalBytes, canonicalize_json};
use sidekicks_contracts::jsonrpc::issue::{Issue, IssuePathSegment, received_issues};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::attachment::parse_received;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowDocument, WorkflowDocumentSchemaVersion,
};
use sidekicks_contracts::workflow::definition::methods::{
    WorkflowCreateOrigin, WorkflowDefinitionCreateRequest, WorkflowDefinitionCreateResponse,
    WorkflowDefinitionExportRequest, WorkflowDefinitionExportResponse,
    WorkflowDefinitionImportRequest, WorkflowDefinitionReadRequest,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::file::atomic_write::write_and_flush;
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{
    closed_word, json_object_column, optional_text_column, parse_stored_json_object,
    safe_int_column, text_column,
};
use tokio_util::sync::CancellationToken;

use super::library::{WorkflowLibrary, WorkflowLibraryError, layout_column};
use super::store::{WorkflowDefinitionStore, WorkflowSaveAuthor};
use crate::engine::ports::PortError;
use crate::packages::locks::CodeLocks;
use crate::runs::record::column;

const CODE_LOCKS: &str = "codeLocks";

struct VersionFile {
    bytes: CanonicalBytes,
    response: WorkflowDefinitionExportResponse,
}

impl VersionFile {
    fn read(
        reader: &Connection,
        request: &WorkflowDefinitionReadRequest,
        include_layout: bool,
    ) -> Result<Self, WorkflowLibraryError> {
        WorkflowLibrary::new(reader).with_version(request, |row| {
            let mut document = json_object_column(row, column(row, "definition_body")?)?;
            let schema: String = row.get(column(row, "schema_version")?)?;
            document.insert("schemaVersion".to_owned(), Value::String(schema));
            let locks = json_object_column(row, column(row, "code_locks_json")?)?;
            if !locks.is_empty() {
                document.insert(CODE_LOCKS.to_owned(), Value::Object(locks));
            }
            if include_layout
                && let Some(layout) = optional_text_column(row, layout_column(row)?, |text| {
                    parse_stored_json_object(&text)
                })?
            {
                document.insert("layout".to_owned(), Value::Object(layout));
            }
            Ok(Self {
                bytes: canonicalize_json(&Value::Object(document))?,
                response: WorkflowDefinitionExportResponse {
                    definition_id: request.definition_id,
                    version_number: safe_int_column(row, column(row, "version_number")?)?,
                    content_hash: text_column(row, column(row, "content_hash")?, closed_word)?,
                },
            })
        })
    }

    fn write(
        &self,
        path: &Path,
    ) -> Result<(), sidekicks_std::file::atomic_write::AtomicWriteError> {
        write_and_flush(path, self.bytes.as_bytes(), 0o600)
    }
}

/// Writes the chosen version atomically. A missing workflow or version answers its own refusal.
pub(crate) async fn export_definition(
    pool: &DatabaseReadPool,
    request: WorkflowDefinitionExportRequest,
) -> Result<WorkflowDefinitionExportResponse, HandlerError> {
    let version = WorkflowDefinitionReadRequest {
        definition_id: request.definition_id,
        version: request.version,
    };
    let file = pool
        .read(ReadLength::Long, move |reader| {
            VersionFile::read(reader, &version, request.include_layout.unwrap_or(true))
        })
        .await?;
    tokio::task::spawn_blocking(move || {
        file.write(Path::new(request.file_path.as_str()))
            .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        Ok(file.response)
    })
    .await
    .map_err(|error| HandlerError::Internal(Box::new(error)))?
}

/// Writes the latest version of each live workflow into the data export, one document at a
/// time. Fails if the store cannot be read or the folder or a file cannot be written.
pub fn export_library(
    reader: &Connection,
    stop: &CancellationToken,
    mut write: impl FnMut(&Path, &[u8]) -> std::io::Result<()>,
) -> Result<(), PortError> {
    let mut statement = reader
        .prepare("SELECT id FROM workflow_definitions WHERE deleted_at IS NULL ORDER BY id")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        if stop.is_cancelled() {
            break;
        }
        let definition_id = text_column(row, 0, |text| WorkflowDefinitionId::new(&text))?;
        let request = WorkflowDefinitionReadRequest {
            definition_id,
            version: None,
        };
        let file = VersionFile::read(reader, &request, true)?;
        write(
            Path::new(&format!("{definition_id}.json")),
            file.bytes.as_bytes(),
        )?;
    }
    Ok(())
}

/// Reads the chosen file without exposing its contents to the renderer. The save checks every
/// node and only reuses a lock whose source fingerprint and runtime still match.
pub(crate) async fn import_definition(
    store: &WorkflowDefinitionStore,
    request: WorkflowDefinitionImportRequest,
    author: &WorkflowSaveAuthor,
    provider: Option<&ProviderId>,
) -> Result<WorkflowDefinitionCreateResponse, HandlerError> {
    let path = PathBuf::from(request.file_path.as_str());
    let (document, locks) = read_within_ceiling(&path, |path| {
        let input = BufReader::new(File::open(path)?);
        Ok(read_file(input))
    })
    .await
    .map_err(|error| HandlerError::Internal(Box::new(error)))??;
    let create = WorkflowDefinitionCreateRequest {
        expected_draft: None,
        origin: WorkflowCreateOrigin::FileImport {},
        document,
    };
    Ok(store
        .create_with_locks(
            super::store::mint_definition_id(),
            &create,
            author,
            provider,
            locks,
        )
        .await?)
}

fn read_file(input: BufReader<File>) -> Result<(WorkflowDocument, CodeLocks), HandlerError> {
    let mut file: Map<String, Value> = serde_json::from_reader(input).map_err(|_invalid_json| {
        invalid_document(&[], "The workflow file must be a JSON object.")
    })?;
    if let Some(version) = file.get("schemaVersion")
        && serde_json::from_value::<WorkflowDocumentSchemaVersion>(version.clone()).is_err()
    {
        return Err(DomainError::new(
            "This workflow file uses an unknown schema version.",
            RefusalCode::WorkflowDefinitionImportSchemaUnknown,
        )
        .into());
    }
    for field in ["pinData", "tags"] {
        if file.contains_key(field) {
            return Err(invalid_field(field));
        }
    }
    let locks = file
        .remove(CODE_LOCKS)
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_invalid_lock| invalid_field(CODE_LOCKS))?
        .unwrap_or_default();
    let body = serde_json::to_vec(&file).expect("a parsed JSON object writes as JSON");
    let document =
        parse_received::<WorkflowDocument>(&body, Vec::new()).map_err(
            |error| match received_issues(error) {
                Ok(issues) => {
                    invalid_document(&issues, "The workflow file contains an invalid definition.")
                }
                Err(error) => HandlerError::Internal(Box::new(error)),
            },
        )?;
    Ok((document, locks))
}

fn invalid_field(field: &str) -> HandlerError {
    let message = format!("Invalid workflow file field: {field}.");
    invalid_document(
        &[Issue {
            path: vec![IssuePathSegment::Member(field.to_owned())],
            message: message.clone(),
            params: None,
        }],
        &message,
    )
}

fn invalid_document(issues: &[Issue], message: &str) -> HandlerError {
    DomainError::new(message, RefusalCode::RequestParamsInvalid)
        .with_detail(json!({ "issues": issues }))
        .into()
}
