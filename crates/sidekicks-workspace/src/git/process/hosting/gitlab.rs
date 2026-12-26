//! GitLab merge requests. A job is scoped by the request's head pipeline, which can run
//! in a fork. Discussions and draft notes belong to the target project.

use std::collections::HashSet;

use serde::Deserialize;
use sidekicks_contracts::git::hosting::{
    ChangeRequestCheck, ChangeRequestCheckStatus, ChangeRequestDetail, ChangeRequestReview,
    ChangeRequestReviewDecision, GitCheckLogReadRequest, GitCheckLogReadResponse, ReviewContext,
    ReviewerVerdict,
};
use sidekicks_contracts::git::shared::{ChangeRequestNumber, HostHandle, HostingAddress};
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::wire::text::NonEmptyText;

use super::{DiffRefs, GitHosting, HostingError};

mod discussions;
mod position;
mod review;

pub(super) use discussions::{reply, resolve};
pub(super) use review::{reconcile, submit};

const HEAD_CHANGED: &str = "The merge request moved on. Reload the diff.";

#[derive(Deserialize)]
struct User {
    id: u64,
    username: NonEmptyText,
}

/// Merge request metadata shared by the diff and the review.
#[derive(Deserialize)]
pub(super) struct MergeRequest {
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
    approvals_left: Option<u64>,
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
    host.api("GET", &request_path(host, number), None).await
}

/// Reads every request on the branch, failing the read if any host facts are unavailable.
pub(super) async fn details(
    host: &GitHosting<'_>,
    branch: &str,
) -> Result<Vec<ChangeRequestDetail>, HostingError> {
    let summaries = host.summaries(branch).await?;
    if summaries.is_empty() {
        return Ok(Vec::new());
    }
    let viewer: User = host.api("GET", "user", None).await?;
    let mut requests = Vec::with_capacity(summaries.len());
    for summary in summaries {
        let path = request_path(host, summary.number);
        let request = read(host, summary.number).await?;
        let approvals_path = format!("{path}/approvals");
        let (reviewers, approvals, threads, jobs) = tokio::try_join!(
            reviewers(host, &path),
            host.api::<Approvals>("GET", &approvals_path, None),
            discussions::threads(host, &path, request.diff_refs.as_ref()),
            jobs(host, request.head_pipeline.as_ref()),
        )?;
        let mut detail = ChangeRequestDetail {
            review_context: request.context(viewer.id),
            number: summary.number,
            url: request.web_url,
            state: summary.state,
            is_draft: summary.is_draft,
            mergeable: summary.mergeable,
            review_decision: summary.review_decision,
            viewer_is_author: viewer.id == request.author.id,
            title: request.title,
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
        requests.push(detail);
    }
    Ok(requests)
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
            if self.approvals_left.is_some_and(|left| left > 0) {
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
