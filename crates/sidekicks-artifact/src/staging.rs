//! The staged set follows each session. A pick can yield several ordered results, each one
//! recorded with its own artifact or refusal. Only staged artifacts appear in the draft.

use std::borrow::Cow;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use rusqlite::{Connection, named_params};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::draft::{
    ArtifactIngestCapacityExhaustedCode, ArtifactTooLargeCode, CopyFailedReason,
    ProviderRefusedReason, SessionAttachmentCopyFailure, SessionAttachmentDiskFull,
    SessionAttachmentIngestBusy, SessionAttachmentLimitReason, SessionAttachmentLimitRefusal,
    SessionAttachmentProviderRefusal, SessionAttachmentRefusalCause, SessionAttachmentRefusedCode,
    SessionAttachmentSummary,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{BoundedText, NonEmptyText};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{CallOrigin, HandlerError};
use sidekicks_provider::driver::attachments::PictureRefusal;
use sidekicks_session::directory::lookups::{SessionWriteError, write_while_session_exists};
use sidekicks_session::queue_store::summary::read_attachment_summaries;
use sidekicks_session::staged_attachments::{
    DraftAttachments, StagedAttachments, StagedAttachmentsError,
};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{
    optional_safe_int_column, optional_text_column, safe_int_column, text_column,
};
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::log_service::EventAppendError;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::SessionEventAppendError;

use crate::attachment_resolver::{ArtifactAttachmentResolver, StoredTextUnfit};
use crate::ingest::service::ArtifactIngestService;
use crate::ingest::service::in_process::{InProcessIngest, IngestedCopy, OpenedSource};
use crate::ingest::service::temporary::SelectedAttachment;
use crate::refusals::ArtifactError;
use crate::validation::{MANIFEST_FILE_NAME_SQL, MANIFEST_MARKS_SQL};

mod cover;
mod outcomes;
mod preview;

pub use outcomes::{EarlierStaging, StagingPosition};

// The cause a copy failed with when the path names something that is neither a file nor a folder.
const NOT_A_REGULAR_FILE: &str = "Not a regular file";

// The cause a copy failed with when its length changed during the copy.
const FILE_CHANGED_WHILE_COPIED: &str = "File changed while copying";

// Stages one artifact after the session's last, in the same statement that reads the last place.
const INSERT_STAGED_SQL: &str = "INSERT INTO session_staged_attachments
  (session_id, artifact_id, client_staging_id, position, staged_at)
  SELECT @sessionId, @artifactId, @clientStagingId,
    COALESCE((SELECT MAX(position) FROM session_staged_attachments
              WHERE session_id = @sessionId), 0) + 1,
    @stagedAt";

// An edit never stages a new chip if the original already went with a message.
const REPLACE_MARKS_SQL: &str = "UPDATE session_staged_attachments
    SET artifact_id = @artifactId, client_staging_id = @clientStagingId, staged_at = @stagedAt
    WHERE session_id = @sessionId AND artifact_id = @previous";

const DELETE_STAGED_SQL: &str = "DELETE FROM session_staged_attachments
  WHERE session_id = @sessionId AND artifact_id = @artifactId";

// Each staged artifact in staging order, with the name its manifest keeps and the media type and
// size its payload reference records.
static STAGED_SET_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT staged.artifact_id, {MANIFEST_FILE_NAME_SQL}, refs.media_type, refs.size_bytes,
    json_array_length({MANIFEST_MARKS_SQL}, '$.marks')
  FROM session_staged_attachments AS staged
  JOIN artifact_manifests AS manifests
    ON manifests.id = staged.artifact_id AND manifests.session_id = staged.session_id
  JOIN artifact_payload_refs AS refs ON refs.id = (
    SELECT id FROM artifact_payload_refs WHERE manifest_id = manifests.id
    ORDER BY created_at DESC, id DESC LIMIT 1)
  WHERE staged.session_id = @sessionId
  ORDER BY staged.position"
    )
});

