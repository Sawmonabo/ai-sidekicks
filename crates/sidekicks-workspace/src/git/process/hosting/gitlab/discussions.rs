//! Merge request discussions. Standalone activity and system messages are not review threads.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::json;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::hosting::{
    DiffSide, GitReviewThreadReplyRequest, GitReviewThreadReplyResponse,
    GitReviewThreadResolveRequest, ReviewContext, ReviewThread, ReviewThreadComment,
    ReviewThreadState,
};
use sidekicks_contracts::git::shared::{ChangeRequestNumber, HostHandle, HostingAddress};
use sidekicks_contracts::review_note::{
    ReviewNote, ReviewNoteComparison, ReviewNoteId, ReviewNoteSide,
};
use sidekicks_contracts::web_address::WebAddress;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::NonEmptyText;

use super::super::api::graph;
use super::{DiffRefs, GitHosting, HostingError, User, handle, read};

#[derive(Deserialize)]
struct Discussion {
    id: HostHandle,
    individual_note: bool,
    notes: Vec<Note>,
}

#[derive(Deserialize)]
struct Note {
    id: u64,
    system: bool,
    author: User,
    body: String,
    created_at: String,
    position: Option<Position>,
    resolvable: bool,
    resolved: Option<bool>,
    resolved_by: Option<Resolver>,
}

#[derive(Deserialize)]
struct Resolver {
    id: u64,
}

#[derive(Deserialize)]
struct Position {
    #[serde(flatten)]
    refs: DiffRefs,
    old_path: Option<FilesystemPath>,
    new_path: Option<FilesystemPath>,
    old_line: Option<SafeInt<1>>,
    new_line: Option<SafeInt<1>>,
}

#[derive(Deserialize)]
struct Reply {
    id: u64,
    author: User,
    body: String,
}

/// Reads all discussions at the current head. A malformed anchor or comment fails the read.
pub(super) async fn read_all(
    host: &GitHosting<'_>,
    path: &str,
    refs: Option<&DiffRefs>,
    viewer: u64,
) -> Result<(Vec<ReviewThread>, Vec<ReviewThreadComment>), HostingError> {
    let discussions: Vec<Discussion> = host.api_pages(&format!("{path}/discussions")).await?;
    let humans = human_authors(host, &discussions, viewer).await?;
    let mut threads = Vec::new();
    let mut comments = Vec::new();
    for discussion in discussions {
        if discussion.individual_note {
            for note in discussion.notes.into_iter().filter(|note| !note.system) {
                comments.push(note.into_comment(&humans)?);
            }
        } else if let Some(thread) = discussion.into_thread(refs, &humans)? {
            threads.push(thread);
        }
    }
    Ok((threads, comments))
}

// The REST author embedded in a discussion has no reliable account type. Resolve
// distinct authors by ID so a renamed bot or a placeholder never counts as a person.
async fn human_authors(
    host: &GitHosting<'_>,
    discussions: &[Discussion],
    viewer: u64,
) -> Result<HashSet<u64>, HostingError> {
    #[derive(Deserialize)]
    struct Data {
        users: Users,
    }
    #[derive(Deserialize)]
    struct Users {
        nodes: Vec<Option<Account>>,
    }
    #[derive(Deserialize)]
    struct Account {
        id: String,
        #[serde(rename = "type")]
        kind: String,
    }
    const USER: &str = "gid://gitlab/User/";
    let mut ids: Vec<_> = discussions
        .iter()
        .flat_map(|discussion| &discussion.notes)
        .filter(|note| !note.system && note.author.id != viewer)
        .map(|note| note.author.id)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    let mut humans = HashSet::new();
    for batch in ids.chunks(100) {
        let query = "query($ids:[ID!]) { users(ids:$ids, first:100) { nodes { id type } } }";
        let variables: Vec<_> = batch.iter().map(|id| format!("{USER}{id}")).collect();
        let result: Data = match graph(host, query, json!({"ids":variables})).await {
            Ok(result) => result,
            Err(error @ HostingError::Limited { .. }) => return Err(error),
            Err(error) => {
                // Keep confirmed batches and the discussion itself. Unverified authors
                // remain ineligible until a later read can identify them.
                tracing::debug!(
                    retryable = error.is_retryable(),
                    "GitLab could not identify all discussion authors"
                );
                break;
            }
        };
        for account in result.users.nodes.into_iter().flatten() {
            if account.kind == "HUMAN"
                && let Some(id) = account
                    .id
                    .strip_prefix(USER)
                    .and_then(|id| id.parse::<u64>().ok())
                && batch.contains(&id)
            {
                humans.insert(id);
            }
        }
    }
    Ok(humans)
}

