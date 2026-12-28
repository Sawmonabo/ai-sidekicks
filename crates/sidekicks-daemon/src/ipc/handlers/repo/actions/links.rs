//! Resolve explicit choices at the hosting boundary. Local removals never need host access.

use std::sync::Arc;

use futures::{FutureExt as _, StreamExt as _, stream};
use sidekicks_contracts::git::hosting::{
    ChangeRequestDetail, ChangeRequestIdentity, ChangeRequestState, GitSessionRequest,
    ReviewContext,
};
use sidekicks_contracts::git::links::{
    ChangeRequestLink, ChangeRequestPreference, ChangeRequestTarget,
    GitChangeRequestConfigureRequest, GitChangeRequestLinkRequest, GitChangeRequestLinksResponse,
    GitChangeRequestMergeRequest, GitChangeRequestProjectsRequest,
    GitChangeRequestProjectsResponse, GitChangeRequestSessionsRequest,
    GitChangeRequestSessionsResponse, GitChangeRequestUnlinkRequest, RequestCleanup,
    RequestCleanupResult, RequestWatch,
};
use sidekicks_contracts::git::methods::{
    GitChangeRequestConfigure, GitChangeRequestLink, GitChangeRequestLinks, GitChangeRequestMerge,
    GitChangeRequestProjects, GitChangeRequestSessions, GitChangeRequestUnlink,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::schema::session_directory::{
    read_session_state, session_exists_statement,
};
use sidekicks_store::database::writer::WriteError;
use sidekicks_store::events::session::ownership::{writable, writable_statement};
use sidekicks_workspace::git::links::{self, LinkError, PortableLink};
use sidekicks_workspace::git::process::hosting::HostingError;
use sidekicks_workspace::git::repository::request_project;
use sidekicks_workspace::git::worktree::service::cleanup::merged::{
    cleanup_tree, held_result, recover_retirement,
};
use sidekicks_workspace::project::records::read_roots_on;

use super::{Actions, read_failure, review::refusal, unavailable};

/// Install the local relationship queries and the person's choices.
pub(super) fn register(
    builder: &mut MethodRegistryBuilder,
    service: &Arc<Actions>,
) -> Result<(), RegistrationError> {
    let actions = Arc::clone(service);
    builder.register::<GitChangeRequestLinks, _>(
        move |request: GitSessionRequest, _: HandlerContext| {
            let actions = Arc::clone(&actions);
            async move {
                let links = actions
                    .records(request.session_id)
                    .await?
                    .into_iter()
                    .filter(|record| record.linked)
                    .map(|record| record.link)
                    .collect();
                Ok(GitChangeRequestLinksResponse { links })
            }
            .boxed()
        },
    )?;
    let actions = Arc::clone(service);
    builder.register::<GitChangeRequestSessions, _>(
        move |request: GitChangeRequestSessionsRequest, context: HandlerContext| {
            let actions = Arc::clone(&actions);
            async move {
                tokio::select! {
                    () = context.cancellation.cancelled() => Err(HandlerError::Canceled),
                    result = actions.linked_sessions(request) => result,
                }
            }
            .boxed()
        },
    )?;
    let actions = Arc::clone(service);
    builder.register::<GitChangeRequestProjects, _>(
        move |request: GitChangeRequestProjectsRequest, context: HandlerContext| {
            let actions = Arc::clone(&actions);
            async move {
                tokio::select! {
                    () = context.cancellation.cancelled() => Err(HandlerError::Canceled),
                    result = actions.request_projects(request) => result,
                }
            }
            .boxed()
        },
    )?;
    // Once admitted, keep the operation and watch wake alive across a client disconnect.
    macro_rules! mutation {
        ($method:ty, $input:ty, $operation:ident) => {{
            let actions = Arc::clone(service);
            builder.register::<$method, _>(move |request: $input, _: HandlerContext| {
                let actions = Arc::clone(&actions);
                async move {
                    let session = request.session_id;
                    let lock = Arc::clone(&actions.deliveries);
                    lock.run_held(
                        session,
                        async move {
                            let _transition = actions.transition_lock.acquire(session).await;
                            actions.require_owner(session).await?;
                            actions.$operation(request).await
                        },
                        |_| {},
                    )
                    .await
                    .map_err(|error| HandlerError::Internal(error.into()))?
                }
                .boxed()
            })
        }};
    }
    mutation!(GitChangeRequestLink, GitChangeRequestLinkRequest, link)?;
    mutation!(
        GitChangeRequestUnlink,
        GitChangeRequestUnlinkRequest,
        unlink
    )?;
    mutation!(
        GitChangeRequestConfigure,
        GitChangeRequestConfigureRequest,
        configure
    )?;
    mutation!(GitChangeRequestMerge, GitChangeRequestMergeRequest, merge)
}

impl Actions {
    async fn linked_sessions(
        &self,
        query: GitChangeRequestSessionsRequest,
    ) -> Result<GitChangeRequestSessionsResponse, HandlerError> {
        use GitChangeRequestSessionsRequest::{Request, Target};
        use GitChangeRequestSessionsResponse::{Matches, SessionIds};

        let searching = matches!(&query, Target(_));
        let (number, exact) = match query {
            Request(request) => (
                request.number,
                Some(canonical(&request).map_err(read_failure)?),
            ),
            Target(ChangeRequestTarget::Url { url }) => {
                let Some(request) = ChangeRequestIdentity::from_url(&url) else {
                    // Ordinary web addresses can still match the text index.
                    return Ok(Matches(Vec::new()));
                };
                (request.number, Some(request))
            }
            Target(ChangeRequestTarget::Number { number }) => (number, None),
        };
        let damage = Arc::clone(&self.damage);
        self.reads
            .read(ReadLength::Short, move |reader| {
                let mut groups =
                    links::matching_sessions(reader, number, exact.as_ref(), damage.as_ref())?;
                for group in &mut groups {
                    let mut available = Vec::new();
                    for session in group.session_ids.drain(..) {
                        if matches!(
                            read_session_state(reader, &session)?,
                            Some(SessionState::Active | SessionState::Archived)
                        ) && writable(reader, session)?
                        {
                            available.push(session);
                        }
                    }
                    group.session_ids = available;
                }
                groups.retain(|group| !group.session_ids.is_empty());
                Ok::<_, LinkError>(if searching {
                    Matches(groups)
                } else {
                    SessionIds(
                        groups
                            .pop()
                            .map_or_else(Vec::new, |group| group.session_ids),
                    )
                })
            })
            .await
            .map_err(read_failure)
    }

    async fn request_projects(
        &self,
        input: GitChangeRequestProjectsRequest,
    ) -> Result<GitChangeRequestProjectsResponse, HandlerError> {
        let request = canonical(&input.request).map_err(read_failure)?;
        let target = request
            .repository()
            .ok_or_else(|| read_failure(HostingError::Refused))?;
        let source = input.head_repository.as_ref().map(NonEmptyText::as_str);
        let roots = self
            .reads
            .read(ReadLength::Short, |reader| {
                Ok::<_, LinkError>(read_roots_on(reader, None)?)
            })
            .await
            .map_err(read_failure)?;
        // Limit concurrent filesystem reads even for a machine with many attachments.
        let projects = stream::iter(
            roots
                .into_iter()
                .filter(|root| root.vcs_type == VcsType::Git),
        )
        .map(|root| request_project(&self.git, root, target, source))
        .buffered(4)
        .filter_map(std::future::ready)
        .collect()
        .await;
        Ok(GitChangeRequestProjectsResponse { projects })
    }

    /// Only an active session on its current computer may change a link or the host.
    pub(super) async fn require_owner(&self, session: SessionId) -> Result<(), HandlerError> {
        let active = self
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, LinkError>(
                    writable(reader, session)?
                        && read_session_state(reader, &session)? == Some(SessionState::Active),
                )
            })
            .await
            .map_err(read_failure)?;
        if !active {
            return Err(unavailable("Open the active session to make changes"));
        }
        Ok(())
    }

    /// Create the hosting operation only after the session is locked and authorized.
    pub(super) async fn change<T, F: Future<Output = Result<T, HandlerError>>>(
        &self,
        session: SessionId,
        operation: impl FnOnce() -> F,
    ) -> Result<T, HandlerError> {
        let _held = self.transition_lock.acquire(session).await;
        self.require_owner(session).await?;
        operation().await
    }

    async fn records(&self, session: SessionId) -> Result<Vec<PortableLink>, HandlerError> {
        let damage = Arc::clone(&self.damage);
        self.reads
            .read(ReadLength::Short, move |reader| {
                if read_session_state(reader, &session)?.is_none() {
                    return Ok::<_, LinkError>(None);
                }
                links::portable(reader, session, damage.as_ref()).map(Some)
            })
            .await
            .map_err(read_failure)?
            .ok_or_else(|| session_not_found(&session).into())
    }

    async fn record(
        &self,
        session: SessionId,
        request: &ChangeRequestIdentity,
    ) -> Result<Option<PortableLink>, HandlerError> {
        Ok(self
            .records(session)
            .await?
            .into_iter()
            .find(|row| row.link.request == *request))
    }

    /// The caller holds delivery and transition. The writer also checks ownership and the
    /// exact previous relationship, including its cursor.
    pub(super) async fn save(
        &self,
        session: SessionId,
        previous: &PortableLink,
        updated: &PortableLink,
    ) -> Result<(), HandlerError> {
        self.require_owner(session).await?;
        let result = self
            .writer
            .write(vec![
                session_exists_statement(&session),
                writable_statement(session),
                links::ensure(session, previous),
                links::replace(session, previous, updated),
            ])
            .await;
        match result {
            Ok(_) => {
                self.watch_wake.notify_one();
                self.requests.link_changed(session, &updated.link.request);
                Ok(())
            }
            Err(WriteError::Refused { .. }) => Err(unavailable("Request link changed · Try again")),
            Err(error) => Err(read_failure(error)),
        }
    }

    async fn link(
        &self,
        input: GitChangeRequestLinkRequest,
    ) -> Result<ChangeRequestLink, HandlerError> {
        let session = input.session_id;
        let checkout = self.checkout(session).await?;
        let request = match input.target {
            ChangeRequestTarget::Url { url } => ChangeRequestIdentity::from_url(&url)
                .ok_or_else(|| unavailable("Paste a pull request or merge request URL"))?,
            ChangeRequestTarget::Number { number } => {
                checkout.request_number(number).await.map_err(refusal)?
            }
        };
        let previous = self
            .record(session, &request)
            .await?
            .unwrap_or_else(|| PortableLink::new(request.clone()));
        let observation = self
            .requests
            .observe(&checkout, &request, previous.viewer.as_ref(), true)
            .await;
        let observed = observation.detail.map_err(refusal)?;
        let mut updated = if previous.linked
            || previous.request_id.as_ref() == Some(&observed.review_context.request_id)
        {
            previous.clone()
        } else {
            // Explicitly linking a replacement after unlinking cannot revive old grants.
            PortableLink::new(request)
        };
        if !updated.bind_request(&observed) {
            return Err(unavailable("Request changed · Unlink before linking again"));
        }
        updated.linked = true;
        if !previous.linked || updated.cleanup_tree.is_none() {
            recover_retirement(&self.git, &self.reads, session, &mut updated)
                .await
                .map_err(read_failure)?;
        }
        self.settle_request(session, &mut updated, &observed)
            .await?;
        if observation.changes.has_changed().unwrap_or(true) {
            return Err(unavailable("Request changed · Link again"));
        }
        self.save(session, &previous, &updated).await?;
        Ok(updated.link)
    }

    async fn unlink(
        &self,
        input: GitChangeRequestUnlinkRequest,
    ) -> Result<EmptyPayload, HandlerError> {
        let session = input.session_id;
        let request = canonical(&input.request).map_err(refusal)?;
        if let Some(previous) = self
            .record(session, &request)
            .await?
            .filter(|row| row.linked)
        {
            let mut updated = previous.clone();
            recover_retirement(&self.git, &self.reads, session, &mut updated)
                .await
                .map_err(read_failure)?;
            updated.unlink();
            self.save(session, &previous, &updated).await?;
        }
        Ok(EmptyPayload {})
    }

    async fn configure(
        &self,
        input: GitChangeRequestConfigureRequest,
    ) -> Result<ChangeRequestLink, HandlerError> {
        let session = input.session_id;
        let request = canonical(&input.request).map_err(refusal)?;
        let previous = self
            .record(session, &request)
            .await?
            .filter(|row| row.linked)
            .ok_or_else(|| unavailable("Request no longer linked"))?;
        let mut updated = previous.clone();
        match input.change {
            ChangeRequestPreference::StopWatching {} => {
                if previous.link.watch == RequestWatch::Off {
                    return Ok(previous.link);
                }
                updated.stop_watching();
            }
            ChangeRequestPreference::Watch {
                review_context,
                follow_up,
            } => {
                let checkout = self.checkout(session).await?;
                let detail = self
                    .requests
                    .observe(&checkout, &request, previous.viewer.as_ref(), true)
                    .await
                    .detail
                    .map_err(refusal)?;
                confirm_request(&mut updated, &detail, &review_context)?;
                if previous.link.merged || detail.state != ChangeRequestState::Open {
                    return Err(unavailable("Request no longer open"));
                }
                let same_request = previous.matches_request(&detail);
                if previous.link.cleanup == RequestCleanup::Remove && !same_request {
                    return Err(unavailable(
                        "Account or request changed · Review the cleanup preference first",
                    ));
                }
                let value = if follow_up {
                    RequestWatch::FollowUp
                } else {
                    RequestWatch::Notify
                };
                if previous.link.watch == value && same_request {
                    if !previous.link.paused {
                        return Ok(previous.link);
                    }
                    if previous.watch_grant().is_none() {
                        updated.position.resume(value);
                    }
                } else {
                    updated.position = links::watch::Position::start(&detail, value);
                }
                updated.viewer = Some(review_context.viewer_id);
                updated.link.watch = value;
                updated.link.paused = false;
            }
            ChangeRequestPreference::Cleanup {
                value,
                review_context,
            } => {
                if matches!(
                    previous.link.cleanup_result,
                    Some(RequestCleanupResult::Removed {})
                ) || (previous.link.cleanup == value
                    && (value != RequestCleanup::Remove || previous.link.cleanup_result.is_none()))
                {
                    return Ok(previous.link);
                }
                if value == RequestCleanup::Remove {
                    let checkout = self.checkout(session).await?;
                    let detail = self
                        .requests
                        .observe(&checkout, &request, previous.viewer.as_ref(), true)
                        .await
                        .detail
                        .map_err(refusal)?;
                    if let Some(expected) = review_context {
                        confirm_request(&mut updated, &detail, &expected)?;
                    } else if previous.cleanup_tree.is_none()
                        || previous.link.cleanup != RequestCleanup::Remove
                    {
                        return Err(unavailable("Reload the request before choosing removal"));
                    }
                    if updated.cleanup_tree.is_none() {
                        recover_retirement(&self.git, &self.reads, session, &mut updated)
                            .await
                            .map_err(read_failure)?;
                    }
                    if updated.cleanup_tree.is_some() && !updated.matches_request(&detail) {
                        return Err(unavailable(
                            "Retry removal with the original hosting account",
                        ));
                    }
                    if detail.state == ChangeRequestState::Closed {
                        return Err(unavailable("Request closed without merging"));
                    }
                    if previous.link.watch != RequestWatch::Off
                        && !previous.matches_request(&detail)
                    {
                        return Err(unavailable(
                            "Account or request changed · Check the watch first",
                        ));
                    }
                    if checkout
                        .request_number(request.number)
                        .await
                        .map_err(refusal)?
                        != request
                    {
                        return Err(unavailable("No matching managed worktree"));
                    }
                    // Retry the original consent only. A branch can be reused after a merge.
                    if updated.merged_head.as_ref().is_some_and(|head| {
                        detail.state != ChangeRequestState::Merged || head != &detail.head_commit_id
                    }) {
                        return Err(unavailable("Merged commit changed"));
                    }
                    let tree = cleanup_tree(
                        &self.reads,
                        session,
                        checkout.folder().0,
                        &detail,
                        updated.cleanup_tree,
                    )
                    .await
                    .map_err(read_failure)?
                    .ok_or_else(|| unavailable("No matching managed worktree"))?;
                    updated.cleanup_tree = Some(tree);
                    self.settle_request(session, &mut updated, &detail).await?;
                    updated.viewer = Some(detail.review_context.viewer_id);
                    updated.link.cleanup_result = None;
                    updated.link.cleanup = value;
                } else {
                    recover_retirement(&self.git, &self.reads, session, &mut updated)
                        .await
                        .map_err(read_failure)?;
                    updated.revoke_cleanup(value);
                }
            }
        }
        self.save(session, &previous, &updated).await?;
        Ok(updated.link)
    }

    async fn merge(
        &self,
        input: GitChangeRequestMergeRequest,
    ) -> Result<ChangeRequestDetail, HandlerError> {
        let session = input.session_id;
        let request = canonical(&input.request).map_err(refusal)?;
        let checkout = self.checkout(session).await?;
        let host = links::selected_host(
            &self.git,
            checkout.folder(),
            &self.reads,
            self.damage.as_ref(),
            session,
            &request,
            true,
        )
        .await
        .map_err(refusal)?;
        self.require_owner(session).await?;
        let result = host
            .merge(
                &request,
                &input.head_commit_id,
                &input.review_context,
                input.action,
            )
            .await;
        self.requests.refresh(checkout.folder(), Some(&request));
        let detail = result.map_err(refusal)?;
        self.record_settlement(session, &request, &detail).await?;
        Ok(detail)
    }

    /// Retain a confirmed merge or stop watching a closed request.
    pub(super) async fn record_settlement(
        &self,
        session: SessionId,
        request: &ChangeRequestIdentity,
        detail: &ChangeRequestDetail,
    ) -> Result<(), HandlerError> {
        if detail.state != ChangeRequestState::Open
            && let Some(previous) = self
                .record(session, request)
                .await?
                .filter(|row| row.linked)
        {
            let mut updated = previous.clone();
            self.settle_request(session, &mut updated, detail).await?;
            if updated != previous {
                self.save(session, &previous, &updated).await?;
            }
        }
        Ok(())
    }

    /// Settle a host observation without losing the first merge or pending removal.
    /// Fails if the local outcome is still unknown.
    pub(super) async fn settle_request(
        &self,
        session: SessionId,
        record: &mut PortableLink,
        detail: &ChangeRequestDetail,
    ) -> Result<(), HandlerError> {
        record.settle(detail);
        if record.link.merged
            && record.cleanup_pending()
            && detail.state != ChangeRequestState::Merged
            && record.matches_request(detail)
        {
            record.link.cleanup_result = Some(
                held_result(
                    &self.git,
                    &self.reads,
                    session,
                    record,
                    "Worktree kept · Couldn't confirm the merge",
                )
                .await
                .map_err(read_failure)?,
            );
        }
        Ok(())
    }
}

// Watch and cleanup consent follow changes to the same request, including new commits.
fn confirm_request(
    record: &mut PortableLink,
    detail: &ChangeRequestDetail,
    expected: &ReviewContext,
) -> Result<(), HandlerError> {
    if expected.viewer_id != detail.review_context.viewer_id {
        return Err(unavailable("Account changed · Reload the request"));
    }
    if expected.request_id != detail.review_context.request_id {
        return Err(unavailable("Request changed · Reload the request"));
    }
    if !record.bind_request(detail) {
        return Err(unavailable("Request changed · Unlink before linking again"));
    }
    Ok(())
}

/// Check the host, request number and URL together at the IPC boundary.
pub(super) fn canonical(
    request: &ChangeRequestIdentity,
) -> Result<ChangeRequestIdentity, HostingError> {
    links::identify(&request.url, request.number).and_then(|id| {
        if id.host_kind == request.host_kind {
            Ok(id)
        } else {
            Err(HostingError::Refused)
        }
    })
}
