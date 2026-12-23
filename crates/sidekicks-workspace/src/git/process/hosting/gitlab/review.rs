//! Publish just this submission's drafts. An explicit review decision and publishing notes
//! are different operations in GitLab, so a refused verdict must not requeue posted notes.

use std::collections::{HashMap, HashSet};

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

use super::super::{HostDraft, ReviewJournal};
use super::{
    GitHosting, HEAD_CHANGED, HostingError, User, discussions, position, read, request_path,
    reviewers,
};

#[derive(Deserialize)]
struct Server {
    version: String,
}

#[derive(Deserialize)]
struct Draft {
    id: u64,
    author_id: u64,
}

struct Pending {
    id: u64,
    author: u64,
    note_id: ReviewNoteId,
}

/// Submits eligible notes and one verdict. A failure after publication preserves the posted ids.
pub(in super::super) async fn submit(
    host: &GitHosting<'_>,
    request: &GitReviewSubmitRequest,
    notes: &[ReviewNote],
    journal: &impl ReviewJournal,
) -> Result<GitReviewSubmitResponse, HostingError> {
    let path = request_path(host, request.change_request_number);
    let merge_request = read(host, request.change_request_number).await?;
    if merge_request.sha != request.head_commit_id || merge_request.web_url != request.request_url {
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
                author: draft.author_id,
                note_id: note.note_id,
            }),
            Err(error) => response
                .failures
                .push(failure(note.note_id, &error.to_string())),
        }
    }

    if !pending.is_empty() {
        let receipts: Vec<_> = pending
            .iter()
            .map(|draft| {
                (
                    draft.note_id,
                    HostDraft::Gitlab {
                        id: draft.id,
                        author: draft.author,
                    },
                )
            })
            .collect();
        journal.remember(&receipts).await?;
        let current = read(host, request.change_request_number).await?;
        if current.sha != request.head_commit_id || current.web_url != request.request_url {
            let unconfirmed = pending
                .iter()
                .map(|draft| (draft.note_id, HEAD_CHANGED.to_owned()))
                .collect();
            confirm(
                host,
                &path,
                &pending,
                notes,
                journal,
                unconfirmed,
                &mut response,
            )
            .await?;
            response.verdict_failure = Some(reason(HEAD_CHANGED));
            return Ok(response);
        }
    }
    let mut unconfirmed = HashMap::new();
    let publication = if pending.is_empty() && !has_summary && viewer.is_none() {
        Ok(())
    } else if scoped {
        let result = publish_review(host, &drafts, request, &pending).await;
        if let Err(error) = &result {
            unconfirmed.extend(
                pending
                    .iter()
                    .map(|draft| (draft.note_id, error.to_string())),
            );
        }
        result
    } else {
        publish_individually(
            host,
            &path,
            &pending,
            request.body.as_ref(),
            &mut unconfirmed,
        )
        .await
    };
    if !pending.is_empty() {
        confirm(
            host,
            &path,
            &pending,
            notes,
            journal,
            unconfirmed,
            &mut response,
        )
        .await?;
    }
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
) -> Result<(), HostingError> {
    let ids: Vec<_> = pending.iter().map(|draft| draft.id).collect();
    let mut input = json!({"ids": ids});
    if let Some(body) = &request.body {
        input["note"] = json!(body);
    }
    // A "reviewed" state would clear a previous request for changes on a plain comment.
    if request.verdict == ReviewSubmitVerdict::RequestChanges {
        input["reviewer_state"] = json!("requested_changes");
    }
    host.api_empty("POST", &format!("{path}/bulk_publish"), Some(&input))
        .await
}

async fn publish_individually(
    host: &GitHosting<'_>,
    path: &str,
    pending: &[Pending],
    summary: Option<&NonEmptyText>,
    unconfirmed: &mut HashMap<ReviewNoteId, String>,
) -> Result<(), HostingError> {
    let drafts = format!("{path}/draft_notes");
    for draft in pending {
        let publish = format!("{drafts}/{}/publish", draft.id);
        // Older servers can delete a draft without creating its discussion, even on a 204.
        let detail = host.api_empty("PUT", &publish, None).await.map_or_else(
            |error| error.to_string(),
            |()| "GitLab left this note unpublished.".to_owned(),
        );
        unconfirmed.insert(draft.note_id, detail);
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

/// Checks only the previous attempt, including partial publication on older servers.
pub(in super::super) async fn reconcile(
    host: &GitHosting<'_>,
    request: &GitReviewSubmitRequest,
    notes: &[ReviewNote],
    journal: &impl ReviewJournal,
    response: &mut GitReviewSubmitResponse,
) -> Result<(), HostingError> {
    let path = request_path(host, request.change_request_number);
    let mut pending = Vec::new();
    let mut unconfirmed = HashMap::new();
    for (note_id, draft) in journal.pending() {
        let HostDraft::Gitlab { id, author } = *draft else {
            return Err(HostingError::Refused);
        };
        pending.push(Pending {
            id,
            author,
            note_id: *note_id,
        });
        unconfirmed.insert(*note_id, "GitLab did not publish this draft.".into());
    }
    confirm(host, &path, &pending, notes, journal, unconfirmed, response).await
}

// A failed summary can follow successful notes. Even a 204 can leave invalid drafts pending.
async fn confirm(
    host: &GitHosting<'_>,
    path: &str,
    pending: &[Pending],
    notes: &[ReviewNote],
    journal: &impl ReviewJournal,
    mut unconfirmed: HashMap<ReviewNoteId, String>,
    response: &mut GitReviewSubmitResponse,
) -> Result<(), HostingError> {
    let drafts = format!("{path}/draft_notes");
    let viewer: User = host.api("GET", "user", None).await?;
    if pending.iter().any(|draft| draft.author != viewer.id) {
        return Err(HostingError::Host(
            "Check the review with the GitLab account that submitted it.".into(),
        ));
    }
    let remaining: HashSet<_> = read_with_one_retry(
        || host.api_pages::<Draft>(&drafts),
        HostingError::is_retryable,
    )
    .await
    .map_err(|error| {
        HostingError::Host(format!(
            "Couldn't confirm which comments posted. Submit again to check GitLab. {error}"
        ))
    })?
    .into_iter()
    .map(|draft| draft.id)
    .collect();
    let mut uncertain = Vec::new();
    let mut unpublished = Vec::new();
    for draft in pending {
        if remaining.contains(&draft.id) {
            unpublished.push(draft);
        } else if unconfirmed.contains_key(&draft.note_id) {
            uncertain.push(draft.note_id);
        } else {
            response.posted_note_ids.push(draft.note_id);
        }
    }
    if !uncertain.is_empty() {
        discussions::confirm_posts(host, path, viewer.id, notes, &uncertain).await?;
        response.posted_note_ids.extend(uncertain);
    }
    // A deletion that races publication must not release the held note for a second post.
    for draft in unpublished {
        let result = host
            .api_empty("DELETE", &format!("{drafts}/{}", draft.id), None)
            .await;
        let detail = unconfirmed
            .remove(&draft.note_id)
            .unwrap_or_else(|| "GitLab left this note unpublished.".into());
        let detail = match result {
            Ok(()) => {
                journal.release(&[draft.note_id]).await?;
                detail
            }
            Err(error) => format!("{detail} Couldn't confirm draft removal. {error}"),
        };
        response.failures.push(failure(draft.note_id, &detail));
    }
    Ok(())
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
