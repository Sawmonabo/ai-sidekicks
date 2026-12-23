//! Hosted writes run to settlement even if the window stops waiting. The host answers which
//! comments were published before the session marks them sent.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::git::hosting::{
    GitCheckLogReadRequest, GitReviewSubmitRequest, GitReviewSubmitResponse,
    GitReviewThreadReplyRequest, GitReviewThreadResolveRequest, ReviewSubmitVerdict,
};
use sidekicks_contracts::git::local::GitSettledPayload;
use sidekicks_contracts::git::methods::{
    GitCheckLogRead, GitReviewSubmit, GitReviewThreadReply, GitReviewThreadResolve,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::review_note::ReviewNoteSide;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_session::review_note::store::SessionReviewNoteStore;
use sidekicks_std::retry::read::read_with_one_retry;
use sidekicks_workspace::git::process::hosting::HostingError;

use super::{Actions, read_failure};

/// Attaches check logs, review submission and review thread writes to the session checkout.
pub(super) fn register(
    builder: &mut MethodRegistryBuilder,
    actions: &Arc<Actions>,
    notes: Arc<SessionReviewNoteStore>,
) -> Result<(), RegistrationError> {
    let service = Arc::clone(actions);
    builder.register::<GitCheckLogRead, _>(
        move |request: GitCheckLogReadRequest, context: HandlerContext| {
            let service = Arc::clone(&service);
            async move {
                let checkout = service.checkout(request.session_id).await?;
                let read = || async {
                    let host = checkout.hosting().await?;
                    host.require_request(request.change_request_number, &request.request_url)
                        .await?;
                    host.check_log(&request).await
                };
                tokio::select! {
                    () = context.cancellation.cancelled() => Err(HandlerError::Canceled),
                    result = read_with_one_retry(read, HostingError::is_retryable) =>
                        result.map_err(|error| DomainError::new(
                            "Couldn't load check log", RefusalCode::GitReadFailed,
                        ).with_source(error).into()),
                }
            }
            .boxed()
        },
    )?;
    let service = Arc::clone(actions);
    builder.register::<GitReviewThreadReply, _>(
        move |request: GitReviewThreadReplyRequest, _: HandlerContext| {
            let service = Arc::clone(&service);
            async move {
                let checkout = service.checkout(request.session_id).await?;
                let host = checkout.hosting().await.map_err(read_failure)?;
                host.require_request(request.change_request_number, &request.request_url)
                    .await
                    .map_err(refusal)?;
                let response = host.reply(&request).await.map_err(refusal)?;
                service.requests.refresh(checkout.folder());
                Ok(response)
            }
            .boxed()
        },
    )?;
    let service = Arc::clone(actions);
    builder.register::<GitReviewThreadResolve, _>(
        move |request: GitReviewThreadResolveRequest, _: HandlerContext| {
            let service = Arc::clone(&service);
            async move {
                let checkout = service.checkout(request.session_id).await?;
                let host = checkout.hosting().await.map_err(read_failure)?;
                host.require_request(request.change_request_number, &request.request_url)
                    .await
                    .map_err(refusal)?;
                let response = host.resolve(&request).await.map_err(refusal)?;
                service.requests.refresh(checkout.folder());
                Ok(response)
            }
            .boxed()
        },
    )?;
    let service = Arc::clone(actions);
    builder.register::<GitReviewSubmit, _>(
        move |request: GitReviewSubmitRequest, _: HandlerContext| {
            let service = Arc::clone(&service);
            let notes = Arc::clone(&notes);
            async move {
                tokio::spawn(async move { submit(&service, &notes, &request).await })
                    .await
                    .map_err(|error| HandlerError::Internal(error.into()))?
            }
            .boxed()
        },
    )
}

async fn submit(
    actions: &Actions,
    notes: &SessionReviewNoteStore,
    request: &GitReviewSubmitRequest,
) -> Result<GitReviewSubmitResponse, HandlerError> {
    let session_id = request.session_id;
    let number = request.change_request_number;
    let mut held = notes.begin_review(request).await?;
    let checkout = actions.checkout(session_id).await?;
    let host = checkout.hosting().await.map_err(read_failure)?;
    host.require_request(number, &request.request_url)
        .await
        .map_err(refusal)?;
    let failures = if !held.has_pending()
        && held
            .notes()
            .iter()
            .any(|note| note.side == ReviewNoteSide::Removed)
    {
        let pair = host.comparison(number).await.map_err(read_failure)?;
        held.check_removed_lines(pair.base.commit, pair.head.commit)
            .await?
    } else {
        Vec::new()
    };
    let response = if held.notes().is_empty()
        && !failures.is_empty()
        && request.body.is_none()
        && request.verdict == ReviewSubmitVerdict::Comment
    {
        Ok(GitReviewSubmitResponse {
            posted_note_ids: Vec::new(),
            review_url: None,
            verdict_failure: None,
            failures,
        })
    } else {
        host.submit(request, held.notes(), &held)
            .await
            .map(|mut result| {
                result.failures.extend(failures);
                result
            })
    };
    let (outcome, posted) = match &response {
        Ok(result) => {
            let event = if result.posted_note_ids.is_empty() && result.review_url.is_none() {
                let detail = result
                    .verdict_failure
                    .as_ref()
                    .or_else(|| result.failures.first().map(|item| &item.reason))
                    .expect("a review without a post reports why");
                failure(request, detail.as_str().to_owned())
            } else {
                GitSettledPayload::ReviewPosted {
                    session_id,
                    host_kind: host.kind(),
                    request_number: number,
                    verdict: if result.verdict_failure.is_some() {
                        ReviewSubmitVerdict::Comment
                    } else {
                        request.verdict
                    },
                }
            };
            (event, result.posted_note_ids.as_slice())
        }
        Err(error) => (failure(request, error.to_string()), &[][..]),
    };
    actions.requests.refresh(checkout.folder());
    held.settle(&actions.appender, outcome, posted)
        .await
        .map_err(|error| {
            DomainError::new(
                "Could not record the review. Check the request before posting again.",
                RefusalCode::GitActionUnavailable,
            )
            .with_source(error)
        })?;
    response.map_err(refusal)
}

fn failure(request: &GitReviewSubmitRequest, detail: String) -> GitSettledPayload {
    GitSettledPayload::Failed {
        session_id: request.session_id,
        action: sidekicks_contracts::wire::text::NonEmptyText::new("Post review".to_owned())
            .expect("a nonempty action"),
        detail,
    }
}

fn refusal(error: HostingError) -> HandlerError {
    DomainError::new(error.to_string(), RefusalCode::GitActionUnavailable)
        .with_source(error)
        .into()
}
