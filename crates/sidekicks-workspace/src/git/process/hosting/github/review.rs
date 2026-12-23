//! Stage comments on a new pending review owned by this submission. A rejected comment stays
//! held, and a failed submit discards only this invocation's pending review.

use serde::Deserialize;
use serde_json::{Value, json};
use sidekicks_contracts::git::hosting::{
    GitReviewSubmitRequest, GitReviewSubmitResponse, GitReviewThreadReplyRequest,
    GitReviewThreadReplyResponse, GitReviewThreadResolveRequest, ReviewNoteFailure,
    ReviewSubmitVerdict,
};
use sidekicks_contracts::git::shared::{ChangeRequestNumber, HostHandle, HostingAddress};
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::review_note::{ReviewNote, ReviewNoteComparison, ReviewNoteSide};
use sidekicks_contracts::wire::text::NonEmptyText;

use super::{GitHosting, HostingError, graph, project};

#[derive(Deserialize)]
struct Mutation<T> {
    result: T,
}

#[derive(Deserialize)]
struct Id {
    id: HostHandle,
}

#[derive(Deserialize)]
struct Pending {
    review: Id,
}

#[derive(Deserialize)]
struct Submitted {
    review: Link,
}

#[derive(Deserialize)]
struct Link {
    id: HostHandle,
    url: HostingAddress,
}

/// Stages a review pinned to the head the person saw, then submits its accepted threads.
pub(in super::super) async fn submit(
    host: &GitHosting<'_>,
    request: &GitReviewSubmitRequest,
    notes: &[ReviewNote],
) -> Result<GitReviewSubmitResponse, HostingError> {
    #[derive(Deserialize)]
    struct Data {
        repository: Repository,
    }
    #[derive(Deserialize)]
    struct Repository {
        pull: Pull,
    }
    #[derive(Deserialize)]
    struct Pull {
        id: HostHandle,
        head: GitObjectId,
    }

    let (owner, name) = project(host)?;
    let query = "query($owner:String!, $name:String!, $number:Int!) {
        repository(owner:$owner, name:$name) {
            pull:pullRequest(number:$number) { id head:headRefOid }
        }
    }";
    let data: Data = graph(
        host,
        query,
        json!({
            "owner":owner, "name":name, "number":request.change_request_number
        }),
    )
    .await?;
    let pull = data.repository.pull;
    if pull.head != request.head_commit_id {
        return Err(HostingError::Host("Pull request moved on — reload".into()));
    }
    let create = "mutation($input:AddPullRequestReviewInput!) {
        result:addPullRequestReview(input:$input) { review:pullRequestReview { id } }
    }";
    let pending: Mutation<Pending> = graph(
        host,
        create,
        json!({
            "input":{"pullRequestId":pull.id, "commitOID":pull.head}
        }),
    )
    .await?;
    let id = pending.result.review.id;
    let result = post(host, request, notes, &id, &pull.head).await;
    if result
        .as_ref()
        .is_ok_and(|response| response.review_url.is_some())
    {
        return result;
    }
    let discard = "mutation($id:ID!) {
        result:deletePullRequestReview(input:{pullRequestReviewId:$id}) {
            review:pullRequestReview { id }
        }
    }";
    if let Err(cleanup) = graph::<Mutation<Pending>>(host, discard, json!({"id":id})).await {
        let reason = result.as_ref().err().map_or_else(
            || "No comments could be posted".to_owned(),
            ToString::to_string,
        );
        return Err(HostingError::Host(format!(
            "{reason}. Could not confirm removal of the pending review. Check GitHub. {cleanup}"
        )));
    }
    result
}