/// One thing to copy into the store and stage.
pub enum StagingSource {
    /// A completed peer upload. Preserve the approved digest through the entire copy.
    Selected(SelectedAttachment),
    /// A fully written upload, still held under the pick's opening key.
    Upload {
        /// The opaque handle returned by ingest start.
        ingest_id: NonEmptyText,
        /// The gateway's authenticated origin, never a request field.
        caller: CallOrigin,
    },
    /// A local file, by its path.
    File {
        /// The file's path.
        path: PathBuf,
        /// Name to retain when a picked file is now a private temporary copy.
        file_name: Option<String>,
    },
    /// The client's frozen picture, with the service's hits on the page it froze.
    Marks {
        /// The label including the page path.
        label: String,
        /// The frozen picture with its annotations drawn in.
        image: Vec<u8>,
        /// The page, marks, and hit targets sent beside the image.
        annotations: serde_json::Value,
        /// The number of annotations.
        count: SafeInt<1>,
        /// A prior revision still staged in this session, when editing.
        previous: Option<ArtifactId>,
    },
    /// Bytes read from elsewhere (a tool server's resource content), named `file_name`.
    Bytes {
        /// The name the bytes are stored under.
        file_name: String,
        /// The bytes.
        bytes: Vec<u8>,
    },
}

/// Each session's staged files, staged and unstaged through the daemon's writer and read through
/// its read pool.
pub struct StagedAttachmentStore {
    reads: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    ingest: Arc<ArtifactIngestService>,
}

impl StagedAttachmentStore {
    /// The store reading through `reads`, writing its rows through `writer` and copying bytes in
    /// through `ingest`.
    pub fn new(
        reads: Arc<DatabaseReadPool>,
        writer: Arc<DatabaseWriter>,
        ingest: Arc<ArtifactIngestService>,
    ) -> Self {
        Self {
            reads,
            writer,
            ingest,
        }
    }

    /// Copies `source` into the store through the same admission and pipeline `artifact.ingest.*`
    /// runs and stages it under `client_staging_id`. `Ok(Err(cause))` is a per-item refusal:
    /// free disk (`DiskFull` with the room), waiting on others (`IngestBusy`), a failed copy
    /// (`CopyFailed` with the daemon's cause), a file `picture_limit` refuses
    /// (`ProviderRefused` with the limit's own sentence), a folder (`Limit` `Folder`), a
    /// non-regular file (`CopyFailed`). `Err` is a fault of the daemon, or `session.notFound`.
    pub async fn stage(
        &self,
        session_id: SessionId,
        client_staging_id: &ClientUuid,
        reserved: Option<(StagingPosition, AppendCancellation)>,
        source: StagingSource,
        picture_limit: Option<&PictureRefusal>,
    ) -> Result<Result<SessionAttachmentSummary, SessionAttachmentRefusalCause>, ArtifactError>
    {
        let (position, cancellation) = reserved.unzip();
        self.copy(
            session_id,
            Some((client_staging_id, position)),
            source,
            picture_limit,
            cancellation,
        )
        .await
    }

