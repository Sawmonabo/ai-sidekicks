//! Publish just this submission's drafts. An explicit review decision and publishing notes
//! are different operations in GitLab, so a refused verdict must not requeue posted notes.

use std::collections::HashMap;

use semver::Version;
use serde::Deserialize;
use serde_json::json;
use sidekicks_contracts::git::hosting::{
    GitReviewSubmitRequest, GitReviewSubmitResponse, ReviewNoteFailure, ReviewSubmitVerdict,
};
use sidekicks_contracts::review_note::{ReviewNote, ReviewNoteId};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_std::retry::read::read_with_one_retry;

use super::super::api::graph;
use super::super::{HostReview, ReviewJournal};
use super::{
    Approvals, GitHosting, HEAD_CHANGED, HostingError, MergeRequest, User, discussions, handle,
    position, read, request_path, reviewers,
};

#[derive(Deserialize)]
struct Server {
    version: String,
}

#[derive(Deserialize)]
struct Draft {
    id: u64,
    author_id: u64,
    note: String,
}

type Selected = (ReviewNoteId, Option<u64>);

#[derive(Deserialize)]
struct Note {
    id: u64,
}

#[derive(Deserialize)]
struct Published {
    author: User,
}

#[derive(Deserialize)]
struct Discussion {
    notes: Vec<Published>,
}

/// Submits eligible notes and one verdict. Only a known result retires the receipt.
pub(in super::super) async fn submit(
    host: &GitHosting<'_>,
    request: &GitReviewSubmitRequest,
    notes: &[ReviewNote],
    journal: &impl ReviewJournal,
) -> Result<GitReviewSubmitResponse, HostingError> {
    let path = request_path(host, request.change_request_number);
    let (merge_request, viewer) = current(host, request).await?;
    let mut response = GitReviewSubmitResponse::default();
    let mut positions =
        position::prepare(host, &merge_request, notes, &mut response.failures).await;
    let scoped = !positions.is_empty() && supports_draft_selection(host).await?;
    let drafts = format!("{path}/draft_notes");
    let mut selected = Vec::with_capacity(positions.len());
    if scoped {
        journal
            .remember(&HostReview::Preparing {
                kind: host.kind(),
                notes: positions.iter().map(|(note, _)| note.note_id).collect(),
            })
            .await?;
        for (note, position) in positions.drain(..) {
            let input = json!({"note": note.body, "position": position});
            match host.api::<Draft>("POST", &drafts, Some(&input)).await {
                Ok(draft) if draft.author_id == viewer && draft.note == note.body.as_str() => {
                    selected.push((note.note_id, Some(draft.id)));
                }
                Ok(_) => return Err(account_changed()),
                Err(error @ HostingError::Host(_)) => response
                    .failures
                    .push(failure(note.note_id, &error.to_string())),
                Err(error) => return Err(uncertain(&error)),
            }
        }
    } else {
        // Older hosts can publish unrelated drafts when a requested draft no longer exists.
        selected.extend(positions.iter().map(|(note, _)| (note.note_id, None)));
    }
    if selected.is_empty()
        && request.body.is_none()
        && request.verdict == ReviewSubmitVerdict::Comment
    {
        if response.failures.is_empty() {
            return Err(HostingError::Host("There are no comments to post.".into()));
        }
        return Ok(response);
    }

    let (after_note, prior_verdict) = tokio::try_join!(
        latest_note(host, &path, !selected.is_empty() || request.body.is_some()),
        has_verdict(host, &path, viewer, request.verdict),
    )?;
    journal
        .remember(&HostReview::Gitlab {
            drafts: selected.clone(),
            after_note,
            prior_verdict,
        })
        .await?;
    if scoped && !selected.is_empty() {
        let pending = pending_drafts(host, &drafts).await?;
        for &(note_id, draft) in &selected {
            if !draft
                .and_then(|id| pending.get(&id))
                .is_some_and(|row| row.matches(note_id, notes, viewer))
            {
                return Err(changed_draft());
            }
        }
        current(host, request).await?;
        let ids: Vec<_> = selected.iter().filter_map(|(_, id)| *id).collect();
        let mut input = json!({"ids": ids});
        if let Some(body) = &request.body {
            input["note"] = json!(body);
        }
        // Sending "reviewed" here would clear a previous request for changes.
        let published = host
            .api_empty("POST", &format!("{drafts}/bulk_publish"), Some(&input))
            .await;
        if let Err(error) = &published {
            if !matches!(error, HostingError::Host(_)) {
                return Err(uncertain(error));
            }
            response.verdict_failure = Some(reason(&error.to_string()));
        }
        response.summary_posted = published.is_ok() && request.body.is_some();
        confirm_drafts(
            host,
            &path,
            &selected,
            notes,
            viewer,
            after_note,
            &mut response,
        )
        .await?;
    } else {
        current(host, request).await?;
        for (note, position) in positions {
            let input = json!({"body": note.body, "position": position});
            match host
                .api::<Discussion>("POST", &format!("{path}/discussions"), Some(&input))
                .await
            {
                Ok(post)
                    if post
                        .notes
                        .first()
                        .is_some_and(|row| row.author.id == viewer) =>
                {
                    response.posted_note_ids.push(note.note_id);
                }
                Ok(_) => return Err(account_changed()),
                Err(error @ HostingError::Host(_)) => {
                    response
                        .failures
                        .push(failure(note.note_id, &error.to_string()));
                }
                Err(error) => return Err(uncertain(&error)),
            }
        }
        if let Some(body) = &request.body {
            if !selected.is_empty() {
                current(host, request).await?;
            }
            let input = json!({"body": body});
            match host
                .api::<Published>("POST", &format!("{path}/notes"), Some(&input))
                .await
            {
                Ok(post) if post.author.id == viewer => response.summary_posted = true,
                Ok(_) => return Err(account_changed()),
                Err(error @ HostingError::Host(_)) => {
                    response.verdict_failure = Some(reason(&error.to_string()));
                }
                Err(error) => return Err(uncertain(&error)),
            }
        }
    }
    if response.summary_posted || !response.posted_note_ids.is_empty() {
        response.review_url = Some(merge_request.web_url);
    }
    if request.verdict != ReviewSubmitVerdict::Comment && response.verdict_failure.is_none() {
        if !selected.is_empty() || request.body.is_some() {
            current(host, request).await?;
        }
        match decide(host, request, &path, viewer).await {
            Ok(()) => {
                if request.verdict == ReviewSubmitVerdict::RequestChanges {
                    current(host, request).await?;
                    if !has_verdict(host, &path, viewer, request.verdict).await? {
                        return Err(HostingError::Host(
                            "GitLab couldn't confirm the request for changes.".into(),
                        ));
                    }
                }
                response.review_url = Some(request.request_url.clone());
            }
            Err(error @ HostingError::Host(_)) => {
                response.verdict_failure = Some(reason(&error.to_string()));
            }
            Err(error) => return Err(uncertain(&error)),
        }
    }
    Ok(response)
}

