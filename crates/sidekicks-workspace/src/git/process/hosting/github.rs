//! GitHub's pull request data. A request list and each nested connection advance independently,
//! so a long conversation cannot hide a later reviewer, thread or check.

use std::collections::HashSet;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::hosting::{
    ChangeRequestDetail, ChangeRequestMergeability, ChangeRequestReview,
    ChangeRequestReviewDecision, ChangeRequestState, ChangeRequestSummary, DiffSide, ReviewContext,
    ReviewThread, ReviewThreadComment, ReviewThreadState, ReviewerVerdict,
};
use sidekicks_contracts::git::shared::{ChangeRequestNumber, HostHandle, HostingAddress};
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::NonEmptyText;

use super::api::graph;
use super::requests::Reviewer as Candidate;
use super::{GitHosting, HostingError};

mod checks;
mod merge;
mod review;

pub(super) use checks::check_log;
pub(super) use merge::apply;
pub(super) use review::{previous_reply, reconcile, reply, resolve, reviewed_head, submit};

const SUMMARY: &str = "id number url state isCrossRepository isDraft mergeable reviewDecision";
const COMMENTS: &str = "id author { login __typename } viewerDidAuthor body createdAt";
const THREADS: &str = "id path line diffSide isResolved isOutdated";
const REVIEWS: &str = "author { login } state";
const PAGE: &str = "pageInfo { hasNextPage endCursor }";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connection<T> {
    nodes: Vec<T>,
    page_info: PageInfo,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequest {
    id: HostHandle,
    number: ChangeRequestNumber,
    url: HostingAddress,
    state: String,
    is_cross_repository: bool,
    is_draft: bool,
    mergeable: String,
    review_decision: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Detail {
    #[serde(flatten)]
    request: PullRequest,
    #[serde(flatten)]
    merge: merge::Permissions,
    comments: Connection<Comment>,
    reviews: Connection<SummaryComment>,
    author: Option<Author>,
    viewer_did_author: bool,
    title: NonEmptyText,
    head_ref_name: NonEmptyText,
    head_repository: Option<Source>,
    body: String,
    head_ref_oid: GitObjectId,
    base_ref_name: NonEmptyText,
    base_ref_oid: GitObjectId,
    latest_reviews: Connection<Review>,
    review_requests: Connection<Asked>,
    review_threads: Connection<Thread>,
    status_check_rollup: Option<checks::Rollup>,
}

#[derive(Deserialize)]
struct Source {
    #[serde(rename = "nameWithOwner")]
    path: String,
}

#[derive(Deserialize)]
struct Viewer {
    id: HostHandle,
    login: NonEmptyText,
}

#[derive(Deserialize)]
struct Id {
    id: HostHandle,
}

#[derive(Deserialize)]
struct Author {
    login: NonEmptyText,
    #[serde(rename = "__typename")]
    kind: Option<String>,
}

#[derive(Deserialize)]
struct Review {
    author: Option<Author>,
    state: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Asked {
    requested_reviewer: Option<Reviewer>,
}

#[derive(Deserialize)]
struct Reviewer {
    #[serde(alias = "slug")]
    login: Option<NonEmptyText>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thread {
    id: HostHandle,
    path: FilesystemPath,
    line: Option<SafeInt<1>>,
    diff_side: String,
    is_resolved: bool,
    is_outdated: bool,
    comments: Connection<Comment>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comment {
    id: HostHandle,
    viewer_did_author: bool,
    author: Option<Author>,
    body: String,
    created_at: WireInstant,
}

#[derive(Deserialize)]
struct SummaryComment {
    #[serde(flatten)]
    comment: Comment,
    state: String,
}

/// The same account identifier returned in review context.
pub(super) async fn viewer(host: &GitHosting<'_>) -> Result<HostHandle, HostingError> {
    #[derive(Deserialize)]
    struct Data {
        viewer: Id,
    }
    let data: Data = graph(host, "query { viewer { id } }", json!({})).await?;
    Ok(data.viewer.id)
}

/// Lists user and team logins in the form accepted by the reviewer's command-line flag.
pub(super) async fn reviewers(host: &GitHosting<'_>) -> Result<Vec<Candidate>, HostingError> {
    #[derive(Deserialize)]
    struct Data {
        repository: Repository,
        viewer: Author,
    }
    #[derive(Deserialize)]
    struct Repository {
        id: HostHandle,
        owner: Owner,
        users: Connection<Candidate>,
    }
    #[derive(Deserialize)]
    struct Owner {
        id: HostHandle,
        teams: Option<Connection<Team>>,
    }
    #[derive(Deserialize)]
    struct Team {
        slug: String,
        name: String,
    }

    let (owner, name) = project(host)?;
    let query = format!(
        "query($owner:String!, $name:String!) {{
        viewer {{ login }}
        repository(owner:$owner, name:$name) {{
            id
            users:assignableUsers(first:100) {{ nodes {{ login name }} {PAGE} }}
            owner {{ ... on Node {{ id }} ... on Organization {{
                teams(first:100) {{ nodes {{ slug name }} {PAGE} }}
            }} }}
        }}
    }}"
    );
    let data: Data = graph(host, &query, json!({"owner":owner, "name":name})).await?;
    let repository = data.repository;
    let mut rows = repository
        .users
        .all(
            host,
            &repository.id,
            "Repository",
            "assignableUsers",
            "login name",
        )
        .await?;
    rows.retain(|row| row.login != data.viewer.login);
    if let Some(teams) = repository.owner.teams {
        for team in teams
            .all(
                host,
                &repository.owner.id,
                "Organization",
                "teams",
                "slug name",
            )
            .await?
        {
            rows.push(Candidate {
                login: NonEmptyText::new(format!("{owner}/{}", team.slug))
                    .expect("a qualified team login"),
                name: Some(team.name),
            });
        }
    }
    Ok(rows)
}

/// Lists pull requests in the host's branch, with each one's current decision.
pub(super) async fn summaries(
    host: &GitHosting<'_>,
    branch: &str,
) -> Result<Vec<ChangeRequestSummary>, HostingError> {
    list(host, branch)
        .await?
        .into_iter()
        .map(|request| request.summary(host))
        .collect()
}

/// Expands each pull request into a complete review.
pub(super) async fn details(
    host: &GitHosting<'_>,
    branch: &str,
) -> Result<Vec<ChangeRequestDetail>, HostingError> {
    let mut requests = Vec::new();
    for request in list(host, branch).await? {
        let current = detail(host, request.number).await?;
        if current.review_context.request_id == request.id && current.head_branch.as_str() == branch
        {
            requests.push(current);
        }
    }
    Ok(requests)
}

async fn list(host: &GitHosting<'_>, branch: &str) -> Result<Vec<PullRequest>, HostingError> {
    #[derive(Deserialize)]
    struct Repository {
        requests: Connection<PullRequest>,
    }
    #[derive(Deserialize)]
    struct ResultData {
        repository: Repository,
    }
    let (owner, name) = project(host)?;
    let query = "query($owner:String!, $name:String!, $head:String!, $cursor:String) {
        repository(owner:$owner, name:$name) {
            requests:pullRequests(first:100, headRefName:$head, after:$cursor) {
                nodes { SUMMARY }
                pageInfo { hasNextPage endCursor }
            }
        }
    }";
    let query = query.replace("SUMMARY", SUMMARY);
    let mut seen = HashSet::new();
    let mut cursor = None::<String>;
    let mut requests = Vec::new();
    loop {
        let result: ResultData = graph(
            host,
            &query,
            json!({
                "owner":owner, "name":name, "head":branch, "cursor":cursor
            }),
        )
        .await?;
        let page = result.repository.requests;
        // A same-named branch in someone else's fork is a different branch.
        requests.extend(
            page.nodes
                .into_iter()
                .filter(|row| !row.is_cross_repository),
        );
        cursor = page.page_info.next(&mut seen)?;
        if cursor.is_none() {
            return Ok(requests);
        }
    }
}

impl PullRequest {
    fn summary(&self, host: &GitHosting<'_>) -> Result<ChangeRequestSummary, HostingError> {
        Ok(ChangeRequestSummary {
            number: self.number,
            url: Some(host.canonical_url(self.number, &self.url)?),
            state: match self.state.as_str() {
                "OPEN" => ChangeRequestState::Open,
                "MERGED" => ChangeRequestState::Merged,
                "CLOSED" => ChangeRequestState::Closed,
                _ => return Err(HostingError::Refused),
            },
            is_draft: self.is_draft,
            mergeable: match self.mergeable.as_str() {
                "MERGEABLE" => Some(ChangeRequestMergeability::Mergeable),
                "CONFLICTING" => Some(ChangeRequestMergeability::Conflicting),
                _ => None,
            },
            review_decision: match self.review_decision.as_deref() {
                Some("APPROVED") => Some(ChangeRequestReviewDecision::Approved),
                Some("CHANGES_REQUESTED") => Some(ChangeRequestReviewDecision::ChangesRequested),
                Some("REVIEW_REQUIRED") => Some(ChangeRequestReviewDecision::ReviewRequired),
                _ => None,
            },
        })
    }
}
/// Reads the current request and merge policy in one operation, including fork heads.
pub(super) async fn detail(
    host: &GitHosting<'_>,
    number: ChangeRequestNumber,
) -> Result<ChangeRequestDetail, HostingError> {
    #[derive(Deserialize)]
    struct ResultData {
        repository: Repository,
        viewer: Viewer,
    }
    #[derive(Deserialize)]
    struct Repository {
        pull: Detail,
    }
    let (owner, name) = project(host)?;
    let thread_fields = format!("{THREADS} comments(first:20) {{ nodes {{ {COMMENTS} }} {PAGE} }}");
    let review_fields = format!("{COMMENTS} state");
    // GitHub Enterprise Server does not include EnterpriseTeam in RequestedReviewer.
    let enterprise = if host.address().0.eq_ignore_ascii_case("github.com") {
        "... on EnterpriseTeam { slug }"
    } else {
        ""
    };
    let requests = format!(
        "requestedReviewer {{
        ... on User {{ login }} ... on Bot {{ login }} ... on Mannequin {{ login }}
        ... on Team {{ slug }} {enterprise}
    }}"
    );
    let query = format!(
        "query($owner:String!, $name:String!, $number:Int!) {{
        viewer {{ id login }}
        repository(owner:$owner, name:$name) {{ pull:pullRequest(number:$number) {{
            {SUMMARY}
            {policy}
            author {{ login }} viewerDidAuthor title body
            headRefName headRefOid baseRefName baseRefOid headRepository {{ nameWithOwner }}
            comments(first:100) {{ nodes {{ {COMMENTS} }} {PAGE} }}
            reviews(first:100) {{ nodes {{ {review_fields} }} {PAGE} }}
            latestReviews(first:100) {{ nodes {{ {REVIEWS} }} {PAGE} }}
            reviewRequests(first:100) {{ nodes {{ {requests} }} {PAGE} }}
            reviewThreads(first:50) {{ nodes {{ {thread_fields} }} {PAGE} }}
            statusCheckRollup {{ {rollup} }}
        }} }}
    }}",
        policy = merge::FIELDS,
        rollup = checks::rollup(),
    );
    let data: ResultData = graph(
        host,
        &query,
        json!({"owner":owner, "name":name, "number":number}),
    )
    .await?;
    let viewer = data.viewer;
    let node = data.repository.pull;
    if node.request.number != number {
        return Err(HostingError::Refused);
    }
    let summary = node.request.summary(host)?;
    let request_id = &node.request.id;
    let mut comments: Vec<_> = node
        .comments
        .all(host, request_id, "PullRequest", "comments", COMMENTS)
        .await?
        .into_iter()
        .map(Comment::into_wire)
        .collect();
    for review in node
        .reviews
        .all(host, request_id, "PullRequest", "reviews", &review_fields)
        .await?
    {
        if review.state != "PENDING" && !review.comment.body.trim().is_empty() {
            comments.push(review.comment.into_wire());
        }
    }
    comments.sort_by(|left, right| left.created_at.as_str().cmp(right.created_at.as_str()));
    let reviews = node
        .latest_reviews
        .all(host, request_id, "PullRequest", "latestReviews", REVIEWS)
        .await?
        .into_iter()
        .filter_map(Review::verdict)
        .collect();
    let requested_reviewers = node
        .review_requests
        .all(host, request_id, "PullRequest", "reviewRequests", &requests)
        .await?
        .into_iter()
        .filter_map(|row| row.requested_reviewer.and_then(|item| item.login))
        .collect();
    let mut threads = Vec::new();
    for thread in node
        .review_threads
        .all(
            host,
            request_id,
            "PullRequest",
            "reviewThreads",
            &thread_fields,
        )
        .await?
    {
        if let Some(thread) = thread.read(host).await? {
            threads.push(thread);
        }
    }
    let checks = checks::read(host, node.status_check_rollup)
        .await?
        .into_iter()
        .map(checks::Check::into_wire)
        .collect();
    let review_context = ReviewContext {
        request_id: request_id.clone(),
        viewer_id: viewer.id,
        base_branch: node.base_ref_name,
        base_commit_id: Some(node.base_ref_oid),
    };
    let merge = node.merge.options(&node.request);
    Ok(ChangeRequestDetail {
        number: summary.number,
        url: summary.url.ok_or(HostingError::Refused)?,
        state: summary.state,
        is_draft: summary.is_draft,
        mergeable: summary.mergeable,
        review_decision: summary.review_decision,
        title: node.title,
        head_repository: node
            .head_repository
            .and_then(|source| host.head_repository(&source.path)),
        head_branch: node.head_ref_name,
        author: author_name(node.author),
        viewer_is_author: node.viewer_did_author,
        viewer_login: viewer.login,
        merge,
        comments,
        review_context,
        description: NonEmptyText::new(node.body),
        head_commit_id: node.head_ref_oid,
        reviews,
        requested_reviewers,
        threads,
        checks,
    })
}

