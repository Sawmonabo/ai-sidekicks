//! The frozen sheet and its revisions share the session's attachment turn.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_browser::host::Browser;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::preview::marks::{PreviewMarkSendRequest, PreviewMarkSendResponse};
use sidekicks_contracts::preview::methods::{PreviewMarkSend, PreviewMarkSnapshot};
use sidekicks_contracts::preview::page::PreviewPageRequest;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{MethodRegistryBuilder, RegistrationError};

use crate::ipc::handlers::session::attachments::SessionAttachmentMethods;
use crate::ipc::local_gateway::page_host::PageHostRole;

/// Stage only the picture the caller froze, never a fresh capture of the current page.
pub(crate) fn register(
    registry: &mut MethodRegistryBuilder,
    browser: Arc<Browser<PageHostRole>>,
    attachments: Arc<SessionAttachmentMethods>,
) -> Result<(), RegistrationError> {
    let snapshots = Arc::clone(&browser);
    let turns = Arc::clone(&attachments);
    registry.register::<PreviewMarkSnapshot, _>(move |request: PreviewPageRequest, _| {
        let browser = Arc::clone(&snapshots);
        let turns = Arc::clone(&turns);
        async move {
            let _turn = turns.turns.acquire(request.session_id).await;
            browser.freeze_marks(request).await.map_err(super::failure)
        }
        .boxed()
    })?;
    registry.register::<PreviewMarkSend, _>(move |request: PreviewMarkSendRequest, _| {
        let browser = Arc::clone(&browser);
        let attachments = Arc::clone(&attachments);
        async move {
            let _turn = attachments.turns.acquire(request.session_id).await;
            let marks = browser
                .resolve_marks(&request)
                .await
                .map_err(super::failure)?
                .ok_or_else(|| {
                    DomainError::new(
                        "The page snapshot is no longer held.",
                        RefusalCode::PreviewMarkSnapshotNotHeld,
                    )
                })?;
            let staged = attachments
                .stage_marks(request.session_id, marks, request.image.into_bytes().into())
                .await?;
            Ok(PreviewMarkSendResponse { staged })
        }
        .boxed()
    })
}
