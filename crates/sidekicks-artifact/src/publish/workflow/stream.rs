//! A step's file outputs use the same admission, private spools and store as uploads. A
//! reference to an existing artifact skips the spool and acquires the same content lock.

use std::borrow::Cow;
use std::io::{self, Cursor};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use serde_json::json;
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::artifacts::manifest::ArtifactType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::item::WorkflowBinaryRef;
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use sidekicks_std::utf8_stream::Utf8Check;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_workflow::engine::ports::PortError;
use sidekicks_workflow::engine::ports::artifacts::{ArtifactSource, ArtifactStream, StepArtifact};
use tempfile::TempPath;
use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, ReadBuf};
use tokio_util::sync::CancellationToken;

use crate::detection::detect_media_type;
use crate::id::mint_artifact_id;
use crate::ingest::limits::COPY_BUFFER_BYTES;
use crate::manifest_write::{check_artifact_owner, published_manifest_write};
use crate::payload_store::{ContentHash, changed_payload};
use crate::publish::{
    ArtifactPublishService, DaemonPayload, open_spool, produced_media_type, remove_spool,
};
use crate::read::read_step_attachment;
use crate::refusals::ArtifactError;
use crate::validation::{FILE_NAME_MEMBER, keep_leading_bytes, normalize_file_name};

struct CheckedPayload {
    file: File,
    remaining: u64,
    digest: Sha256,
    expected: ContentHash,
}

impl AsyncRead for CheckedPayload {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buffer.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let stream = self.get_mut();
        let start = buffer.filled().len();
        std::task::ready!(Pin::new(&mut stream.file).poll_read(context, buffer))?;
        let chunk = &buffer.filled()[start..];
        if chunk.is_empty() {
            let hash = ContentHash::of_sha256(&stream.digest.clone().finalize());
            if stream.remaining != 0 || hash != stream.expected {
                return Poll::Ready(Err(changed_payload()));
            }
        } else {
            let Some(remaining) = stream.remaining.checked_sub(chunk.len() as u64) else {
                buffer.set_filled(start);
                return Poll::Ready(Err(changed_payload()));
            };
            stream.remaining = remaining;
            stream.digest.update(chunk);
        }
        Poll::Ready(Ok(()))
    }
}

impl ArtifactPublishService {
    /// Opens this session's exact artifact version and checks its digest as the caller reads.
    pub(super) async fn open_attachment(
        &self,
        session_id: SessionId,
        artifact_id: ArtifactId,
    ) -> Result<ArtifactStream, PortError> {
        let (hash, size, _) = read_step_attachment(&self.reads, session_id, artifact_id).await?;
        let file = File::from_std(
            self.pipeline
                .payloads
                .open_file(&hash, size.get(), None)
                .await?,
        );
        Ok(ArtifactStream {
            size: size.get(),
            reader: Box::new(CheckedPayload {
                file,
                remaining: size.get(),
                digest: Sha256::new(),
                expected: hash,
            }),
        })
    }