impl Comment {
    fn into_wire(self) -> ReviewThreadComment {
        ReviewThreadComment {
            comment_id: self.id,
            can_wake: !self.viewer_did_author
                && self.author.as_ref().is_some_and(|author| {
                    author.kind.as_deref() == Some("User")
                        && !author.login.as_str().eq_ignore_ascii_case("ghost")
                }),
            author: author_name(self.author),
            body: self.body,
            created_at: self.created_at,
        }
    }
}

impl Review {
    fn verdict(self) -> Option<ChangeRequestReview> {
        let verdict = match self.state.as_str() {
            "APPROVED" => ReviewerVerdict::Approved,
            "CHANGES_REQUESTED" => ReviewerVerdict::ChangesRequested,
            "COMMENTED" => ReviewerVerdict::Commented,
            _ => return None,
        };
        Some(ChangeRequestReview {
            reviewer: author_name(self.author),
            verdict,
        })
    }
}

impl Thread {
    async fn read(self, host: &GitHosting<'_>) -> Result<Option<ReviewThread>, HostingError> {
        let comments = self
            .comments
            .all(
                host,
                &self.id,
                "PullRequestReviewThread",
                "comments",
                COMMENTS,
            )
            .await?
            .into_iter()
            .map(Comment::into_wire)
            .collect::<Vec<_>>();
        // GitHub can leave a thread with all its comments deleted.
        if comments.is_empty() {
            return Ok(None);
        }
        Ok(Some(ReviewThread {
            thread_id: self.id,
            path: Some(self.path),
            line: self.line,
            side: match self.diff_side.as_str() {
                "LEFT" => Some(DiffSide::Old),
                "RIGHT" => Some(DiffSide::New),
                _ => None,
            },
            state: if self.is_resolved {
                ReviewThreadState::Resolved
            } else if self.is_outdated {
                ReviewThreadState::Outdated
            } else {
                ReviewThreadState::Open
            },
            comments: BoundedVec::new(comments).expect("a nonempty list"),
        }))
    }
}

