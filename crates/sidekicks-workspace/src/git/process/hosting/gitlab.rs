//! GitLab merge requests. A job is scoped by the request's head pipeline, which can run
//! in a fork. Discussions and draft notes belong to the target project.

use std::collections::HashSet;

use semver::Version;
use serde::Deserialize;
use sidekicks_contracts::git::hosting::{
    ChangeRequestCheck, ChangeRequestCheckStatus, ChangeRequestDetail, ChangeRequestMergeability,
    ChangeRequestReview, ChangeRequestReviewDecision, ChangeRequestState, ChangeRequestSummary,
    GitCheckLogReadRequest, GitCheckLogReadResponse, ReviewContext, ReviewerVerdict,
};
use sidekicks_contracts::git::shared::{ChangeRequestNumber, HostHandle, HostingAddress};
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::wire::text::NonEmptyText;

use super::{DiffRefs, GitHosting, HostingError};

mod discussions;
mod merge;
mod position;
mod review;

pub(super) use discussions::{previous_reply, reply, resolve};
pub(super) use merge::apply;
pub(super) use review::{reconcile, submit};

const HEAD_CHANGED: &str = "The merge request moved on. Reload the diff.";

#[derive(Deserialize)]
struct User {
    id: u64,
    username: NonEmptyText,
}

#[derive(Deserialize)]
pub(super) struct Status {
    draft: bool,
    #[serde(rename = "detailed_merge_status")]
    merge: Option<String>,
    has_conflicts: Option<bool>,
}

/// Merge request metadata shared by the diff and the review.
#[derive(Deserialize)]
pub(super) struct MergeRequest {
    #[serde(flatten)]
    status: Status,
    iid: ChangeRequestNumber,
    target_project_id: u64,
    id: u64,
    state: String,
    /// The branch carrying the change.
    pub(super) source_branch: NonEmptyText,
    /// The branch the change would merge into.
    pub(super) target_branch: NonEmptyText,
    author: User,
    title: NonEmptyText,
    description: Option<String>,
    /// The request address returned with the head and base.
    pub(super) web_url: HostingAddress,
    sha: GitObjectId,
    /// GitLab fills these in when its diff is ready.
    pub(super) diff_refs: Option<DiffRefs>,
    head_pipeline: Option<Pipeline>,
}

#[derive(Deserialize)]
struct Reviewer {
    user: User,
    state: String,
}

#[derive(Deserialize)]
struct Approval {
    user: User,
}

#[derive(Deserialize)]
struct Approvals {
    approved: bool,
    approved_by: Vec<Approval>,
    #[serde(rename = "approvals_left")]
    remaining: Option<u64>,
}

#[derive(Deserialize)]
struct Pipeline {
    id: u64,
    project_id: u64,
}

#[derive(Deserialize)]
struct Job {
    id: u64,
    name: NonEmptyText,
    status: String,
    web_url: Option<HostingAddress>,
}

/// Loads the selected merge request, reporting a missing or unreadable request as an error.
pub(super) async fn read(
    host: &GitHosting<'_>,
    number: ChangeRequestNumber,
) -> Result<MergeRequest, HostingError> {
    let mut request: MergeRequest = host.api("GET", &request_path(host, number), None).await?;
    if request.iid != number {
        return Err(HostingError::Refused);
    }
    request.web_url = host.canonical_url(number, &request.web_url)?;
    Ok(request)
}

/// Returns the signed-in account's stable numeric ID.
pub(super) async fn viewer(host: &GitHosting<'_>) -> Result<HostHandle, HostingError> {
    let user: User = host.api("GET", "user", None).await?;
    Ok(handle(user.id))
}

/// Use the live branch SHA, even when GitLab has not rebuilt the diff yet.
pub(super) async fn reviewed_head(
    host: &GitHosting<'_>,
    number: ChangeRequestNumber,
) -> Result<(GitObjectId, ReviewContext), HostingError> {
    let viewer: User = host.api("GET", "user", None).await?;
    let request = read(host, number).await?;
    let context = request.context(viewer.id);
    Ok((request.sha, context))
}

