//! Stage comments on a new pending review owned by this submission. A rejected comment stays
//! held. A retry checks the same review before publishing anything else.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Value, json};
use sidekicks_contracts::git::hosting::{
    GitReviewSubmitRequest, GitReviewSubmitResponse, GitReviewThreadReplyRequest,
    GitReviewThreadReplyResponse, GitReviewThreadResolveRequest, ReviewContext, ReviewNoteFailure,
    ReviewSubmitVerdict,
};
use sidekicks_contracts::git::shared::{ChangeRequestNumber, HostHandle, HostingAddress};
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::review_note::{
    ReviewNote, ReviewNoteComparison, ReviewNoteId, ReviewNoteSide,
};
use sidekicks_contracts::wire::text::NonEmptyText;

use super::super::{HostReview, ReviewJournal};
use super::{Connection, GitHosting, HostingError, Id, graph, project};

#[derive(Deserialize)]
struct Mutation<T> {
    result: T,
}

#[derive(Deserialize)]
struct Pending {
    review: AuthoredNode,
}

#[derive(Deserialize)]
struct AuthoredNode {
    id: HostHandle,
    author: Option<Id>,
}

impl AuthoredNode {
    fn verified_id(self, viewer: &HostHandle) -> Result<HostHandle, HostingError> {
        if self.author.is_none_or(|author| author.id != *viewer) {
            return Err(account_changed());
        }
        Ok(self.id)
    }
}

#[derive(Deserialize)]
struct Submitted {
    review: Review,
}

async fn read_pull(
    host: &GitHosting<'_>,
    number: ChangeRequestNumber,
) -> Result<(HostHandle, ReviewedPull), HostingError> {
    #[derive(Deserialize)]
    struct Data {
        repository: Repository,
        viewer: Id,
    }
    #[derive(Deserialize)]
    struct Repository {
        pull: ReviewedPull,
    }
    let (owner, name) = project(host)?;
    let query = "query($owner:String!, $name:String!, $number:Int!) {
        viewer { id }
        repository(owner:$owner, name:$name) {
            pull:pullRequest(number:$number) {
                id state url head:headRefOid base:baseRefOid target:baseRefName
            }
        }
    }";
    let data: Data = graph(
        host,
        query,
        json!({
            "owner":owner, "name":name, "number":number
        }),
    )
    .await?;
    Ok((data.viewer.id, data.repository.pull))
}

/// Read the same request and viewer as review publication, without loading discussions.
pub(in super::super) async fn reviewed_head(
    host: &GitHosting<'_>,
    number: ChangeRequestNumber,
) -> Result<(GitObjectId, ReviewContext), HostingError> {
    let (viewer_id, pull) = read_pull(host, number).await?;
    host.canonical_url(number, &pull.url)?;
    Ok((
        pull.head,
        ReviewContext {
            request_id: pull.id,
            viewer_id,
            base_branch: pull.target,
            base_commit_id: Some(pull.base),
        },
    ))
}