/// The host does not return a summary id. An older or ambiguous match cannot confirm the send.
pub(super) async fn confirm_summary(
    host: &GitHosting<'_>,
    path: &str,
    viewer: u64,
    body: &NonEmptyText,
    after_note: u64,
) -> Result<(), HostingError> {
    let discussions: Vec<Discussion> = host.api_pages(&format!("{path}/discussions")).await?;
    let mut summaries = discussions
        .iter()
        .filter(|discussion| discussion.individual_note)
        .filter_map(|discussion| discussion.notes.first())
        .filter(|post| {
            !post.system
                && post.author.id == viewer
                && post.id > after_note
                && post.position.is_none()
                && post.body == body.as_str()
        });
    if summaries.next().is_none() || summaries.next().is_some() {
        return Err(HostingError::Host(
            "Couldn't confirm the summary. Check GitLab.".into(),
        ));
    }
    Ok(())
}

/// A vanished draft alone cannot confirm an interrupted write. Match each note to a distinct
/// discussion opened by this account since the draft was written.
pub(super) async fn confirm_posts(
    host: &GitHosting<'_>,
    path: &str,
    author: u64,
    notes: &[ReviewNote],
    uncertain: &[ReviewNoteId],
    after_note: u64,
) -> Result<(), HostingError> {
    let discussions: Vec<Discussion> = host.api_pages(&format!("{path}/discussions")).await?;
    let mut posts: Vec<_> = discussions
        .into_iter()
        .filter_map(|discussion| discussion.notes.into_iter().next())
        .filter(|post| !post.system && post.author.id == author && post.id > after_note)
        .collect();
    for id in uncertain {
        let held = notes
            .iter()
            .find(|note| note.note_id == *id)
            .ok_or(HostingError::Refused)?;
        let Some(index) = posts.iter().position(|post| post.matches_draft(held)) else {
            return Err(HostingError::Host(
                "Couldn't verify a published comment. Check the review on GitLab.".into(),
            ));
        };
        posts.swap_remove(index);
    }
    Ok(())
}

// A project path may be reassigned. Resolve the discussion on the numeric project
// and check the selected viewer after the final request read.
async fn thread_path(
    host: &GitHosting<'_>,
    number: ChangeRequestNumber,
    id: &HostHandle,
    context: &ReviewContext,
) -> Result<String, HostingError> {
    let merge = read(host, number).await?;
    if handle(merge.id) != context.request_id {
        return Err(HostingError::Host(
            "Request changed · Reload the review".into(),
        ));
    }
    discussion_path(
        &format!(
            "projects/{}/merge_requests/{}",
            merge.target_project_id,
            number.get()
        ),
        id,
    )
}

pub(in super::super) async fn previous_reply(
    host: &GitHosting<'_>,
    request: &GitReviewThreadReplyRequest,
) -> Result<Option<GitReviewThreadReplyResponse>, HostingError> {
    let path = thread_path(
        host,
        request.change_request_number,
        &request.thread_id,
        &request.review_context,
    )
    .await?;
    let current: Discussion = host.api("GET", &path, None).await?;
    host.require_viewer(&request.review_context.viewer_id)
        .await?;
    if current.id != request.thread_id {
        return Err(HostingError::Refused);
    }
    super::super::thread::confirmed(
        request,
        current
            .notes
            .into_iter()
            .filter(|note| !note.system)
            .map(|note| super::super::thread::Comment {
                id: handle(note.id),
                own: handle(note.author.id) == request.review_context.viewer_id,
                body: note.body,
                url: reply_url(request, note.id),
            }),
    )
}

fn reply_url(request: &GitReviewThreadReplyRequest, id: u64) -> Option<HostingAddress> {
    WebAddress::new(&format!("{}#note_{id}", request.request_url.0.as_str())).map(HostingAddress)
}

/// Adds a reply under the selected merge request, returning GitLab's refusal on failure.
pub(in super::super) async fn reply(
    host: &GitHosting<'_>,
    request: &GitReviewThreadReplyRequest,
) -> Result<GitReviewThreadReplyResponse, HostingError> {
    let discussion = thread_path(
        host,
        request.change_request_number,
        &request.thread_id,
        &request.review_context,
    )
    .await?;
    host.require_viewer(&request.review_context.viewer_id)
        .await?;
    let reply: Reply = host
        .api(
            "POST",
            &format!("{discussion}/notes"),
            Some(&json!({"body": request.body})),
        )
        .await?;
    if handle(reply.author.id) != request.review_context.viewer_id
        || reply.body != request.body.as_str()
    {
        return Err(HostingError::Refused);
    }
    Ok(GitReviewThreadReplyResponse {
        comment_id: handle(reply.id),
        url: reply_url(request, reply.id),
    })
}

