//! Hosted writes run to settlement even if the window stops waiting. The host answers which
//! comments were published before the session marks them sent.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::git::hosting::{
    ChangeRequestIdentity, GitCheckLogReadRequest, GitReviewRecoverRequest, GitReviewSubmitRequest,
    GitReviewSubmitResponse, GitReviewThreadReplyRequest, GitReviewThreadResolveRequest,
    ReviewSubmitVerdict,
};
use sidekicks_contracts::git::local::GitSettledPayload;
use sidekicks_contracts::git::methods::{
    GitCheckLogRead, GitReviewRecover, GitReviewSubmit, GitReviewThreadReply,
    GitReviewThreadResolve,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::review_note::ReviewNoteSide;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_session::review_note::store::{HeldReview, ReviewAttempt, SessionReviewNoteStore};
use sidekicks_std::retry::read::read_with_one_retry;
use sidekicks_workspace::git::links;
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
                    let selected =
                        links::identify(&request.request_url, request.change_request_number)?;
                    let host = links::selected_host(
                        &service.git,
                        checkout.folder(),
                        &service.reads,
                        request.session_id,
                        &selected,
                        false,
                    )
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
                tokio::spawn(async move {
                    service
                        .change(request.session_id, async {
                            let checkout = service.checkout(request.session_id).await?;
                            let selected = links::identify(
                                &request.request_url,
                                request.change_request_number,
                            )
                            .map_err(refusal)?;
                            let host = links::selected_host(
                                &service.git,
                                checkout.folder(),
                                &service.reads,
                                request.session_id,
                                &selected,
                                true,
                            )
                            .await
                            .map_err(refusal)?;
                            let response = host.reply(&request).await.map_err(refusal)?;
                            service.requests.refresh(checkout.folder());
                            Ok(response)
                        })
                        .await
                })
                .await
                .map_err(|error| HandlerError::Internal(error.into()))?
            }
            .boxed()
        },
    )?;
    let service = Arc::clone(actions);
    builder.register::<GitReviewThreadResolve, _>(
        move |request: GitReviewThreadResolveRequest, _: HandlerContext| {
            let service = Arc::clone(&service);
            async move {
                tokio::spawn(async move {
                    service
                        .change(request.session_id, async {
                            let checkout = service.checkout(request.session_id).await?;
                            let selected = links::identify(
                                &request.request_url,
                                request.change_request_number,
                            )
                            .map_err(refusal)?;
                            let host = links::selected_host(
                                &service.git,
                                checkout.folder(),
                                &service.reads,
                                request.session_id,
                                &selected,
                                true,
                            )
                            .await
                            .map_err(refusal)?;
                            let response = host.resolve(&request).await.map_err(refusal)?;
                            service.requests.refresh(checkout.folder());
                            Ok(response)
                        })
                        .await
                })
                .await
                .map_err(|error| HandlerError::Internal(error.into()))?
            }
            .boxed()
        },
    )?;
    let service = Arc::clone(actions);
    let recovering = Arc::clone(&notes);
    builder.register::<GitReviewRecover, _>(
        move |request: GitReviewRecoverRequest, _: HandlerContext| {
            let service = Arc::clone(&service);
            let notes = Arc::clone(&recovering);
            async move {
                tokio::spawn(async move {
                    service
                        .change(request.session_id, recover(&service, &notes, request))
                        .await
                })
                .await
                .map_err(|error| HandlerError::Internal(error.into()))?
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
                tokio::spawn(async move {
                    service
                        .change(request.session_id, submit(&service, &notes, &request))
                        .await
                })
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
    let mut held = match notes
        .begin_review(session_id, &request.client_idempotency_key, Some(request))
        .await?
    {
        ReviewAttempt::Held(held) => held,
        ReviewAttempt::Completed(result) => return Ok(result),
    };
    let checkout = actions.checkout(session_id).await?;
    let selected = links::identify(&request.request_url, number).map_err(refusal)?;
    let host = links::selected_host(
        &actions.git,
        checkout.folder(),
        &actions.reads,
        session_id,
        &selected,
        true,
    )
    .await
    .map_err(refusal)?;
    held.select_branch_notes(&checkout).await.map_err(refusal)?;
    let failures = if held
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
            failures,
            ..GitReviewSubmitResponse::default()
        })
    } else {
        host.submit(request, held.notes(), &*held)
            .await
            .map(|mut result| {
                result.failures.extend(failures);
                result
            })
    };
    actions.requests.refresh(checkout.folder());
    match response {
        Ok(response) => settle(actions, *held, selected, response).await,
        Err(error) => {
            held.record_refusal(&actions.appender, failure(request, error.to_string()))
                .await?;
            Err(refusal(error))
        }
    }
}

async fn recover(
    actions: &Actions,
    notes: &SessionReviewNoteStore,
    request: GitReviewRecoverRequest,
) -> Result<GitReviewSubmitResponse, HandlerError> {
    let held = match notes
        .begin_review(request.session_id, &request.client_idempotency_key, None)
        .await?
    {
        ReviewAttempt::Held(held) => held,
        ReviewAttempt::Completed(result) => return Ok(result),
    };
    let receipt = held.pending().expect("recovery only opens a saved review");
    let selected = links::identify(
        &held.request().request_url,
        held.request().change_request_number,
    )
    .map_err(refusal)?;
    if selected.host_kind != receipt.kind() {
        return Err(refusal(HostingError::Refused));
    }
    let response = if let Some(resolution) = request.resolution {
        receipt
            .resolve(held.request(), resolution)
            .map_err(refusal)?
    } else {
        let checkout = actions.checkout(request.session_id).await?;
        let host = checkout.request_host(&selected).await.map_err(refusal)?;
        let recovered = host
            .recover(held.request(), held.notes(), receipt)
            .await
            .map_err(refusal)?;
        actions.requests.refresh(checkout.folder());
        recovered
    };
    settle(actions, *held, selected, response).await
}

async fn settle(
    actions: &Actions,
    held: HeldReview<'_>,
    selected: ChangeRequestIdentity,
    result: GitReviewSubmitResponse,
) -> Result<GitReviewSubmitResponse, HandlerError> {
    let request = held.request();
    let outcome = if result.posted_note_ids.is_empty() && result.review_url.is_none() {
        let detail = result
            .verdict_failure
            .as_ref()
            .or_else(|| result.failures.first().map(|item| &item.reason))
            .map_or("The review was not posted.", |detail| detail.as_str());
        failure(request, detail.to_owned())
    } else {
        GitSettledPayload::ReviewPosted {
            session_id: request.session_id,
            host_kind: selected.host_kind,
            request_number: selected.number,
            request_url: Some(selected.url),
            verdict: if result.verdict_failure.is_some() {
                ReviewSubmitVerdict::Comment
            } else {
                request.verdict
            },
        }
    };
    held.settle(&actions.appender, outcome, &result)
        .await
        .map_err(|error| {
            DomainError::new(
                "Could not record the review. Check the request before posting again.",
                RefusalCode::GitActionUnavailable,
            )
            .with_source(error)
        })?;
    Ok(result)
}

fn failure(request: &GitReviewSubmitRequest, detail: String) -> GitSettledPayload {
    GitSettledPayload::Failed {
        session_id: request.session_id,
        action: sidekicks_contracts::wire::text::NonEmptyText::new("Post review".to_owned())
            .expect("a nonempty action"),
        detail,
    }
}

pub(super) fn refusal(error: HostingError) -> HandlerError {
    DomainError::new(error.to_string(), RefusalCode::GitActionUnavailable)
        .with_source(error)
        .into()
}