/// Stages a review pinned to the head the person saw, then submits its accepted threads.
pub(in super::super) async fn submit(
    host: &GitHosting<'_>,
    request: &GitReviewSubmitRequest,
    notes: &[ReviewNote],
    journal: &impl ReviewJournal,
) -> Result<GitReviewSubmitResponse, HostingError> {
    let (viewer, pull) = read_pull(host, request.change_request_number).await?;
    if viewer != request.review_context.viewer_id {
        return Err(account_changed());
    }
    if !pull.matches(request) {
        return Err(HostingError::Host("Pull request moved on — reload".into()));
    }
    if notes.is_empty() && request.body.is_none() && request.verdict == ReviewSubmitVerdict::Comment
    {
        return Err(HostingError::Host("There are no comments to post.".into()));
    }
    let create = "mutation($input:AddPullRequestReviewInput!) {
        result:addPullRequestReview(input:$input) {
            review:pullRequestReview { id author { ... on Node { id } } }
        }
    }";
    let pending: Mutation<Pending> = graph(
        host,
        create,
        json!({
            "input":{"pullRequestId":pull.id, "commitOID":pull.head}
        }),
    )
    .await?;
    let id = pending.result.review.verified_id(&viewer)?;
    if !notes.is_empty() {
        journal
            .remember(&HostReview::Preparing {
                kind: host.kind(),
                notes: notes.iter().map(|note| note.note_id).collect(),
            })
            .await?;
    }
    let (drafts, failures) = stage(host, notes, &id, &pull.head, &viewer).await?;
    let mut response = GitReviewSubmitResponse {
        summary_posted: false,
        review_url: None,
        posted_note_ids: Vec::new(),
        failures,
        verdict_failure: None,
    };
    journal
        .remember(&HostReview::Github {
            review: id.clone(),
            comments: drafts.clone(),
        })
        .await?;
    let review = inspect(host, request, &id, &drafts, notes).await?;
    if review.state != "PENDING" {
        return Err(HostingError::Refused);
    }
    if !review.pull.matches(request) {
        discard(host, &id, &viewer).await?;
        response.verdict_failure = NonEmptyText::new("Pull request moved on — reload".into());
        return Ok(response);
    }
    if drafts.is_empty()
        && request.body.is_none()
        && request.verdict == ReviewSubmitVerdict::Comment
    {
        discard(host, &id, &viewer).await?;
        return Ok(response);
    }
    host.require_viewer(&viewer).await?;
    let submitted = match publish(host, request, &id).await {
        Ok(review) => review,
        Err(error) => {
            let review = inspect(host, request, &id, &drafts, notes).await?;
            if review.state == "PENDING" {
                discard(host, &id, &viewer).await?;
                response.verdict_failure =
                    Some(NonEmptyText::new(error.to_string()).ok_or(HostingError::Refused)?);
                return Ok(response);
            }
            review
        }
    };
    submitted.confirm(request, &id, &drafts, &mut response)?;
    Ok(response)
}

type Drafts = Vec<(ReviewNoteId, HostHandle)>;

async fn stage(
    host: &GitHosting<'_>,
    notes: &[ReviewNote],
    id: &HostHandle,
    head: &GitObjectId,
    viewer: &HostHandle,
) -> Result<(Drafts, Vec<ReviewNoteFailure>), HostingError> {
    #[derive(Deserialize)]
    struct Added {
        thread: Thread,
    }
    #[derive(Deserialize)]
    struct Thread {
        comments: Comments,
    }
    #[derive(Deserialize)]
    struct Comments {
        nodes: [AuthoredNode; 1],
    }

    let mut drafts = Vec::new();
    let mut failures = Vec::new();
    let add = "mutation($input:AddPullRequestReviewThreadInput!) {
        result:addPullRequestReviewThread(input:$input) {
            thread { comments(first:1) { nodes { id author { ... on Node { id } } } } }
        }
    }";
    for note in notes {
        if !matches!(&note.comparison, ReviewNoteComparison::Committed(comparison)
            if &comparison.head_commit_id == head)
        {
            failures.push(ReviewNoteFailure {
                note_id: note.note_id,
                reason: NonEmptyText::new(
                    "The reviewed commit does not match the current head.".into(),
                )
                .expect("nonempty explanation"),
            });
            continue;
        }
        let input = thread_input(note, id);
        host.require_viewer(viewer).await?;
        match graph::<Mutation<Added>>(host, add, json!({"input":input})).await {
            Ok(data) => {
                let [comment] = data.result.thread.comments.nodes;
                drafts.push((note.note_id, comment.verified_id(viewer)?));
            }
            Err(HostingError::Host(reason)) => {
                failures.push(ReviewNoteFailure {
                    note_id: note.note_id,
                    reason: NonEmptyText::new(reason).ok_or(HostingError::Refused)?,
                });
            }
            Err(error) => return Err(error),
        }
    }
    Ok((drafts, failures))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Review {
    id: HostHandle,
    state: String,
    body: String,
    commit: Option<Commit>,
    viewer_did_author: bool,
    author: Option<Id>,
    url: HostingAddress,
    pull: ReviewedPull,
}

#[derive(Deserialize)]
struct Commit {
    oid: GitObjectId,
}

#[derive(Deserialize)]
struct ReviewedPull {
    id: HostHandle,
    state: String,
    head: GitObjectId,
    base: GitObjectId,
    target: NonEmptyText,
    url: HostingAddress,
}