impl PageInfo {
    fn next(self, seen: &mut HashSet<String>) -> Result<Option<String>, HostingError> {
        if self.has_next_page {
            return self
                .end_cursor
                .filter(|cursor| !cursor.is_empty() && seen.insert(cursor.clone()))
                .map(Some)
                .ok_or(HostingError::Refused);
        }
        Ok(None)
    }
}

impl<T: DeserializeOwned> Connection<T> {
    async fn all(
        self,
        host: &GitHosting<'_>,
        id: &HostHandle,
        owner: &str,
        field: &str,
        selection: &str,
    ) -> Result<Vec<T>, HostingError> {
        #[derive(Deserialize)]
        struct Data<T> {
            node: Collection<T>,
        }
        #[derive(Deserialize)]
        struct Collection<T> {
            collection: Connection<T>,
        }
        let mut rows = self.nodes;
        let mut page = self.page_info;
        let mut seen = HashSet::new();
        while let Some(cursor) = page.next(&mut seen)? {
            let query = format!(
                "query($id:ID!, $cursor:String!) {{
                node(id:$id) {{ ... on {owner} {{
                    collection:{field}(first:100, after:$cursor) {{
                        nodes {{ {selection} }} {PAGE}
                    }}
                }} }}
            }}"
            );
            let data: Data<T> = graph(host, &query, json!({"id":id, "cursor":cursor})).await?;
            rows.extend(data.node.collection.nodes);
            page = data.node.collection.page_info;
        }
        Ok(rows)
    }
}

fn author_name(author: Option<Author>) -> NonEmptyText {
    author.map_or_else(
        || NonEmptyText::new("Deleted account".to_owned()).expect("nonempty label"),
        |user| user.login,
    )
}

fn project<'a>(host: &'a GitHosting<'_>) -> Result<(&'a str, &'a str), HostingError> {
    host.address()
        .1
        .split_once('/')
        .ok_or(HostingError::NotAvailable)
}