    /// Copy a file directly into an incoming message without staging it on the draft.
    /// Return a per-file refusal or a store error as for staging. Losing authority
    /// before publication returns `HandlerError::Canceled` even if cleanup also fails.
    pub async fn copy_for_message(
        &self,
        session_id: SessionId,
        source: StagingSource,
        picture_limit: Option<&PictureRefusal>,
        cancel_before_queue: Option<AppendCancellation>,
    ) -> Result<Result<SessionAttachmentSummary, SessionAttachmentRefusalCause>, HandlerError> {
        self.copy(session_id, None, source, picture_limit, cancel_before_queue)
            .await
            .map_err(|error| {
                let mut original = &error;
                while let ArtifactError::WithCleanup(failures) = original {
                    original = failures.original();
                }
                if matches!(
                    original,
                    ArtifactError::Append(SessionEventAppendError::Append(
                        EventAppendError::Canceled
                    ))
                ) {
                    if matches!(error, ArtifactError::WithCleanup(_)) {
                        tracing::error!(
                            error = &error as &(dyn std::error::Error + 'static),
                            "could not clean up a canceled message attachment"
                        );
                    }
                    HandlerError::Canceled
                } else {
                    error.into()
                }
            })
    }

    async fn copy(
        &self,
        session_id: SessionId,
        target: Option<(&ClientUuid, Option<StagingPosition>)>,
        source: StagingSource,
        picture_limit: Option<&PictureRefusal>,
        cancel_before_queue: Option<AppendCancellation>,
    ) -> Result<Result<SessionAttachmentSummary, SessionAttachmentRefusalCause>, ArtifactError>
    {
        let mut marks = None;
        let mut mark_count = None;
        let mut replaces = None;
        let picture_limit = picture_limit.copied();
        let stage = move |artifact, previous| {
            target.map(|(id, position)| match position {
                Some(slot) => slot.settle(session_id, id, Some(artifact), None),
                None => stage_statement(session_id, id, artifact, previous),
            })
        };
        let opened = match source {
            StagingSource::Upload { ingest_id, caller } => {
                let Some((id, _)) = target else {
                    return Ok(Err(copy_failed("Upload needs a draft")));
                };
                return match self
                    .ingest
                    .finish(
                        ingest_id.as_str(),
                        &caller,
                        Some((session_id, id)),
                        cancel_before_queue,
                        |file| {
                            if let Some(cause) = provider_refusal(
                                picture_limit,
                                &file.media_type,
                                file.size_bytes.get(),
                            ) {
                                return Err(cause);
                            }
                            Ok(stage(file.artifact_id, None))
                        },
                    )
                    .await
                {
                    Ok(Ok(file)) => Ok(Ok(SessionAttachmentSummary {
                        artifact_id: file.artifact_id,
                        file_name: file.normalized_name,
                        mime_type: file.derived_media_type,
                        size_bytes: file.derived_size_bytes,
                        mark_count: None,
                    })),
                    Ok(Err(cause)) => Ok(Err(cause)),
                    Err(ArtifactError::Refused(refusal))
                        if refusal.code == RefusalCode::ArtifactIngestStreamInvalid =>
                    {
                        self.ingest
                            .discard_pick(session_id, id, &caller, Some(&ingest_id))
                            .await?;
                        Ok(Err(copy_failed("Upload interrupted")))
                    }
                    Err(error) => Err(error),
                };
            }
            StagingSource::Selected(selected) => {
                tokio::task::spawn_blocking(move || {
                    Ok::<_, io::Error>(OpenedSource {
                        file_name: selected.name().to_owned(),
                        size_bytes: selected.size(),
                        reader: Box::new(selected.open()?),
                        expected: Some(selected.hash().clone()),
                    })
                })
                .await??
            }
            StagingSource::File { path, file_name } => {
                match tokio::task::spawn_blocking(move || open_file(&path)).await? {
                    Ok(mut opened) => {
                        if let Some(name) = file_name {
                            opened.file_name = name;
                        }
                        opened
                    }
                    Err(cause) => return Ok(Err(cause)),
                }
            }
            StagingSource::Bytes { file_name, bytes } => OpenedSource::bytes(file_name, bytes),
            StagingSource::Marks {
                label,
                image,
                annotations,
                count,
                previous,
            } => {
                marks = Some(annotations);
                mark_count = Some(count);
                replaces = previous;
                OpenedSource::bytes(label, image)
            }
        };
        let ingested = self
            .ingest
            .ingest_in_process(
                session_id,
                opened,
                marks,
                cancel_before_queue,
                move |artifact| stage(artifact, replaces),
                move |media_type, size_bytes| {
                    if mark_count.is_some() && !media_type.starts_with("image/") {
                        return Some(copy_failed("The page capture is not a picture"));
                    }
                    provider_refusal(picture_limit, media_type, size_bytes)
                },
            )
            .await;
        let copy = match ingested {
            Ok(InProcessIngest::Stored(copy)) => copy,
            Ok(InProcessIngest::SourceFailed(failure)) => {
                return Ok(Err(copy_failed(read_failure_cause(&failure))));
            }
            Ok(InProcessIngest::SourceChanged) => {
                return Ok(Err(copy_failed(FILE_CHANGED_WHILE_COPIED)));
            }
            Ok(InProcessIngest::Refused(cause)) => return Ok(Err(cause)),
            Err(ArtifactError::Refused(refusal)) => return admission_refusal(refusal).map(Err),
            Err(ArtifactError::Append(error))
                if replaces.is_some() && error.refused_statement_index().is_some() =>
            {
                return Err(DomainError::new(
                    "The marked picture is no longer staged.",
                    RefusalCode::PreviewMarkSnapshotNotHeld,
                )
                .into());
            }
            Err(fault) => return Err(fault),
        };
        Ok(Ok(summary_of(copy, mark_count)))
    }

    /// The staged set of `session_id`, in staging order. Fails as the read does, or when a stored
    /// media type does not read as one.
    pub async fn staged_set(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<SessionAttachmentSummary>, ArtifactError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, ArtifactError>(read_staged_set(connection, &session_id)?)
            })
            .await
    }

    /// Unstages `artifact_id` and answers the set left; an id not staged answers the set as it is.
    /// The artifact itself is not deleted. Fails with `session.notFound` for a session this daemon
    /// holds no row for, and as the write or the read does.
    pub async fn unstage(
        &self,
        session_id: SessionId,
        artifact_id: &ArtifactId,
    ) -> Result<Vec<SessionAttachmentSummary>, ArtifactError> {
        let unstage = WriteStatement {
            sql: Cow::Borrowed(DELETE_STAGED_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", session_id.text().as_str()),
                text_binding("@artifactId", artifact_id.text().as_str()),
            ]),
            expected_row_count: None,
        };
        write_while_session_exists(&self.writer, &session_id, unstage)
            .await
            .map_err(artifact_error_of)?;
        self.staged_set(session_id).await
    }
}