impl ReviewedPull {
    fn matches(&self, request: &GitReviewSubmitRequest) -> bool {
        self.id == request.review_context.request_id
            && request.targets(&self.url)
            && self.head == request.head_commit_id
            && self.target == request.review_context.base_branch
            && Some(&self.base) == request.review_context.base_commit_id.as_ref()
            && self.state == "OPEN"
    }
}

impl Review {
    fn check_identity(
        &self,
        request: &GitReviewSubmitRequest,
        id: &HostHandle,
    ) -> Result<(), HostingError> {
        if !self.viewer_did_author
            || self
                .author
                .as_ref()
                .is_none_or(|author| author.id != request.review_context.viewer_id)
        {
            return Err(account_changed());
        }
        if &self.id != id
            || self.pull.id != request.review_context.request_id
            || !request.targets(&self.pull.url)
            || self.commit.as_ref().map(|commit| &commit.oid) != Some(&request.head_commit_id)
        {
            return Err(HostingError::Host(
                "The review belongs to a different request or commit. Check GitHub.".into(),
            ));
        }
        Ok(())
    }

    fn confirm(
        self,
        request: &GitReviewSubmitRequest,
        id: &HostHandle,
        drafts: &[(ReviewNoteId, HostHandle)],
        response: &mut GitReviewSubmitResponse,
    ) -> Result<(), HostingError> {
        self.check_identity(request, id)?;
        if request.verdict == ReviewSubmitVerdict::Approve && !self.pull.matches(request) {
            return Err(HostingError::Host(
                "The pull request changed during submission. Check the approval on GitHub.".into(),
            ));
        }
        let expected = match request.verdict {
            ReviewSubmitVerdict::Approve => "APPROVED",
            ReviewSubmitVerdict::Comment => "COMMENTED",
            ReviewSubmitVerdict::RequestChanges => "CHANGES_REQUESTED",
        };
        if self.state != expected
            || request
                .body
                .as_ref()
                .is_some_and(|body| self.body != body.as_str())
        {
            return Err(HostingError::Host(
                "The published review differs from your submission. Check GitHub.".into(),
            ));
        }
        response.review_url = Some(self.url);
        response.summary_posted = request.body.is_some();
        response.posted_note_ids = drafts.iter().map(|(note, _)| *note).collect();
        Ok(())
    }
}

fn account_changed() -> HostingError {
    HostingError::Host("The GitHub account changed. Check the account and reload.".into())
}

const REVIEW: &str =
    "id state body viewerDidAuthor author { ... on Node { id } } url commit { oid }
    pull:pullRequest { id state url head:headRefOid base:baseRefOid target:baseRefName }";

// Comments added in a browser while staging must not go out with this review.
async fn inspect(
    host: &GitHosting<'_>,
    request: &GitReviewSubmitRequest,
    id: &HostHandle,
    drafts: &[(ReviewNoteId, HostHandle)],
    notes: &[ReviewNote],
) -> Result<Review, HostingError> {
    #[derive(Deserialize)]
    struct Data {
        viewer: Id,
        node: ReviewWithComments,
    }
    #[derive(Deserialize)]
    struct ReviewWithComments {
        #[serde(flatten)]
        review: Review,
        comments: Connection<Comment>,
    }
    #[derive(Deserialize)]
    struct Comment {
        id: HostHandle,
        body: String,
    }
    let query = format!(
        "query($id:ID!) {{
        viewer {{ id }}
        node(id:$id) {{ ... on PullRequestReview {{
            {REVIEW}
            comments(first:100) {{ nodes {{ id body }} pageInfo {{ hasNextPage endCursor }} }}
        }} }}
    }}"
    );
    let data: Data = graph(host, &query, json!({"id": id})).await?;
    if data.viewer.id != request.review_context.viewer_id {
        return Err(account_changed());
    }
    let review = data.node.review;
    review.check_identity(request, id)?;
    let comments: HashMap<_, _> = data
        .node
        .comments
        .all(host, id, "PullRequestReview", "comments", "id body")
        .await?
        .into_iter()
        .map(|row| (row.id, row.body))
        .collect();
    let bodies: HashMap<_, _> = notes
        .iter()
        .map(|note| (note.note_id, note.body.as_str()))
        .collect();
    if (review.state == "PENDING" && (!review.body.is_empty() || comments.len() != drafts.len()))
        || drafts.iter().any(|(note, comment)| {
            comments.get(comment).map(String::as_str) != bodies.get(note).copied()
        })
    {
        return Err(HostingError::Host(
            "The pending comments changed. Check the review on GitHub.".into(),
        ));
    }
    Ok(review)
}

