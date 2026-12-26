//! The daemon's own ingest of bytes it reads itself, a local file or a tool server's resource: the
//! same admission, validation and store a client's stream runs, with the bytes copied straight into
//! a spool rather than sent in chunks.

use std::io::{self, Read, Write as _};
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::artifacts::manifest::ArtifactType;
use sidekicks_contracts::free_form_string::FILE_PATH_MAX_LEN;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::BoundedText;
use sidekicks_std::utf8_stream::Utf8Check;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::log_service::EventAppendError;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::SessionEventAppendError;

use super::{ArtifactIngestService, SPOOL_FILE_MODE, remove_spool};
use crate::detection::detect_media_type;
use crate::id::mint_artifact_id;
use crate::ingest::limits::COPY_BUFFER_BYTES;
use crate::manifest_write::{PublishedManifest, check_artifact_owner, manifest_created_at};
use crate::payload_store::ContentHash;
use crate::publish::new_spool_path;
use crate::refusals::ArtifactError;
use crate::validation::{
    SpooledPayload, attachment_metadata, keep_leading_bytes, normalize_file_name,
};

/// A source opened for its copy into the spool.
pub(crate) struct OpenedSource {
    /// Name for the manifest.
    pub(crate) file_name: String,
    /// Size observed at open, used for admission.
    pub(crate) size_bytes: u64,
    /// The source still open at the first byte.
    pub(crate) reader: Box<dyn Read + Send>,
}

impl OpenedSource {
    /// Open an in-memory source for ingestion.
    pub(crate) fn bytes(file_name: String, bytes: Vec<u8>) -> Self {
        Self {
            file_name,
            size_bytes: u64::try_from(bytes.len()).expect("a length fits in u64"),
            reader: Box::new(io::Cursor::new(bytes)),
        }
    }
}

/// What the daemon's own ingest came to, short of a fault of the daemon.
pub(crate) enum InProcessIngest<Refusal> {
    /// The bytes are stored and their manifest written.
    Stored(IngestedCopy),
    /// The source failed to read, with its own failure; nothing was stored.
    SourceFailed(io::Error),
    /// The length changed while the file was copied; nothing was stored.
    SourceChanged,
    /// The caller's check refused what the pipeline read of the bytes; nothing was kept.
    Refused(Refusal),
}

/// One stored copy: the artifact, the name it is stored under, the media type the pipeline read
/// from its bytes, and the size measured as they were copied.
pub(crate) struct IngestedCopy {
    /// The new artifact.
    pub(crate) artifact_id: ArtifactId,
    /// The name the manifest keeps.
    pub(crate) file_name: BoundedText<1, FILE_PATH_MAX_LEN>,
    /// The media type read from the bytes.
    pub(crate) media_type: String,
    /// The bytes copied.
    pub(crate) size_bytes: u64,
}

/// What the copy into the spool came to.
pub(crate) enum Spooled {
    /// Every byte of the source, with what was counted as it was written.
    Whole {
        content_hash: ContentHash,
        leading_bytes: Vec<u8>,
        is_utf8: bool,
        size_bytes: u64,
    },
    /// The source failed to read.
    SourceFailed(io::Error),
    /// The source length changed during the copy.
    SourceChanged,
}

