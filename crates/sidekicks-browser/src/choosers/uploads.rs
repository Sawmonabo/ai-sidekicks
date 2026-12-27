//! A sign-in has neither a session nor a publishable artifact. Only its active
//! chooser, on the very connection that opened it, can stage temporary files.

use sidekicks_artifact::ingest::service::temporary::{TemporaryName, TemporaryUploads};
use sidekicks_artifact::validation::ArtifactPipeline;
use sidekicks_contracts::artifacts::ingest::{
    ArtifactIngestCompleteRequest, ArtifactIngestStartResponse, ArtifactIngestWriteRequest,
    ArtifactIngestWriteResponse,
};
use sidekicks_contracts::preview::screencast::{
    PreviewScreencastFileStageCompleteResponse, PreviewScreencastFileStageStartRequest,
};
use sidekicks_contracts::preview::staging::PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES;
use sidekicks_std::mutex_lock::lock;
use std::sync::Arc;

use super::{Question, Scratch};
use crate::cdp::Result;
use crate::host::Browser;
use crate::page_link::PageLink;
use crate::pages::Refusal;
use crate::screencast::Viewer;

pub(super) struct Uploads {
    // Close any in-progress upload before scheduling its folder's removal.
    pub(super) files: TemporaryUploads,
    _folder: Scratch,
}

impl<L: PageLink + 'static> Browser<L> {
    /// Reserve one temporary upload without manufacturing a session or accepting a path.
    pub async fn start_upload(
        &self,
        viewer: &Viewer,
        request: PreviewScreencastFileStageStartRequest,
        pipeline: &ArtifactPipeline,
    ) -> Result<ArtifactIngestStartResponse> {
        let question = self
            .with_viewer(viewer, &request.page_id, None, async |page, watching, _| {
                let question = lock(&page.input_owner().files.pending)
                    .clone()
                    .ok_or(Refusal::NoPage)?;
                if question.device.message_id != request.message_id
                    || !question.device.watching.ptr_eq(&Arc::downgrade(&watching))
                {
                    return Err(Refusal::NoPage.into());
                }
                Ok(question)
            })
            .await?;
        let mut selected = question.uploads.lock().await;
        question.check()?;
        if lock(&question.reply).is_none() {
            return Err(Refusal::NoPage.into());
        }
        if selected.is_none() {
            let area = question.area.clone();
            *selected = Some(
                tokio::task::spawn_blocking(move || -> Result<Uploads> {
                    let folder = area.scratch()?;
                    Ok(Uploads {
                        files: folder.uploads()?,
                        _folder: folder,
                    })
                })
                .await??,
            );
        }
        let uploads = selected.as_mut().expect("an open temporary folder");
        let response = uploads
            .files
            .start(
                pipeline,
                TemporaryName::Stream,
                request.client_idempotency_key,
                request.file_name.as_str(),
                request.declared_size_bytes.get(),
                PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES,
            )
            .await?;
        question.check()?;
        Ok(response)
    }

    async fn upload(&self, viewer: &Viewer, id: &str) -> Result<Arc<Question>> {
        for page in self.inner.data.sign_ins_of(viewer).await {
            let question = {
                let held = page.lock().await;
                held.as_ref()
                    .and_then(|page| lock(&page.input_owner().files.pending).clone())
            };
            if let Some(question) = question
                && question.check().is_ok()
                && &question.device.viewer == viewer
                && question
                    .uploads
                    .lock()
                    .await
                    .as_ref()
                    .is_some_and(|picked| picked.files.contains(id))
            {
                return Ok(Arc::clone(&question));
            }
        }
        Err(TemporaryUploads::unknown(id).into())
    }

    /// Write one ordered chunk through the ordinary ingest writer.
    pub async fn write_upload(
        &self,
        viewer: &Viewer,
        request: ArtifactIngestWriteRequest,
    ) -> Result<ArtifactIngestWriteResponse> {
        let question = self.upload(viewer, request.ingest_id.as_str()).await?;
        let mut selected = question.uploads.lock().await;
        let picked = selected.as_mut().ok_or(Refusal::NoPage)?;
        if question.check().is_err() || lock(&question.reply).is_none() {
            return Err(TemporaryUploads::unknown(request.ingest_id.as_str()).into());
        }
        Ok(picked.files.write(request).await?)
    }

    /// Keep the upload under this question until handoff or cancellation.
    pub async fn complete_upload(
        &self,
        viewer: &Viewer,
        request: ArtifactIngestCompleteRequest,
    ) -> Result<PreviewScreencastFileStageCompleteResponse> {
        let id = request.ingest_id.as_str();
        let question = self.upload(viewer, id).await?;
        let mut selected = question.uploads.lock().await;
        let picked = selected.as_mut().ok_or(Refusal::NoPage)?;
        if question.check().is_err() || lock(&question.reply).is_none() {
            return Err(TemporaryUploads::unknown(id).into());
        }
        let artifact_id = picked.files.complete(id).await?;
        question.check()?;
        Ok(PreviewScreencastFileStageCompleteResponse { artifact_id })
    }
}