async fn decide(
    host: &GitHosting<'_>,
    request: &GitReviewSubmitRequest,
    path: &str,
    viewer: u64,
) -> Result<(), HostingError> {
    if request.verdict == ReviewSubmitVerdict::Approve {
        let input = json!({"sha": request.head_commit_id});
        let result: Approvals = host
            .api("POST", &format!("{path}/approve"), Some(&input))
            .await?;
        if !result.includes(viewer) {
            return Err(HostingError::Refused);
        }
        return Ok(());
    }
    // Unlike bulk_publish, the dedicated mutation cannot downgrade the decision to a comment.
    #[derive(Deserialize)]
    struct Data {
        result: Decision,
    }
    #[derive(Deserialize)]
    struct Decision {
        errors: Vec<String>,
    }
    let query = "mutation($input: MergeRequestRequestChangesInput!) {
        result: mergeRequestRequestChanges(input: $input) { errors }
    }";
    let input = json!({"input": {
        "projectPath": host.address().1, "iid": request.change_request_number.get().to_string(),
    }});
    let result: Data = graph(host, query, input).await?;
    if !result.result.errors.is_empty() {
        return Err(HostingError::Host(result.result.errors.join(" ")));
    }
    Ok(())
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

async fn current(
    host: &GitHosting<'_>,
    request: &GitReviewSubmitRequest,
) -> Result<(MergeRequest, u64), HostingError> {
    let (merge, viewer) = tokio::try_join!(
        read(host, request.change_request_number),
        host.api::<User>("GET", "user", None),
    )?;
    if handle(viewer.id) != request.review_context.viewer_id {
        return Err(account_changed());
    }
    if merge.state != "opened"
        || merge.web_url != request.request_url
        || merge.sha != request.head_commit_id
        || merge.context(viewer.id) != request.review_context
        || merge
            .diff_refs
            .as_ref()
            .is_some_and(|refs| refs.head_sha != merge.sha)
    {
        return Err(HostingError::Host(HEAD_CHANGED.into()));
    }
    Ok((merge, viewer.id))
}

async fn latest_note(host: &GitHosting<'_>, path: &str, needed: bool) -> Result<u64, HostingError> {
    if !needed {
        return Ok(0);
    }
    let endpoint = format!("{path}/notes?order_by=created_at&sort=desc&per_page=1");
    let notes: Vec<Note> = host.api("GET", &endpoint, None).await?;
    Ok(notes.first().map_or(0, |note| note.id))
}