/// Resolves a discussion once, returning the host's refusal if it stays open.
pub(in super::super) async fn resolve(
    host: &GitHosting<'_>,
    request: &GitReviewThreadResolveRequest,
) -> Result<(), HostingError> {
    let path = thread_path(
        host,
        request.change_request_number,
        &request.thread_id,
        &request.review_context,
    )
    .await?;
    let current: Discussion = host.api("GET", &path, None).await?;
    host.require_viewer(&request.review_context.viewer_id)
        .await?;
    if current.id != request.thread_id {
        return Err(HostingError::Refused);
    }
    if current.is_resolved() {
        return Ok(());
    }
    let updated: Discussion = host
        .api("PUT", &path, Some(&json!({"resolved": true})))
        .await?;
    if updated.id != request.thread_id || !updated.is_resolved() {
        return Err(HostingError::Host("GitLab left the thread open.".into()));
    }
    // Notes resolved earlier can legitimately belong to another reviewer.
    let resolved: HashSet<_> = updated
        .notes
        .iter()
        .filter(|note| {
            note.resolved_by
                .as_ref()
                .is_some_and(|user| handle(user.id) == request.review_context.viewer_id)
        })
        .map(|note| note.id)
        .collect();
    let mut open = current
        .notes
        .iter()
        .filter(|note| note.resolvable && note.resolved != Some(true))
        .peekable();
    if open.peek().is_none() || !open.all(|note| resolved.contains(&note.id)) {
        return Err(HostingError::Host(
            "Check who resolved the thread on GitLab.".into(),
        ));
    }
    Ok(())
}

fn discussion_path(path: &str, id: &HostHandle) -> Result<String, HostingError> {
    // Only a GitLab discussion digest may occupy this URL segment.
    if !id.as_str().bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(HostingError::Refused);
    }
    Ok(format!("{path}/discussions/{}", id.as_str()))
}

impl Discussion {
    fn is_resolved(&self) -> bool {
        let mut resolvable = self.notes.iter().filter(|note| note.resolvable).peekable();
        resolvable.peek().is_some() && resolvable.all(|note| note.resolved == Some(true))
    }

    fn into_thread(
        mut self,
        refs: Option<&DiffRefs>,
        humans: &HashSet<u64>,
    ) -> Result<Option<ReviewThread>, HostingError> {
        self.notes.retain(|note| !note.system);
        let resolved = self.is_resolved();
        let Some(first) = self.notes.first_mut() else {
            return Ok(None);
        };
        let position = first.position.take();
        let state = if resolved {
            ReviewThreadState::Resolved
        } else if position
            .as_ref()
            .zip(refs)
            .is_some_and(|(position, refs)| &position.refs != refs)
        {
            ReviewThreadState::Outdated
        } else {
            ReviewThreadState::Open
        };
        let (path, line, side) = match position {
            Some(position) if position.new_line.is_some() => {
                (position.new_path, position.new_line, Some(DiffSide::New))
            }
            Some(position) if position.old_line.is_some() => {
                (position.old_path, position.old_line, Some(DiffSide::Old))
            }
            Some(position) => (position.new_path.or(position.old_path), None, None),
            None => (None, None, None),
        };
        let comments = self
            .notes
            .into_iter()
            .map(|note| note.into_comment(humans))
            .collect::<Result<_, _>>()?;
        Ok(Some(ReviewThread {
            thread_id: self.id,
            path,
            line,
            side,
            state,
            comments: BoundedVec::new(comments).expect("the opening note is present"),
        }))
    }
}

impl Note {
    fn matches_draft(&self, note: &ReviewNote) -> bool {
        let (Some(position), ReviewNoteComparison::Committed(comparison)) =
            (&self.position, &note.comparison)
        else {
            return false;
        };
        let line = match note.side {
            ReviewNoteSide::Added => position.new_line,
            ReviewNoteSide::Removed => position.old_line,
        };
        self.body == note.body.as_str()
            && position.refs.head_sha == comparison.head_commit_id
            && position.new_path.as_ref() == Some(&note.path)
            && line == Some(note.line)
            && note
                .old_path
                .as_ref()
                .is_none_or(|old_path| position.old_path.as_ref() == Some(old_path))
    }

    fn into_comment(self, humans: &HashSet<u64>) -> Result<ReviewThreadComment, HostingError> {
        Ok(ReviewThreadComment {
            comment_id: handle(self.id),
            can_wake: humans.contains(&self.author.id),
            author: self.author.username,
            body: self.body,
            created_at: WireInstant::try_from(self.created_at)
                .map_err(|error| HostingError::Host(error.to_string()))?,
        })
    }
}
