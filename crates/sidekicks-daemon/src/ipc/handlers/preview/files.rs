//! The channel selects the viewer. Resolve files through the session manifest only
//! after claiming that viewer's pending chooser. A sign-in has no session artifacts.

use futures::FutureExt as _;
use sidekicks_artifact::ingest::service::temporary::ArtifactError;
use sidekicks_artifact::validation::ArtifactPipeline;
use sidekicks_browser::host::Browser;
use sidekicks_browser::pages::Refusal;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::preview::methods::{
    PreviewScreencastFileChoose, PreviewScreencastFileStageComplete,
    PreviewScreencastFileStageStart, PreviewScreencastFileStageWrite,
    PreviewScreencastSaveAcknowledge, PreviewScreencastSaveRead,
};
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_provider::driver::attachments::{
    AttachmentResolver, ProviderAttachment, resolve_message_attachments,
};
use std::sync::Arc;

use super::{failure, screencast::viewer};
use crate::ipc::local_gateway::page_host::PageHostRole;

fn upload_failure(error: sidekicks_workflow::engine::ports::PortError) -> HandlerError {
    match error.downcast::<ArtifactError>() {
        Ok(error) => (*error).into(),
        Err(error) => failure(error),
    }
}

pub(super) fn register(
    registry: &mut MethodRegistryBuilder,
    browser: &Arc<Browser<PageHostRole>>,
    attachments: Arc<dyn AttachmentResolver>,
    pipeline: Arc<ArtifactPipeline>,
) -> Result<(), RegistrationError> {
    let service = Arc::clone(browser);
    let store = Arc::clone(&pipeline);
    registry.register::<PreviewScreencastFileChoose, _>(move |request, context| {
        let browser = Arc::clone(&service);
        let attachments = Arc::clone(&attachments);
        let store = Arc::clone(&store);
        async move {
            let answer = browser
                .claim_chooser(&viewer(&context)?, request)
                .await
                .map_err(failure)?;
            let request = answer.request();
            let mut sources = Vec::new();
            if let Some(id) = request.session_id {
                let ids = request
                    .files
                    .iter()
                    .map(|file| file.artifact_id)
                    .collect::<Vec<_>>();
                let files = resolve_message_attachments(attachments.as_ref(), &id, &ids)
                    .await
                    .map_err(|error| HandlerError::Internal(error.into()))?;
                for file in files {
                    let ProviderAttachment::Resolved(file) = file else {
                        return Err(failure(Refusal::FilePath.into()));
                    };
                    sources.push(
                        store
                            .select_attachment(file)
                            .map_err(|error| failure(error.into()))?,
                    );
                }
            }
            answer.set(sources).await.map_err(failure)
        }
        .boxed()
    })?;
    let service = Arc::clone(browser);
    registry.register::<PreviewScreencastFileStageStart, _>(move |request, context| {
        let browser = Arc::clone(&service);
        let pipeline = Arc::clone(&pipeline);
        async move {
            browser
                .start_upload(&viewer(&context)?, request, &pipeline)
                .await
                .map_err(upload_failure)
        }
        .boxed()
    })?;
    let service = Arc::clone(browser);
    registry.register::<PreviewScreencastFileStageWrite, _>(move |request, context| {
        let browser = Arc::clone(&service);
        async move {
            browser
                .write_upload(&viewer(&context)?, request)
                .await
                .map_err(upload_failure)
        }
        .boxed()
    })?;
    let service = Arc::clone(browser);
    registry.register::<PreviewScreencastFileStageComplete, _>(move |request, context| {
        let browser = Arc::clone(&service);
        async move {
            browser
                .complete_upload(&viewer(&context)?, request)
                .await
                .map_err(upload_failure)
        }
        .boxed()
    })?;
    let service = Arc::clone(browser);
    registry.register::<PreviewScreencastSaveRead, _>(move |request, context| {
        let browser = Arc::clone(&service);
        async move {
            browser
                .read_save(&viewer(&context)?, request)
                .await
                .map_err(failure)?;
            Ok(EmptyPayload {})
        }
        .boxed()
    })?;
    let service = Arc::clone(browser);
    registry.register::<PreviewScreencastSaveAcknowledge, _>(move |request, context| {
        let browser = Arc::clone(&service);
        async move {
            browser
                .acknowledge_save(&viewer(&context)?, request)
                .await
                .map_err(failure)?;
            Ok(EmptyPayload {})
        }
        .boxed()
    })
}