// Preview creates or replaces its chip directly in the manifest transaction.
fn stage_statement(
    session_id: SessionId,
    client_staging_id: &ClientUuid,
    artifact_id: ArtifactId,
    replaces: Option<ArtifactId>,
) -> WriteStatement {
    let staged_at = WireInstant::now();
    let mut bindings = vec![
        text_binding("@sessionId", session_id.text().as_str()),
        text_binding("@artifactId", artifact_id.text().as_str()),
        text_binding("@clientStagingId", client_staging_id.as_str()),
        text_binding("@stagedAt", staged_at.as_str()),
    ];
    let sql = if let Some(artifact) = replaces {
        bindings.push(text_binding("@previous", artifact.text().as_str()));
        REPLACE_MARKS_SQL
    } else {
        INSERT_STAGED_SQL
    };
    WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: Some(1),
    }
}

impl StagedAttachments for StagedAttachmentStore {
    fn read(
        &self,
        session_id: &SessionId,
        named: &[ArtifactId],
    ) -> BoxFuture<'_, Result<DraftAttachments, StagedAttachmentsError>> {
        let session_id = *session_id;
        let mut named = named.to_vec();
        Box::pin(async move {
            let staged = self
                .staged_set(session_id)
                .await
                .map_err(StagedAttachmentsError::new)?;
            let editable: std::collections::HashSet<_> =
                staged.iter().map(|file| file.artifact_id).collect();
            named.retain(|id| !editable.contains(id));
            let resolver = ArtifactAttachmentResolver::new(
                Arc::clone(&self.reads),
                Arc::clone(&self.ingest.pipeline.payloads),
            );
            let returned = read_attachment_summaries(&resolver, &session_id, &named)
                .await
                .map_err(StagedAttachmentsError::new)?
                .into_iter()
                .map(|(_, file)| file)
                .collect();
            Ok(DraftAttachments { staged, returned })
        })
    }
}

// Opens the file at `path` for its copy, or answers why it is not copied: a folder, something that
// is not a regular file, or a failure to read it, named by its kind.
fn open_file(path: &Path) -> Result<OpenedSource, SessionAttachmentRefusalCause> {
    // Read before opening, since opening a pipe would wait for a writer.
    let found =
        std::fs::metadata(path).map_err(|failure| copy_failed(read_failure_cause(&failure)))?;
    refuse_unless_regular(&found)?;
    let file = File::open(path).map_err(|failure| copy_failed(read_failure_cause(&failure)))?;
    // The opened file's own kind, in case another took the path's place since it was read.
    let opened = file
        .metadata()
        .map_err(|failure| copy_failed(read_failure_cause(&failure)))?;
    refuse_unless_regular(&opened)?;
    Ok(OpenedSource {
        file_name: path.to_string_lossy().into_owned(),
        size_bytes: opened.len(),
        reader: Box::new(file),
        expected: None,
    })
}

// A folder's refusal, or a copy failure for anything else that is not a regular file.
fn refuse_unless_regular(
    metadata: &std::fs::Metadata,
) -> Result<(), SessionAttachmentRefusalCause> {
    if metadata.is_dir() {
        return Err(SessionAttachmentRefusalCause::Limit(
            SessionAttachmentLimitRefusal {
                code: SessionAttachmentRefusedCode::Value,
                reason: SessionAttachmentLimitReason::Folder,
            },
        ));
    }
    if !metadata.is_file() {
        return Err(copy_failed(NOT_A_REGULAR_FILE));
    }
    Ok(())
}

// The provider's own refusal of a file of `media_type` and `size_bytes`, as `picture_limit`
// answers it; a file it takes, or no limit at all, passes.
fn provider_refusal(
    picture_limit: Option<PictureRefusal>,
    media_type: &str,
    size_bytes: u64,
) -> Option<SessionAttachmentRefusalCause> {
    let sentence = (picture_limit?.refusal)(media_type, size_bytes)?;
    Some(SessionAttachmentRefusalCause::ProviderRefused(
        SessionAttachmentProviderRefusal {
            code: SessionAttachmentRefusedCode::Value,
            reason: ProviderRefusedReason::Value,
            provider_message: NonEmptyText::new(sentence)
                .expect("a provider's refusal of a file has words"),
        },
    ))
}

