//! The portable document is the stored body, schema marker, optional canvas and package locks.
//! Pinned test data, tags, credentials and execution settings stay on this machine.

use std::io;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde::Deserialize as _;
use serde_json::{Map, Value, json};
use sidekicks_contracts::canonical_json::{CanonicalBytes, canonicalize_json};
use sidekicks_contracts::jsonrpc::byte_length::fits_budget;
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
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
use sidekicks_std::file::bounded_read::{FileSnapshot, read_within_ceiling};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{
    closed_word, json_object_column, optional_text_column, parse_stored_json_object,
    safe_int_column, text_column,
};
use tokio_util::sync::CancellationToken;

use super::errors::DefinitionRefusal;
use super::library::{WorkflowLibrary, WorkflowLibraryError, layout_column};
use super::store::{WorkflowDefinitionStore, WorkflowDefinitionStoreError, WorkflowSaveAuthor};
use crate::engine::ports::PortError;
use crate::packages::locks::CodeLocks;
use crate::runs::record::column;

const CODE_LOCKS: &str = "codeLocks";
// Each independently written object gets a full message. Include the two extra member
// names and separators so a canonical export at all three limits still fits.
const PORTABLE_BYTES: usize =
    3 * MAX_MESSAGE_BYTES + r#","layout":"#.len() + r#","codeLocks":"#.len();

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
    cancel: &CancellationToken,
) -> Result<WorkflowDefinitionCreateResponse, HandlerError> {
    let path = PathBuf::from(request.file_path.as_str());
    let stop = cancel.child_token();
    let _stop_reader = stop.clone().drop_guard();
    let read = read_within_ceiling(&path, move |path| {
        let snapshot = FileSnapshot::read(path, PORTABLE_BYTES, |_| Ok(()))?;
        Ok(read_file(snapshot.bytes, &stop))
    });
    let (document, locks) = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(HandlerError::Canceled),
        result = read => result.map_err(|error| {
            match error.kind() {
                io::ErrorKind::FileTooLarge => {
                    invalid_document(&[], "This workflow file is too large.")
                }
                io::ErrorKind::IsADirectory | io::ErrorKind::InvalidData => {
                    invalid_document(&[], "Choose a regular workflow file.")
                }
                _ => HandlerError::Internal(Box::new(error)),
            }
        })??,
    };
    if cancel.is_cancelled() {
        return Err(HandlerError::Canceled);
    }
    let create = WorkflowDefinitionCreateRequest {
        expected_draft: None,
        origin: WorkflowCreateOrigin::FileImport {},
        document,
    };
    let mut author = author.clone();
    author.cancel_before_queue = Some(cancel.clone().into());
    match store
        .create_with_locks(
            super::store::mint_definition_id(),
            &create,
            &author,
            provider,
            locks,
        )
        .await
    {
        // This check carries the person's cancellation only, never an agent grant.
        Err(WorkflowDefinitionStoreError::Refused(DefinitionRefusal::Expired(_))) => {
            Err(HandlerError::Canceled)
        }
        result => result.map_err(HandlerError::from),
    }
}

fn read_file(
    mut bytes: Vec<u8>,
    stop: &CancellationToken,
) -> Result<(WorkflowDocument, CodeLocks), HandlerError> {
    if stop.is_cancelled() {
        return Err(HandlerError::Canceled);
    }
    let mut file: Map<String, Value> = serde_json::from_slice(&bytes).map_err(|_invalid_json| {
        invalid_document(&[], "The workflow file must be a JSON object.")
    })?;
    if stop.is_cancelled() {
        return Err(HandlerError::Canceled);
    }
    if let Some(version) = file.get("schemaVersion")
        && WorkflowDocumentSchemaVersion::deserialize(version).is_err()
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
    let locks = file.remove(CODE_LOCKS);
    let layout = file.remove("layout");
    if fits_budget(&file, MAX_MESSAGE_BYTES).is_err() {
        return Err(invalid_document(
            &[],
            "The workflow definition is too large.",
        ));
    }
    if let Some(layout) = layout {
        if fits_budget(&layout, MAX_MESSAGE_BYTES).is_err() {
            return Err(oversized_field("layout", "layout"));
        }
        file.insert("layout".into(), layout);
    }
    if locks
        .as_ref()
        .is_some_and(|value| fits_budget(value, MAX_MESSAGE_BYTES).is_err())
    {
        return Err(oversized_field(CODE_LOCKS, "package lock list"));
    }
    let locks = locks
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_invalid_lock| invalid_field(CODE_LOCKS))?
        .unwrap_or_default();
    if stop.is_cancelled() {
        return Err(HandlerError::Canceled);
    }
    // Reuse the bounded input buffer for the ordinary schema and binding checks.
    bytes.clear();
    serde_json::to_writer(&mut bytes, &file).expect("a parsed JSON object writes as JSON");
    drop(file);
    if stop.is_cancelled() {
        return Err(HandlerError::Canceled);
    }
    let document = parse_received::<WorkflowDocument>(&bytes, Vec::new()).map_err(|error| {
        match received_issues(error) {
            Ok(issues) => {
                invalid_document(&issues, "The workflow file contains an invalid definition.")
            }
            Err(error) => HandlerError::Internal(Box::new(error)),
        }
    })?;
    Ok((document, locks))
}

fn invalid_field(field: &str) -> HandlerError {
    field_issue(field, &format!("Invalid workflow file field: {field}."))
}

fn oversized_field(field: &str, label: &str) -> HandlerError {
    field_issue(
        field,
        &format!("The workflow's {label} exceeds {MAX_MESSAGE_BYTES} bytes."),
    )
}

fn field_issue(field: &str, message: &str) -> HandlerError {
    invalid_document(
        &[Issue {
            path: vec![IssuePathSegment::Member(field.to_owned())],
            message: message.to_owned(),
            params: None,
        }],
        message,
    )
}

fn invalid_document(issues: &[Issue], message: &str) -> HandlerError {
    DomainError::new(message, RefusalCode::RequestParamsInvalid)
        .with_detail(json!({ "issues": issues }))
        .into()
}