impl Approvals {
    fn includes(&self, viewer: u64) -> bool {
        self.approved_by.iter().any(|entry| entry.user.id == viewer)
    }
}

async fn has_verdict(
    host: &GitHosting<'_>,
    path: &str,
    viewer: u64,
    verdict: ReviewSubmitVerdict,
) -> Result<bool, HostingError> {
    match verdict {
        ReviewSubmitVerdict::Comment => Ok(false),
        ReviewSubmitVerdict::Approve => {
            let endpoint = format!("{path}/approvals");
            let approvals: Approvals = host.api("GET", &endpoint, None).await?;
            Ok(approvals.includes(viewer))
        }
        ReviewSubmitVerdict::RequestChanges => Ok(read_with_one_retry(
            || reviewers(host, path),
            HostingError::is_retryable,
        )
        .await?
        .iter()
        .any(|row| row.user.id == viewer && row.state == "requested_changes")),
    }
}

/// Recovery never submits a new decision. A preexisting state or a different tip cannot prove
/// that GitLab accepted the previous submission.
pub(in super::super) async fn reconcile(
    host: &GitHosting<'_>,
    request: &GitReviewSubmitRequest,
    notes: &[ReviewNote],
    drafts: &[Selected],
    after_note: u64,
    prior_verdict: bool,
) -> Result<GitReviewSubmitResponse, HostingError> {
    let path = request_path(host, request.change_request_number);
    let (_, viewer) = current(host, request).await?;
    let mut response = GitReviewSubmitResponse::default();
    if request.verdict != ReviewSubmitVerdict::Comment {
        if prior_verdict || !has_verdict(host, &path, viewer, request.verdict).await? {
            return Err(HostingError::Host(
                "GitLab couldn't confirm the verdict. Check the merge request.".into(),
            ));
        }
        response.review_url = Some(request.request_url.clone());
    }
    if let Some(body) = &request.body {
        discussions::confirm_summary(host, &path, viewer, body, after_note).await?;
        response.summary_posted = true;
    }
    confirm_drafts(
        host,
        &path,
        drafts,
        notes,
        viewer,
        after_note,
        &mut response,
    )
    .await?;
    if response.summary_posted || !response.posted_note_ids.is_empty() {
        response.review_url = Some(request.request_url.clone());
    }
    Ok(response)
}

async fn confirm_drafts(
    host: &GitHosting<'_>,
    path: &str,
    selected: &[Selected],
    notes: &[ReviewNote],
    viewer: u64,
    after_note: u64,
    response: &mut GitReviewSubmitResponse,
) -> Result<(), HostingError> {
    if selected.is_empty() {
        return Ok(());
    }
    let drafts = format!("{path}/draft_notes");
    let remaining: HashMap<_, _> = if selected.iter().any(|(_, id)| id.is_some()) {
        pending_drafts(host, &drafts).await?
    } else {
        HashMap::new()
    };
    let mut unpublished = Vec::new();
    for &(note_id, draft) in selected {
        if let Some(draft) = draft.and_then(|id| remaining.get(&id)) {
            if !draft.matches(note_id, notes, viewer) {
                return Err(changed_draft());
            }
            unpublished.push((note_id, draft.id));
        } else {
            response.posted_note_ids.push(note_id);
        }
    }
    if !response.posted_note_ids.is_empty() {
        discussions::confirm_posts(
            host,
            path,
            viewer,
            notes,
            &response.posted_note_ids,
            after_note,
        )
        .await?;
    }
    for (note_id, draft) in unpublished {
        // A raced deletion cannot safely release the held note for another submission.
        host.api_empty("DELETE", &format!("{drafts}/{draft}"), None)
            .await?;
        response
            .failures
            .push(failure(note_id, "GitLab left this note unpublished."));
    }
    Ok(())
}

async fn pending_drafts(
    host: &GitHosting<'_>,
    path: &str,
) -> Result<HashMap<u64, Draft>, HostingError> {
    Ok(
        read_with_one_retry(|| host.api_pages::<Draft>(path), HostingError::is_retryable)
            .await?
            .into_iter()
            .map(|draft| (draft.id, draft))
            .collect(),
    )
}

impl Draft {
    fn matches(&self, id: ReviewNoteId, notes: &[ReviewNote], viewer: u64) -> bool {
        self.author_id == viewer
            && notes
                .iter()
                .any(|note| note.note_id == id && note.body.as_str() == self.note)
    }
}

fn changed_draft() -> HostingError {
    HostingError::Host("A pending draft changed. Check GitLab.".into())
}

fn account_changed() -> HostingError {
    HostingError::Host("Check the review with the GitLab account that submitted it.".into())
}

fn uncertain(error: &HostingError) -> HostingError {
    HostingError::Host(format!(
        "Couldn't confirm publication. Check the previous review. {error}"
    ))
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