async fn discard(
    host: &GitHosting<'_>,
    id: &HostHandle,
    viewer: &HostHandle,
) -> Result<(), HostingError> {
    host.require_viewer(viewer).await?;
    let discard = "mutation($id:ID!) {
        result:deletePullRequestReview(input:{pullRequestReviewId:$id}) {
            review:pullRequestReview { id author { ... on Node { id } } }
        }
    }";
    let result: Mutation<Pending> = graph(host, discard, json!({"id":id})).await?;
    if result.result.review.verified_id(viewer)? != *id {
        return Err(HostingError::Refused);
    }
    Ok(())
}

/// A submitted review confirms the original verdict and notes even after a lost reply.
pub(in super::super) async fn reconcile(
    host: &GitHosting<'_>,
    request: &GitReviewSubmitRequest,
    id: &HostHandle,
    drafts: &[(ReviewNoteId, HostHandle)],
    notes: &[ReviewNote],
) -> Result<GitReviewSubmitResponse, HostingError> {
    let review = inspect(host, request, id, drafts, notes).await?;
    let mut response = GitReviewSubmitResponse {
        summary_posted: false,
        review_url: None,
        verdict_failure: None,
        posted_note_ids: Vec::new(),
        failures: Vec::new(),
    };
    if review.state == "PENDING" {
        discard(host, id, &request.review_context.viewer_id).await?;
        response.verdict_failure = NonEmptyText::new(
            "The previous review was not posted. Submit again to send it.".into(),
        );
    } else {
        review.confirm(request, id, drafts, &mut response)?;
    }
    Ok(response)
}

async fn publish(
    host: &GitHosting<'_>,
    request: &GitReviewSubmitRequest,
    id: &HostHandle,
) -> Result<Review, HostingError> {
    let event = match request.verdict {
        ReviewSubmitVerdict::Approve => "APPROVE",
        ReviewSubmitVerdict::Comment => "COMMENT",
        ReviewSubmitVerdict::RequestChanges => "REQUEST_CHANGES",
    };
    let submit = format!(
        "mutation($input:SubmitPullRequestReviewInput!) {{
        result:submitPullRequestReview(input:$input) {{ review:pullRequestReview {{ {REVIEW} }} }}
    }}"
    );
    let submitted: Mutation<Submitted> = graph(
        host,
        &submit,
        json!({
            "input":{"pullRequestReviewId":id,"event":event,"body":request.body}
        }),
    )
    .await?;
    Ok(submitted.result.review)
}

fn thread_input(note: &ReviewNote, id: &HostHandle) -> Value {
    let side = match note.side {
        ReviewNoteSide::Added => "RIGHT",
        ReviewNoteSide::Removed => "LEFT",
    };
    let mut input = json!({
        "pullRequestReviewId":id, "body":note.body, "path":note.path,
        "line":note.line, "side":side
    });
    if let Some(start) = note.start_line.filter(|line| *line < note.line) {
        input["startLine"] = json!(start);
        input["startSide"] = json!(side);
    }
    input
}

/// GitHub node IDs are global. Bind both the node and repository lookup to the
/// immutable pull request and viewer from the displayed review.
async fn thread(
    host: &GitHosting<'_>,
    number: ChangeRequestNumber,
    id: &HostHandle,
    context: &ReviewContext,
) -> Result<Discussion, HostingError> {
    #[derive(Deserialize)]
    struct Data {
        repository: Repository,
        thread: Discussion,
        viewer: Id,
    }
    #[derive(Deserialize)]
    struct Repository {
        pull: Id,
    }

    let (owner, name) = project(host)?;
    let query = "query($owner:String!, $name:String!, $number:Int!, $id:ID!) {
        viewer { id }
        repository(owner:$owner, name:$name) { pull:pullRequest(number:$number) { id } }
        thread:node(id:$id) {
            ... on PullRequestReviewThread {
                id resolved:isResolved pull:pullRequest { id }
                comments(first:100) {
                    nodes { id url body author { ... on Node { id } } }
                    pageInfo { hasNextPage endCursor }
                }
            }
        }
    }";
    let data: Data = graph(
        host,
        query,
        json!({"owner":owner, "name":name, "number":number, "id":id}),
    )
    .await?;
    if data.viewer.id != context.viewer_id {
        return Err(account_changed());
    }
    if data.thread.id != *id
        || data.repository.pull.id != context.request_id
        || data.thread.pull.id != context.request_id
    {
        return Err(HostingError::Refused);
    }
    Ok(data.thread)
}