async fn post(
    host: &GitHosting<'_>,
    request: &GitReviewSubmitRequest,
    notes: &[ReviewNote],
    id: &HostHandle,
    head: &GitObjectId,
) -> Result<GitReviewSubmitResponse, HostingError> {
    #[derive(Deserialize)]
    struct Added {
        #[serde(rename = "thread")]
        _thread: Id,
    }

    let mut posted = Vec::new();
    let mut failures = Vec::new();
    let add = "mutation($input:AddPullRequestReviewThreadInput!) {
        result:addPullRequestReviewThread(input:$input) { thread { id } }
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
        match graph::<Mutation<Added>>(host, add, json!({"input":input})).await {
            Ok(_) => posted.push(note.note_id),
            Err(HostingError::Host(reason)) => {
                failures.push(ReviewNoteFailure {
                    note_id: note.note_id,
                    reason: NonEmptyText::new(reason).ok_or(HostingError::Refused)?,
                });
            }
            Err(error) => return Err(error),
        }
    }
    let mut response = GitReviewSubmitResponse {
        review_url: None,
        posted_note_ids: posted,
        failures,
        verdict_failure: None,
    };
    if !notes.is_empty()
        && response.posted_note_ids.is_empty()
        && request.body.is_none()
        && request.verdict == ReviewSubmitVerdict::Comment
    {
        return Ok(response);
    }
    let event = match request.verdict {
        ReviewSubmitVerdict::Approve => "APPROVE",
        ReviewSubmitVerdict::Comment => "COMMENT",
        ReviewSubmitVerdict::RequestChanges => "REQUEST_CHANGES",
    };
    let submit = "mutation($input:SubmitPullRequestReviewInput!) {
        result:submitPullRequestReview(input:$input) { review:pullRequestReview { id url } }
    }";
    let submitted: Mutation<Submitted> = graph(
        host,
        submit,
        json!({
            "input":{"pullRequestReviewId":id,"event":event,"body":request.body}
        }),
    )
    .await?;
    response.review_url = Some(submitted.result.review.url);
    Ok(response)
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

// Thread ids are global. Compare the thread's pull request id to the repository's own before
// a write so a stale selection can never post to a different repository.
async fn is_resolved(
    host: &GitHosting<'_>,
    number: ChangeRequestNumber,
    id: &HostHandle,
) -> Result<bool, HostingError> {
    #[derive(Deserialize)]
    struct Data {
        repository: Repository,
        thread: Thread,
    }
    #[derive(Deserialize)]
    struct Repository {
        pull: Id,
    }
    #[derive(Deserialize)]
    struct Thread {
        pull: Id,
        resolved: bool,
    }

    let (owner, name) = project(host)?;
    let query = "query($owner:String!, $name:String!, $number:Int!, $id:ID!) {
        repository(owner:$owner, name:$name) { pull:pullRequest(number:$number) { id } }
        thread:node(id:$id) {
            ... on PullRequestReviewThread { resolved:isResolved pull:pullRequest { id } }
        }
    }";
    let data: Data = graph(
        host,
        query,
        json!({
            "owner":owner, "name":name, "number":number, "id":id
        }),
    )
    .await?;
    if data.repository.pull.id != data.thread.pull.id {
        return Err(HostingError::Refused);
    }
    Ok(data.thread.resolved)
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
        resolved: bool,
    }
    if is_resolved(host, request.change_request_number, &request.thread_id).await? {
        return Ok(());
    }
    let query = "mutation($id:ID!) {
        result:resolveReviewThread(input:{threadId:$id}) { thread { resolved:isResolved } }
    }";
    let data: Mutation<Resolution> = graph(host, query, json!({"id":request.thread_id})).await?;
    if !data.result.thread.resolved {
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
        comment: Link,
    }
    is_resolved(host, request.change_request_number, &request.thread_id).await?;
    let query = "mutation($input:AddPullRequestReviewThreadReplyInput!) {
        result:addPullRequestReviewThreadReply(input:$input) { comment { id url } }
    }";
    let data: Mutation<Reply> = graph(
        host,
        query,
        json!({
            "input":{"pullRequestReviewThreadId":request.thread_id,"body":request.body}
        }),
    )
    .await?;
    Ok(GitReviewThreadReplyResponse {
        comment_id: data.result.comment.id,
        url: Some(data.result.comment.url),
    })
}
