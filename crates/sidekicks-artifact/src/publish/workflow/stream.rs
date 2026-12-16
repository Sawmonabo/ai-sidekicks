//! A step's file outputs use the same admission, private spools and store as uploads. A
//! reference to an existing artifact skips the spool and acquires the same content lock.

use std::io::{self, Cursor};
use std::pin::Pin;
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
use sidekicks_workflow::engine::ports::PortError;
use sidekicks_workflow::engine::ports::artifacts::{ArtifactSource, ArtifactStream, StepArtifact};
use tempfile::TempPath;
use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, ReadBuf};

use crate::id::mint_artifact_id;
use crate::ingest::limits::COPY_BUFFER_BYTES;
use crate::manifest_write::{check_artifact_owner, write_published_manifest};
use crate::payload_store::ContentHash;
use crate::publish::{ArtifactPublishService, DaemonPayload, SPOOL_FILE_MODE, new_spool_path};
use crate::read::read_step_attachment;
use crate::validation::{FILE_NAME_MEMBER, Utf8Check, normalize_file_name};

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

fn changed_payload() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "The stored artifact does not match its manifest.",
    )
}

impl ArtifactPublishService {
    /// Opens this session's exact artifact version and checks its digest as the caller reads.
    pub(super) async fn open_attachment(
        &self,
        session_id: SessionId,
        artifact_id: ArtifactId,
    ) -> Result<ArtifactStream, PortError> {
        let (hash, size) = read_step_attachment(&self.reads, session_id, artifact_id).await?;
        let file = File::open(self.payloads.object_path_of(&hash)).await?;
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
        let (hash, size, spool) = match output.source {
            ArtifactSource::Stored(id) => {
                let (hash, size) = read_step_attachment(&self.reads, session_id, id).await?;
                (hash, size, None)
            }
            ArtifactSource::Bytes(bytes) => {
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
            metadata: serde_json::from_value(json!({
                (FILE_NAME_MEMBER): file_name,
                "workflowOutput": step,
                "saved": output.saved,
            }))?,
        };
        let manifest = self.daemon_manifest(payload, &hash, size);
        let record = write_published_manifest(&self.appender, manifest);
        if let Some(mut path) = spool {
            self.payloads
                .admit(path.to_path_buf(), &hash, record)
                .await?;
            path.disable_cleanup(true);
        } else {
            self.payloads.reference(&hash, size.get(), record).await?;
        }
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
    ) -> Result<(ContentHash, SafeInt<0>, Option<TempPath>), PortError> {
        let upload = self
            .admission
            .admit(expected.unwrap_or_default(), Some(name))
            .await?;
        let path = new_spool_path(self.admission.spool_folder());
        // The guard also owns the path when cancellation drops this future mid-copy.
        let (path, file) = tokio::task::spawn_blocking(move || {
            let file = sidekicks_platforms::create_new_file(&path, SPOOL_FILE_MODE)?;
            Ok::<_, io::Error>((TempPath::try_from_path(path)?, file))
        })
        .await??;
        let mut file = File::from_std(file);
        let mut hash = Sha256::new();
        let mut utf8 = mime_type
            .ends_with("charset=utf-8")
            .then(Utf8Check::default);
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
                self.admission
                    .reserve_chunk(&upload, length as u64, name)
                    .await?;
                0
            };
            file.write_all(&chunk).await?;
            file.flush().await?;
            upload.set_remaining_bytes(remaining);
            hash.update(&chunk);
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
        Ok((ContentHash::of_sha256(&hash.finalize()), size, Some(path)))
    }
}