#[derive(Deserialize)]
struct Discussion {
    id: HostHandle,
    pull: Id,
    resolved: bool,
    comments: Connection<Posted>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Posted {
    id: HostHandle,
    url: HostingAddress,
    body: String,
    author: Option<Id>,
}

pub(in super::super) async fn previous_reply(
    host: &GitHosting<'_>,
    request: &GitReviewThreadReplyRequest,
) -> Result<Option<GitReviewThreadReplyResponse>, HostingError> {
    let current = thread(
        host,
        request.change_request_number,
        &request.thread_id,
        &request.review_context,
    )
    .await?;
    let comments = current
        .comments
        .all(
            host,
            &request.thread_id,
            "PullRequestReviewThread",
            "comments",
            "id url body author { ... on Node { id } }",
        )
        .await?;
    super::super::thread::confirmed(
        request,
        comments
            .into_iter()
            .map(|comment| super::super::thread::Comment {
                id: comment.id,
                own: comment
                    .author
                    .is_some_and(|user| user.id == request.review_context.viewer_id),
                body: comment.body,
                url: Some(comment.url),
            }),
    )
}

/// Resolves a thread after matching its request and checking its current state.
pub(in super::super) async fn resolve(
    host: &GitHosting<'_>,
    request: &GitReviewThreadResolveRequest,
) -> Result<(), HostingError> {
    #[derive(Deserialize)]
    struct Resolution {
        thread: State,
    }
    #[derive(Deserialize)]
    struct State {
        id: HostHandle,
        pull: Id,
        resolved: bool,
        resolver: Option<Id>,
    }
    if thread(
        host,
        request.change_request_number,
        &request.thread_id,
        &request.review_context,
    )
    .await?
    .resolved
    {
        return Ok(());
    }
    let query = "mutation($id:ID!) {
        result:resolveReviewThread(input:{threadId:$id}) {
            thread { id pull:pullRequest { id } resolved:isResolved resolver:resolvedBy { id } }
        }
    }";
    let data: Mutation<Resolution> = graph(host, query, json!({"id":request.thread_id})).await?;
    let resolver = data.result.thread.resolver.ok_or(HostingError::Refused)?;
    if resolver.id != request.review_context.viewer_id {
        return Err(account_changed());
    }
    if data.result.thread.id != request.thread_id
        || data.result.thread.pull.id != request.review_context.request_id
        || !data.result.thread.resolved
    {
        return Err(HostingError::Refused);
    }
    Ok(())
}

/// Adds a reply after matching the selected thread to the repository and request.
pub(in super::super) async fn reply(
    host: &GitHosting<'_>,
    request: &GitReviewThreadReplyRequest,
) -> Result<GitReviewThreadReplyResponse, HostingError> {
    #[derive(Deserialize)]
    struct Reply {
        comment: Posted,
    }
    host.require_viewer(&request.review_context.viewer_id)
        .await?;
    let query = "mutation($input:AddPullRequestReviewThreadReplyInput!) {
        result:addPullRequestReviewThreadReply(input:$input) {
            comment { id url body author { ... on Node { id } } }
        }
    }";
    let data: Mutation<Reply> = graph(
        host,
        query,
        json!({
            "input":{"pullRequestReviewThreadId":request.thread_id,"body":request.body}
        }),
    )
    .await?;
    if data
        .result
        .comment
        .author
        .is_none_or(|user| user.id != request.review_context.viewer_id)
    {
        return Err(account_changed());
    }
    if data.result.comment.body != request.body.as_str() {
        return Err(HostingError::Refused);
    }
    Ok(GitReviewThreadReplyResponse {
        comment_id: data.result.comment.id,
        url: Some(data.result.comment.url),
    })
}
