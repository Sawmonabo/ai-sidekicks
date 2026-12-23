//! Publish just this submission's drafts. An explicit review decision and publishing notes
//! are different operations in GitLab, so a refused verdict must not requeue posted notes.

use std::collections::HashSet;

use semver::Version;
use serde::Deserialize;
use serde_json::json;
use sidekicks_contracts::git::hosting::{
    GitReviewSubmitRequest, GitReviewSubmitResponse, ReviewNoteFailure, ReviewSubmitVerdict,
};
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::review_note::{ReviewNote, ReviewNoteId};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_std::retry::read::read_with_one_retry;

use super::{
    GitHosting, HEAD_CHANGED, HostingError, User, position, read, request_path, reviewers,
};

#[derive(Deserialize)]
struct Server {
    version: String,
}

#[derive(Deserialize)]
struct Draft {
    id: u64,
}

struct Pending {
    id: u64,
    note_id: ReviewNoteId,
}

/// Submits eligible notes and one verdict. A failure after publication preserves the posted ids.
pub(in super::super) async fn submit(
    host: &GitHosting<'_>,
    request: &GitReviewSubmitRequest,
    notes: &[ReviewNote],
) -> Result<GitReviewSubmitResponse, HostingError> {
    let path = request_path(host, request.change_request_number);
    let merge_request = read(host, request.change_request_number).await?;
    if merge_request.sha != request.head_commit_id {
        return Err(HostingError::Host(HEAD_CHANGED.into()));
    }
    let mut response = GitReviewSubmitResponse {
        review_url: None,
        verdict_failure: None,
        posted_note_ids: Vec::new(),
        failures: Vec::new(),
    };
    let positions = position::prepare(host, &merge_request, notes, &mut response.failures).await;
    let has_summary = request.body.is_some();
    if positions.is_empty() && !has_summary && request.verdict == ReviewSubmitVerdict::Comment {
        if response.failures.is_empty() {
            return Err(HostingError::Host("There are no comments to post.".into()));
        }
        return Ok(response);
    }

    let only_approval =
        positions.is_empty() && !has_summary && request.verdict == ReviewSubmitVerdict::Approve;
    let scoped = !only_approval && supports_draft_selection(host).await?;
    let viewer = if request.verdict == ReviewSubmitVerdict::RequestChanges {
        if !scoped {
            return Err(HostingError::Host(
                "This GitLab host can only request changes by publishing all your pending drafts."
                    .into(),
            ));
        }
        Some(host.api::<User>("GET", "user", None).await?)
    } else {
        None
    };

    let drafts = format!("{path}/draft_notes");
    let mut pending = Vec::with_capacity(positions.len());
    for (note, position) in positions {
        let input = json!({"note": note.body, "position": position});
        match host.api::<Draft>("POST", &drafts, Some(&input)).await {
            Ok(draft) => pending.push(Pending {
                id: draft.id,
                note_id: note.note_id,
            }),
            Err(error) => response
                .failures
                .push(failure(note.note_id, &error.to_string())),
        }
    }

    let publication = if pending.is_empty() && !has_summary && viewer.is_none() {
        Ok(())
    } else if scoped {
        publish_review(host, &drafts, request, &pending, &mut response).await
    } else {
        publish_individually(host, &path, &pending, request.body.as_ref(), &mut response).await
    };
    if let Err(error) = publication {
        if response.posted_note_ids.is_empty() && response.failures.is_empty() {
            return Err(error);
        }
        response.verdict_failure = Some(reason(&error.to_string()));
        return Ok(response);
    }

    let verdict = match request.verdict {
        ReviewSubmitVerdict::Approve => approve(host, &path, &merge_request.sha).await,
        ReviewSubmitVerdict::RequestChanges => {
            let viewer = viewer.expect("requesting changes read the signed-in identity");
            check_changes_requested(host, &path, viewer.id).await
        }
        ReviewSubmitVerdict::Comment if !has_summary && response.posted_note_ids.is_empty() => {
            return Ok(response);
        }
        ReviewSubmitVerdict::Comment => Ok(()),
    };
    if let Err(error) = verdict {
        if response.posted_note_ids.is_empty() && !has_summary {
            if response.failures.is_empty() {
                return Err(error);
            }
            response.verdict_failure = Some(reason(&error.to_string()));
            return Ok(response);
        }
        response.verdict_failure = Some(reason(&error.to_string()));
    }
    response.review_url = Some(merge_request.web_url);
    Ok(response)
}

