//! Before a session exists, serve the pick through a short-lived private spool. The feed owns the
//! copy until its last frame, cancellation or disconnect. A cover is always of the exact preview.

use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;
use sidekicks_contracts::artifacts::operations::ArtifactPictureSize;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::draft::{
    SessionAttachmentPreviewChunk, SessionAttachmentPreviewRequest,
};
use sidekicks_contracts::wire::attachment::Bytes;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_ipc::stream::feed::{Feed, SendGate};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};

use super::{StagedAttachmentStore, open_file};
use crate::admission::AdmittedUpload;
use crate::detection::detect_media_type;
use crate::ingest::service::in_process::{Spooled, copy_source};
use crate::picture_size::{PictureFormat, read_picture_size};
use crate::refusals::ArtifactError;
use crate::spool::Spool;
use crate::validation::SpooledPayload;

struct Preview {
    reader: tokio::fs::File,
    _spool: Arc<Spool>,
    _upload: AdmittedUpload,
    remaining: Option<u64>,
    size_bytes: SafeInt<0>,
    mime_type: NonEmptyText,
    digest: NonEmptyText,
    natural_size: Option<ArtifactPictureSize>,
    page_count: Option<SafeInt<1>>,
}

fn refused() -> DomainError {
    DomainError::new(
        "Couldn't read the selected file. Pick it again.",
        RefusalCode::SessionAttachmentRefused,
    )
}

impl StagedAttachmentStore {
    /// Reads one private copy without creating a session. Refuses a changed file on cover.
    pub async fn preview(
        &self,
        request: SessionAttachmentPreviewRequest,
    ) -> Result<Box<dyn Feed<Emission = SessionAttachmentPreviewChunk>>, ArtifactError> {
        let path = PathBuf::from(request.path.as_str());
        let source = tokio::task::spawn_blocking(move || open_file(&path))
            .await?
            .map_err(|cause| refused().with_detail(cause))?;
        let pipeline = &self.ingest.pipeline;
        let upload = pipeline.admission.admit(source.size_bytes, None).await?;
        let (spool, mut file) = pipeline.admission.open_spool().await?;
        let (mut spool, copy) = tokio::task::spawn_blocking(move || {
            let copy = copy_source(source.reader, &mut file, source.size_bytes, None);
            (spool, copy)
        })
        .await?;
        let (mut content_hash, leading_bytes, is_utf8, mut size_bytes) = match copy? {
            Spooled::Whole {
                content_hash,
                leading_bytes,
                is_utf8,
                size_bytes,
            } => (content_hash, leading_bytes, is_utf8, size_bytes),
            Spooled::SourceFailed(error) => return Err(refused().with_source(error).into()),
            Spooled::SourceChanged => return Err(refused().into()),
        };
        upload.set_remaining_bytes(0);
        let format = detect_media_type(&leading_bytes);
        let mut natural_size =
            if let Some(picture) = format.and_then(PictureFormat::from_file_format) {
                let selected = Arc::clone(&spool);
                tokio::task::spawn_blocking(move || {
                    read_picture_size(selected.read(size_bytes)?, picture)
                })
                .await??
            } else {
                None
            };
        let mime_type = SpooledPayload {
            spool: Arc::clone(&spool),
            format,
            is_utf8,
            declared_media_type: None,
        }
        .media_type();
        let mut page_count = None;
        if let Some(cover) = request.cover {
            if cover.digest.as_str() != content_hash.as_str() {
                return Err(refused().into());
            }
            let result = pipeline
                .worker
                .cover(
                    pipeline
                        .payloads
                        .open_file(&content_hash, size_bytes, Some(&spool)),
                    size_bytes,
                    natural_size.ok_or_else(refused)?,
                    content_hash.clone(),
                    cover.boxes.into_vec(),
                    Arc::clone(&pipeline.admission),
                )
                .await?;
            spool = result.spool;
            content_hash = result.content_hash;
            size_bytes = result.size_bytes.get();
        } else if mime_type == "application/pdf" {
            if let Some(page) = pipeline
                .worker
                .first_page(
                    pipeline
                        .payloads
                        .open_file(&content_hash, size_bytes, Some(&spool)),
                    size_bytes,
                    Arc::clone(&pipeline.admission),
                )
                .await
            {
                page_count = SafeInt::new(u64::from(page.page_count));
                natural_size = Some(page.size);
                content_hash = page.content_hash;
                size_bytes = page.size_bytes.get();
                spool = page.spool;
            }
        }
        let mut reader = spool.reader(size_bytes).await?;
        if mime_type == "application/pdf" && page_count.is_none() {
            // No preview was drawn. Do not send the original PDF as its preview.
            size_bytes = 0;
        }
        let remaining = if natural_size.is_some() || mime_type == "application/pdf" {
            size_bytes
        } else {
            let offset = request.offset.unwrap_or(SafeInt::ZERO).get();
            reader.seek(std::io::SeekFrom::Start(offset)).await?;
            size_bytes
                .saturating_sub(offset)
                .min(u64::try_from(ARTIFACT_CHUNK_MAX_BYTES).expect("a chunk fits in u64"))
        };
        Ok(Box::new(Preview {
            reader,
            _spool: spool,
            _upload: upload,
            remaining: Some(remaining),
            size_bytes: SafeInt::new(size_bytes).ok_or_else(refused)?,
            mime_type: NonEmptyText::new(mime_type).expect("a detected media type is non-empty"),
            digest: NonEmptyText::new(content_hash.as_str().to_owned())
                .expect("a digest is non-empty"),
            natural_size,
            page_count,
        }))
    }
}

impl Feed for Preview {
    type Emission = SessionAttachmentPreviewChunk;

    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<Self::Emission>, HandlerError>> {
        Box::pin(async move {
            let Some(remaining) = self.remaining else {
                return Ok(None);
            };
            if gate.ready().await.is_err() {
                return Ok(None);
            }
            let count = remaining
                .min(u64::try_from(ARTIFACT_CHUNK_MAX_BYTES).expect("a chunk fits in u64"));
            let mut bytes = vec![0; usize::try_from(count).expect("a chunk fits in memory")];
            self.reader
                .read_exact(&mut bytes)
                .await
                .map_err(ArtifactError::from)?;
            self.remaining = (count < remaining).then_some(remaining - count);
            Ok(Some(SessionAttachmentPreviewChunk {
                size_bytes: self.size_bytes,
                mime_type: self.mime_type.clone(),
                digest: self.digest.clone(),
                natural_size: self.natural_size,
                page_count: self.page_count,
                bytes: Bytes::new(bytes.into()).expect("one chunk"),
            }))
        })
    }
}