async fn version(host: &GitHosting<'_>) -> Result<Version, HostingError> {
    #[derive(Deserialize)]
    struct Server {
        version: String,
    }
    let server: Server = host.api("GET", "version", None).await?;
    let release = server
        .version
        .strip_suffix("-ee")
        .or_else(|| server.version.strip_suffix("-ce"))
        .unwrap_or(&server.version);
    Version::parse(release).map_err(|error| HostingError::Host(error.to_string()))
}

/// Reads branch matches through the same request reader as explicit links.
pub(super) async fn details(
    host: &GitHosting<'_>,
    branch: &str,
) -> Result<Vec<ChangeRequestDetail>, HostingError> {
    let summaries = host.summaries(branch).await?;
    if summaries.is_empty() {
        return Ok(Vec::new());
    }
    let viewer: User = host.api("GET", "user", None).await?;
    // Each read reuses the same space in the boxed loop for its parallel requests.
    Box::pin(async {
        let mut requests = Vec::with_capacity(summaries.len());
        for summary in summaries {
            let current = std::pin::pin!(read_detail(host, summary.number, &viewer)).await?;
            if current.head_branch.as_str() == branch {
                requests.push(current);
            }
        }
        Ok(requests)
    })
    .await
}

/// Reads one request without assuming its head belongs to the checked-out project.
pub(super) async fn detail(
    host: &GitHosting<'_>,
    number: ChangeRequestNumber,
) -> Result<ChangeRequestDetail, HostingError> {
    let viewer: User = host.api("GET", "user", None).await?;
    Box::pin(read_detail(host, number, &viewer)).await
}

async fn read_detail(
    host: &GitHosting<'_>,
    number: ChangeRequestNumber,
    viewer: &User,
) -> Result<ChangeRequestDetail, HostingError> {
    let path = request_path(host, number);
    let request = read(host, number).await?;
    let approvals_path = format!("{path}/approvals");
    let (reviewers, approvals, (threads, comments), jobs, source) = tokio::try_join!(
        reviewers(host, &path),
        host.api::<Approvals>("GET", &approvals_path, None),
        discussions::read_all(host, &path, request.diff_refs.as_ref(), viewer.id),
        jobs(host, request.head_pipeline.as_ref()),
        merge::options(host, &request, viewer),
    )?;
    let (head_repository, merge) = source;
    let summary = request
        .status
        .summary(number, request.web_url.clone(), &request.state)?;
    let mut detail = ChangeRequestDetail {
        review_context: request.context(viewer.id),
        number,
        url: request.web_url,
        state: summary.state,
        is_draft: summary.is_draft,
        mergeable: summary.mergeable,
        review_decision: summary.review_decision,
        viewer_is_author: viewer.id == request.author.id,
        viewer_login: viewer.username.clone(),
        comments,
        merge,
        title: request.title,
        head_repository,
        head_branch: request.source_branch,
        author: request.author.username,
        description: request.description.and_then(NonEmptyText::new),
        reviews: Vec::new(),
        requested_reviewers: Vec::new(),
        threads,
        checks: jobs.into_iter().map(Job::into_check).collect(),
        head_commit_id: request.sha,
    };
    approvals.apply(&mut detail, reviewers);
    Ok(detail)
}

impl Status {
    pub(super) fn summary(
        &self,
        number: ChangeRequestNumber,
        url: HostingAddress,
        state: &str,
    ) -> Result<ChangeRequestSummary, HostingError> {
        let status = self.merge.as_deref();
        Ok(ChangeRequestSummary {
            number,
            url: Some(url),
            state: match state {
                // The host locks an open merge request temporarily while merging.
                "opened" | "locked" => ChangeRequestState::Open,
                "merged" => ChangeRequestState::Merged,
                "closed" => ChangeRequestState::Closed,
                _ => return Err(HostingError::Refused),
            },
            is_draft: self.draft,
            mergeable: match status {
                _ if self.has_conflicts == Some(true) => {
                    Some(ChangeRequestMergeability::Conflicting)
                }
                Some("mergeable") => Some(ChangeRequestMergeability::Mergeable),
                Some("conflict") => Some(ChangeRequestMergeability::Conflicting),
                _ => None,
            },
            review_decision: match status {
                Some("requested_changes") => Some(ChangeRequestReviewDecision::ChangesRequested),
                Some("not_approved") => Some(ChangeRequestReviewDecision::ReviewRequired),
                _ => None,
            },
        })
    }
}