async fn supports_draft_selection(host: &GitHosting<'_>) -> Result<bool, HostingError> {
    // Before GitLab 19.7 bulk_publish silently ignores ids, including an empty selection.
    let server: Server = host.api("GET", "version", None).await?;
    let release = server
        .version
        .strip_suffix("-ee")
        .or_else(|| server.version.strip_suffix("-ce"))
        .unwrap_or(&server.version);
    let version = Version::parse(release).map_err(|error| HostingError::Host(error.to_string()))?;
    Ok(version >= Version::new(19, 7, 0))
}

async fn publish_review(
    host: &GitHosting<'_>,
    path: &str,
    request: &GitReviewSubmitRequest,
    pending: &[Pending],
    response: &mut GitReviewSubmitResponse,
) -> Result<(), HostingError> {
    let ids: Vec<_> = pending.iter().map(|draft| draft.id).collect();
    let mut input = json!({"ids": ids});
    if let Some(body) = &request.body {
        input["note"] = json!(body);
    }
    match request.verdict {
        ReviewSubmitVerdict::RequestChanges => input["reviewer_state"] = json!("requested_changes"),
        ReviewSubmitVerdict::Comment => input["reviewer_state"] = json!("reviewed"),
        ReviewSubmitVerdict::Approve => {}
    }
    let result = host
        .api_empty("POST", &format!("{path}/bulk_publish"), Some(&input))
        .await;
    if pending.is_empty() {
        return result;
    }

    // A failed summary can follow successful notes. Even a 204 can leave invalid drafts pending.
    let remaining: HashSet<_> =
        read_with_one_retry(|| host.api_pages::<Draft>(path), HostingError::is_retryable)
            .await
            .map_err(|error| {
                HostingError::Host(format!(
                    "Couldn't confirm which comments posted. Check GitLab before retrying. {error}"
                ))
            })?
            .into_iter()
            .map(|draft| draft.id)
            .collect();
    for draft in pending {
        if remaining.contains(&draft.id) {
            let detail = result.as_ref().err().map_or_else(
                || "GitLab left this note unpublished.".into(),
                ToString::to_string,
            );
            discard_unpublished(host, path, draft, detail, response).await;
        } else {
            response.posted_note_ids.push(draft.note_id);
        }
    }
    result
}

async fn publish_individually(
    host: &GitHosting<'_>,
    path: &str,
    pending: &[Pending],
    summary: Option<&NonEmptyText>,
    response: &mut GitReviewSubmitResponse,
) -> Result<(), HostingError> {
    let drafts = format!("{path}/draft_notes");
    for draft in pending {
        let publish = format!("{drafts}/{}/publish", draft.id);
        match host.api_empty("PUT", &publish, None).await {
            Ok(()) => response.posted_note_ids.push(draft.note_id),
            Err(error) => {
                discard_unpublished(host, &drafts, draft, error.to_string(), response).await;
            }
        }
    }
    if let Some(body) = summary {
        host.api_empty(
            "POST",
            &format!("{path}/notes"),
            Some(&json!({"body": body})),
        )
        .await?;
    }
    Ok(())
}

async fn discard_unpublished(
    host: &GitHosting<'_>,
    path: &str,
    draft: &Pending,
    detail: String,
    response: &mut GitReviewSubmitResponse,
) {
    let reason = match host
        .api_empty("DELETE", &format!("{path}/{}", draft.id), None)
        .await
    {
        Ok(()) => detail,
        Err(error) => format!("{detail} Couldn't remove the unpublished draft. {error}"),
    };
    response.failures.push(failure(draft.note_id, &reason));
}

async fn approve(
    host: &GitHosting<'_>,
    path: &str,
    head: &GitObjectId,
) -> Result<(), HostingError> {
    host.api_empty(
        "POST",
        &format!("{path}/approve"),
        Some(&json!({"sha": head})),
    )
    .await
}

async fn check_changes_requested(
    host: &GitHosting<'_>,
    path: &str,
    viewer: u64,
) -> Result<(), HostingError> {
    // GitLab records a comment instead if this reviewer cannot block the merge.
    if read_with_one_retry(|| reviewers(host, path), HostingError::is_retryable)
        .await?
        .iter()
        .any(|reviewer| reviewer.user.id == viewer && reviewer.state == "requested_changes")
    {
        Ok(())
    } else {
        Err(HostingError::Host(
            "GitLab did not record a request for changes.".into(),
        ))
    }
}

/// Associates the host's refusal with the held note that can be retried.
pub(super) fn failure(note_id: ReviewNoteId, detail: &str) -> ReviewNoteFailure {
    ReviewNoteFailure {
        note_id,
        reason: reason(detail),
    }
}

fn reason(detail: &str) -> NonEmptyText {
    NonEmptyText::new(detail.to_owned()).unwrap_or_else(|| {
        NonEmptyText::new("GitLab refused the review.".into()).expect("a nonempty refusal")
    })
}