// The admission's refusal as the item's cause: a disk that cannot hold the file with the room it
// has, or the uploads at their bound; any other refusal stays the call's.
fn admission_refusal(refusal: DomainError) -> Result<SessionAttachmentRefusalCause, ArtifactError> {
    if refusal.code == RefusalCode::ArtifactIngestCapacityExhausted {
        return Ok(SessionAttachmentRefusalCause::IngestBusy(
            SessionAttachmentIngestBusy {
                code: ArtifactIngestCapacityExhaustedCode::Value,
            },
        ));
    }
    if refusal.code != RefusalCode::ArtifactTooLarge {
        return Err(refusal.into());
    }
    let available_bytes = refusal
        .detail
        .as_ref()
        .and_then(|detail| detail.get("availableBytes"))
        .and_then(serde_json::Value::as_u64)
        .and_then(SafeInt::new);
    match available_bytes {
        Some(available_bytes) => Ok(SessionAttachmentRefusalCause::DiskFull(
            SessionAttachmentDiskFull {
                code: ArtifactTooLargeCode::Value,
                available_bytes,
            },
        )),
        None => Err(refusal.into()),
    }
}

// A failed copy with the daemon's own cause, a short phrase the strip shows after `·`.
fn copy_failed(cause: &'static str) -> SessionAttachmentRefusalCause {
    SessionAttachmentRefusalCause::CopyFailed(SessionAttachmentCopyFailure {
        code: SessionAttachmentRefusedCode::Value,
        reason: CopyFailedReason::Value,
        detail: NonEmptyText::new(cause.to_owned()).expect("a copy failure's cause has words"),
    })
}

// Why reading the file failed, by the kind of the system's failure, as a short phrase.
fn read_failure_cause(failure: &io::Error) -> &'static str {
    let kind = failure.kind();
    if kind == io::ErrorKind::NotFound {
        "File not found"
    } else if kind == io::ErrorKind::PermissionDenied {
        "Permission denied"
    } else {
        "Read failed"
    }
}

// The staged file as the set answers it: what the store found in the bytes.
fn summary_of(copy: IngestedCopy, mark_count: Option<SafeInt<1>>) -> SessionAttachmentSummary {
    SessionAttachmentSummary {
        artifact_id: copy.artifact_id,
        mark_count,
        file_name: copy.file_name,
        mime_type: NonEmptyText::new(copy.media_type).expect("a read media type is never empty"),
        size_bytes: SafeInt::new(copy.size_bytes)
            .expect("an admitted copy is no larger than the free disk, a safe size"),
    }
}

// The session's staged set read on `connection`, in staging order; a manifest that keeps no name
// is named by its id. Fails as SQLite does, or when a stored column does not read as its type.
fn read_staged_set(
    connection: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<Vec<SessionAttachmentSummary>> {
    connection
        .prepare_cached(&STAGED_SET_SQL)?
        .query_map(
            named_params! { "@sessionId": session_id.text().as_str() },
            |row| {
                let artifact_id = text_column(row, 0, |text| ArtifactId::new(&text))?;
                let file_name = optional_text_column(row, 1, |text| {
                    BoundedText::new(text).ok_or(StoredTextUnfit("file name"))
                })?
                .unwrap_or_else(|| {
                    BoundedText::new(artifact_id.text().as_str().to_owned())
                        .expect("an artifact id is a name that fits")
                });
                Ok(SessionAttachmentSummary {
                    artifact_id,
                    file_name,
                    mime_type: text_column(row, 2, |text| {
                        NonEmptyText::new(text).ok_or(StoredTextUnfit("media type"))
                    })?,
                    size_bytes: safe_int_column(row, 3)?,
                    mark_count: optional_safe_int_column(row, 4)?,
                })
            },
        )?
        .collect()
}

// A write kept only while its session has a row, as the artifact calls fail.
fn artifact_error_of(error: SessionWriteError) -> ArtifactError {
    match error {
        SessionWriteError::Refused(refusal) => refusal.into(),
        SessionWriteError::Write(write) => write.into(),
    }
}

#[cfg(test)]
mod tests;