    /// Publishes an item attachment after the whole stream succeeds. Its metadata identifies
    /// saved outputs separately from intermediate attachments and from stored step payloads.
    pub(super) async fn publish_attachment(
        &self,
        session_id: SessionId,
        step: &WorkflowStepKey,
        output: StepArtifact,
    ) -> Result<WorkflowBinaryRef, PortError> {
        check_artifact_owner(&self.reads, session_id, None).await?;
        let file_name = normalize_file_name(&output.name);
        let mime_type =
            NonEmptyText::new(output.media_type).ok_or("An attachment needs a media type.")?;
        let is_tab = matches!(output.source, ArtifactSource::Tab(_));
        let (hash, size, spool, mime_type) = match output.source {
            ArtifactSource::Stored(id) => {
                let (hash, size, media_type) =
                    read_step_attachment(&self.reads, session_id, id).await?;
                (hash, size, None, media_type)
            }
            ArtifactSource::Bytes(bytes) | ArtifactSource::Tab(bytes) => {
                let size = Some(bytes.len() as u64);
                self.spool_stream(
                    Box::new(Cursor::new(bytes)),
                    size,
                    file_name.as_str(),
                    mime_type.as_str(),
                )
                .await?
            }
            ArtifactSource::Stream { reader, size } => {
                self.spool_stream(reader, size, file_name.as_str(), mime_type.as_str())
                    .await?
            }
        };
        let artifact_id = mint_artifact_id();
        let payload = DaemonPayload {
            artifact_id,
            session_id,
            run_id: None,
            artifact_type: ArtifactType::WorkflowOutput,
            payload: (),
            media_type: mime_type.as_str().to_owned(),
            metadata: serde_json::from_value(if is_tab {
                json!({
                    (FILE_NAME_MEMBER): file_name,
                    "workflowRunId": step.workflow_run_id,
                    "workflowStep": step,
                })
            } else {
                json!({
                    (FILE_NAME_MEMBER): file_name,
                    "workflowOutput": step,
                    "saved": output.saved,
                })
            })?,
        };
        let manifest = self.daemon_manifest(payload, &hash, size);
        // A step timeout drops its HTTP response, including this future. Until enqueue
        // that withdraws publication. Once queued, keep the spool and the original and
        // preview content keys until the writer commits or rolls back.
        let cancel = CancellationToken::new();
        let _withdraw = cancel.clone().drop_guard();
        let run_id = step.workflow_run_id;
        let appender = Arc::clone(&self.appender);
        let pipeline = Arc::clone(&self.pipeline);
        tokio::spawn(async move {
            let result = pipeline
                .store(
                    spool.as_ref().map(|path| path.to_path_buf()),
                    manifest,
                    |manifest| {
                        let mut publication = published_manifest_write(manifest);
                        if is_tab {
                            // A deletion may have committed while the tab was being spooled.
                            publication.statements.push(WriteStatement {
                                sql: Cow::Borrowed(
                                    "SELECT 1 FROM workflow_runs WHERE id = ?1 AND session_id = ?2",
                                ),
                                bindings: StatementBindings::Positional(vec![
                                    run_id.to_string().into(),
                                    session_id.to_string().into(),
                                ]),
                                expected_row_count: Some(1),
                            });
                        }
                        publication.append(&appender, Some(cancel.clone().into()))
                    },
                )
                .await;
            let result = if let Some(mut path) = spool {
                path.disable_cleanup(true);
                match result {
                    Err(failure) => Err(remove_spool(path.to_path_buf(), failure).await),
                    success => success,
                }
            } else {
                result
            };
            if cancel.is_cancelled()
                && let Err(error @ ArtifactError::WithCleanup(_)) = &result
            {
                tracing::warn!(
                    error = error as &(dyn std::error::Error + 'static),
                    "failed to clean up a canceled workflow attachment"
                );
            }
            result
        })
        .await??;
        Ok(WorkflowBinaryRef {
            artifact_id,
            file_name,
            mime_type,
            size,
        })
    }

    async fn spool_stream(
        &self,
        mut reader: Box<dyn AsyncRead + Unpin + Send>,
        expected: Option<u64>,
        name: &str,
        mime_type: &str,
    ) -> Result<(ContentHash, SafeInt<0>, Option<TempPath>, NonEmptyText), PortError> {
        let upload = self
            .pipeline
            .admission
            .admit(expected.unwrap_or_default(), Some(name))
            .await?;
        let (path, mut file) = open_spool(self.pipeline.admission.spool_folder()).await?;
        let mut hash = Sha256::new();
        let mut utf8 = mime_type
            .ends_with("charset=utf-8")
            .then(Utf8Check::default);
        let mut leading_bytes = Vec::new();
        let mut total = 0_u64;
        let mut chunk = Vec::with_capacity(COPY_BUFFER_BYTES);
        loop {
            chunk.clear();
            // Coalesce short reads before checking free disk space and writing a block.
            let length = (&mut reader)
                .take(COPY_BUFFER_BYTES as u64)
                .read_to_end(&mut chunk)
                .await?;
            if length == 0 {
                break;
            }
            total = total
                .checked_add(length as u64)
                .ok_or("The attachment is too large.")?;
            let remaining = if let Some(expected) = expected {
                expected
                    .checked_sub(total)
                    .ok_or("The attachment grew while being read.")?
            } else {
                self.pipeline
                    .admission
                    .reserve_chunk(&upload, length as u64, name)
                    .await?;
                0
            };
            file.write_all(&chunk).await?;
            file.flush().await?;
            upload.set_remaining_bytes(remaining);
            hash.update(&chunk);
            keep_leading_bytes(&mut leading_bytes, &chunk);
            if let Some(check) = &mut utf8 {
                check.feed(&chunk);
            }
        }
        if expected.is_some_and(|expected| total != expected) {
            return Err("The attachment ended before its declared size.".into());
        }
        if utf8.is_some_and(|check| !check.is_utf8()) {
            return Err(format!("{name} is not UTF-8 text.").into());
        }
        let size = SafeInt::new(total).ok_or("The attachment is too large.")?;
        let media_type = NonEmptyText::new(produced_media_type(
            detect_media_type(&leading_bytes),
            mime_type.to_owned(),
        ))
        .expect("a detected format and the supplied type both have a name");
        Ok((
            ContentHash::of_sha256(&hash.finalize()),
            size,
            Some(path),
            media_type,
        ))
    }
}