impl ArtifactIngestService {
    /// Copies the opened source into `session_id`'s artifacts under its own name, through
    /// the uploads' one admission and the pipeline a stream's completion runs. `refuse` is asked,
    /// with the media type read from the bytes and their size, before any manifest is written; a
    /// refusal keeps nothing. Fails with `session.notFound`, with the admission's refusals,
    /// `artifact.tooLarge` and `artifact.ingest.capacityExhausted`, and with a fault of the
    /// spool, the store or the manifest's write. A canceled copy publishes no manifest.
    pub(crate) async fn ingest_in_process<Refusal>(
        &self,
        session_id: SessionId,
        opened: OpenedSource,
        marks: Option<serde_json::Value>,
        cancel_before_queue: Option<AppendCancellation>,
        stage: impl FnOnce(ArtifactId) -> Option<WriteStatement> + Send,
        refuse: impl FnOnce(&str, u64) -> Option<Refusal> + Send,
    ) -> Result<InProcessIngest<Refusal>, ArtifactError>
    where
        Refusal: Send,
    {
        check_artifact_owner(&self.reads, session_id, None).await?;
        let OpenedSource {
            file_name,
            size_bytes,
            reader: source,
        } = opened;
        // A mark label contains the page's path, never a source file path.
        let file_name = if marks.is_some() {
            BoundedText::new(
                sidekicks_std::text_cut::cut_to_code_points(&file_name, FILE_PATH_MAX_LEN)
                    .to_owned(),
            )
            .expect("a mark label is not empty")
        } else {
            normalize_file_name(&file_name)
        };
        // Held until the copy is stored or refused, which gives its place and room back.
        let upload = self
            .pipeline
            .admission
            .admit(size_bytes, Some(file_name.as_str()))
            .await?;
        let spool_path = new_spool_path(self.pipeline.admission.spool_folder());
        let copied_path = spool_path.clone();
        let before_copy = cancel_before_queue.clone();
        let spooled = tokio::task::spawn_blocking(move || {
            if before_copy
                .as_ref()
                .is_some_and(AppendCancellation::is_canceled)
            {
                return Err(ArtifactError::Append(SessionEventAppendError::Append(
                    EventAppendError::Canceled,
                )));
            }
            spool_source(source, &copied_path, size_bytes, before_copy.as_ref())
        })
        .await;
        let (content_hash, leading_bytes, is_utf8, copied_bytes) = match spooled {
            Ok(Ok(Spooled::Whole {
                content_hash,
                leading_bytes,
                is_utf8,
                size_bytes,
            })) => (content_hash, leading_bytes, is_utf8, size_bytes),
            Ok(Ok(Spooled::SourceFailed(failure))) => {
                return discard_spool(spool_path, InProcessIngest::SourceFailed(failure)).await;
            }
            Ok(Ok(Spooled::SourceChanged)) => {
                return discard_spool(spool_path, InProcessIngest::SourceChanged).await;
            }
            Ok(Err(failure)) => {
                return Err(fail_with_spool_discarded(spool_path, failure).await);
            }
            Err(interrupted) => {
                return Err(fail_with_spool_discarded(spool_path, interrupted.into()).await);
            }
        };
        upload.set_remaining_bytes(0);
        let payload = SpooledPayload {
            spool_path: spool_path.clone(),
            format: detect_media_type(&leading_bytes),
            is_utf8,
            declared_media_type: None,
        };
        let media_type = payload.media_type();
        if let Some(refusal) = refuse(&media_type, copied_bytes) {
            return discard_spool(spool_path, InProcessIngest::Refused(refusal)).await;
        }
        let artifact_id = mint_artifact_id();
        let manifest = PublishedManifest {
            artifact_id,
            session_id,
            run_id: None,
            created_by: None,
            client_idempotency_key: None,
            artifact_type: ArtifactType::File,
            content_hash,
            size_bytes: SafeInt::new(copied_bytes)
                .expect("an admitted copy is no larger than the free disk, a safe size"),
            media_type: media_type.clone(),
            natural_size: None,
            preview: None,
            metadata: attachment_metadata(&file_name, marks),
            workspace_path: None,
            plan_id: None,
            created_at: manifest_created_at(self.clock.as_ref()),
        };
        if let Err(failure) = self
            .pipeline
            .validate_and_store(
                &self.appender,
                payload,
                manifest,
                cancel_before_queue,
                stage(artifact_id),
            )
            .await
        {
            return Err(fail_with_spool_discarded(spool_path, failure).await);
        }
        Ok(InProcessIngest::Stored(IngestedCopy {
            artifact_id,
            file_name,
            media_type,
            size_bytes: copied_bytes,
        }))
    }
}

// Copies `source` into a new spool at `spool_path`, hashing, checking and keeping the leading
// bytes of each read as the stream's chunks are. Fails only as the spool's own writes do.
fn spool_source(
    source: Box<dyn Read + Send>,
    spool_path: &Path,
    size_bytes: u64,
    cancellation: Option<&AppendCancellation>,
) -> Result<Spooled, ArtifactError> {
    let mut spool = sidekicks_platforms::create_new_file(spool_path, SPOOL_FILE_MODE)?;
    copy_source(source, &mut spool, size_bytes, cancellation)
}

/// Copy, type and hash a local pick into an already opened private spool.
pub(crate) fn copy_source(
    mut source: Box<dyn Read + Send>,
    spool: &mut std::fs::File,
    size_bytes: u64,
    cancellation: Option<&AppendCancellation>,
) -> Result<Spooled, ArtifactError> {
    let mut content_hash = Sha256::new();
    let mut utf8 = Utf8Check::default();
    let mut leading_bytes = Vec::new();
    let mut copied_bytes = 0_u64;
    let mut buffer = vec![0_u8; COPY_BUFFER_BYTES];
    loop {
        if cancellation.is_some_and(AppendCancellation::is_canceled) {
            return Err(ArtifactError::Append(SessionEventAppendError::Append(
                EventAppendError::Canceled,
            )));
        }
        let read = match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(failure) if failure.kind() == io::ErrorKind::Interrupted => continue,
            Err(failure) => return Ok(Spooled::SourceFailed(failure)),
        };
        copied_bytes += u64::try_from(read).expect("a read's length fits in u64");
        if copied_bytes > size_bytes {
            return Ok(Spooled::SourceChanged);
        }
        let chunk = &buffer[..read];
        spool.write_all(chunk)?;
        content_hash.update(chunk);
        utf8.feed(chunk);
        keep_leading_bytes(&mut leading_bytes, chunk);
    }
    if copied_bytes != size_bytes {
        return Ok(Spooled::SourceChanged);
    }
    Ok(Spooled::Whole {
        content_hash: ContentHash::of_sha256(&content_hash.finalize()),
        leading_bytes,
        is_utf8: utf8.is_utf8(),
        size_bytes: copied_bytes,
    })
}

// Deletes a spool nothing will store and answers `outcome`, or the deletion's failure.
async fn discard_spool<Outcome>(
    spool_path: PathBuf,
    outcome: Outcome,
) -> Result<Outcome, ArtifactError> {
    tokio::task::spawn_blocking(move || remove_spool(&spool_path)).await??;
    Ok(outcome)
}

// `failure`, with the failure of deleting its spool beside it when that failed too.
async fn fail_with_spool_discarded(spool_path: PathBuf, failure: ArtifactError) -> ArtifactError {
    let removal = tokio::task::spawn_blocking(move || remove_spool(&spool_path)).await;
    let cleanup_failures = match removal {
        Ok(Ok(())) => Vec::new(),
        Ok(Err(removal_failure)) => vec![removal_failure],
        Err(interrupted) => vec![io::Error::other(interrupted)],
    };
    failure.with_cleanup_failures(cleanup_failures, "copying into the artifact store")
}