/// Reads only a job on the current head pipeline. A stale or unrelated job cannot supply a log.
pub(super) async fn check_log(
    host: &GitHosting<'_>,
    request: &GitCheckLogReadRequest,
) -> Result<GitCheckLogReadResponse, HostingError> {
    let merge_request = read(host, request.change_request_number).await?;
    let pipeline = merge_request.head_pipeline.ok_or(HostingError::Refused)?;
    let job = jobs(host, Some(&pipeline))
        .await?
        .into_iter()
        .find(|job| job.id.to_string() == request.check_id.as_str())
        .ok_or(HostingError::Refused)?;
    host.log_tail(
        &format!("projects/{}/jobs/{}/trace", pipeline.project_id, job.id),
        job.web_url,
    )
    .await
}

fn request_path(host: &GitHosting<'_>, number: ChangeRequestNumber) -> String {
    host.project_path(&format!("merge_requests/{}", number.get()))
}

fn handle(id: u64) -> HostHandle {
    HostHandle::new(id.to_string()).expect("decimal ids are nonempty")
}

async fn reviewers(host: &GitHosting<'_>, path: &str) -> Result<Vec<Reviewer>, HostingError> {
    host.api_pages(&format!("{path}/reviewers")).await
}

impl MergeRequest {
    fn context(&self, viewer: u64) -> ReviewContext {
        ReviewContext {
            request_id: handle(self.id),
            viewer_id: handle(viewer),
            base_branch: self.target_branch.clone(),
            base_commit_id: self.diff_refs.as_ref().map(|refs| refs.base_sha.clone()),
        }
    }
}

impl Approvals {
    fn apply(self, detail: &mut ChangeRequestDetail, reviewers: Vec<Reviewer>) {
        // With no approval rules GitLab can report approved even when nobody has approved.
        if detail.review_decision != Some(ChangeRequestReviewDecision::ChangesRequested) {
            if self.remaining.is_some_and(|left| left > 0) {
                detail.review_decision = Some(ChangeRequestReviewDecision::ReviewRequired);
            } else if self.approved && !self.approved_by.is_empty() {
                detail.review_decision = Some(ChangeRequestReviewDecision::Approved);
            }
        }
        let mut assigned = HashSet::new();
        for reviewer in reviewers {
            assigned.insert(reviewer.user.id);
            let verdict = match reviewer.state.as_str() {
                "requested_changes" => {
                    detail.review_decision = Some(ChangeRequestReviewDecision::ChangesRequested);
                    ReviewerVerdict::ChangesRequested
                }
                "approved" => ReviewerVerdict::Approved,
                "reviewed" => ReviewerVerdict::Commented,
                _ => {
                    detail.requested_reviewers.push(reviewer.user.username);
                    continue;
                }
            };
            detail.reviews.push(ChangeRequestReview {
                reviewer: reviewer.user.username,
                verdict,
            });
        }
        // An approver need not be assigned. Assigned reviewers have a current state above.
        for approval in self.approved_by {
            if !assigned.contains(&approval.user.id) {
                detail.reviews.push(ChangeRequestReview {
                    reviewer: approval.user.username,
                    verdict: ReviewerVerdict::Approved,
                });
            }
        }
    }
}

async fn jobs(
    host: &GitHosting<'_>,
    pipeline: Option<&Pipeline>,
) -> Result<Vec<Job>, HostingError> {
    let Some(pipeline) = pipeline else {
        return Ok(Vec::new());
    };
    host.api_pages(&format!(
        "projects/{}/pipelines/{}/jobs",
        pipeline.project_id, pipeline.id
    ))
    .await
}

impl Job {
    fn into_check(self) -> ChangeRequestCheck {
        ChangeRequestCheck {
            check_id: handle(self.id),
            name: self.name,
            status: match self.status.as_str() {
                "success" | "skipped" => ChangeRequestCheckStatus::Success,
                "failed" | "canceled" => ChangeRequestCheckStatus::Failure,
                _ => ChangeRequestCheckStatus::Pending,
            },
            run_url: self.web_url,
        }
    }
}
