//! Workspace and mount events: the one seam every workspace state transition appends its event
//! through, for `workspace.preparing`, `workspace.prepared`, `workspace.rootLost` and
//! `workspace.archived` (which also names the mount whose detach caused it), the
//! `repoMount.health.changed` a session on a mount hears when the mount's health changes, and the
//! notices for a rebuilt worktree and captures a project move left behind.
//!
//! No caller gives a state: each event sets the one state it names, so a `workspace.prepared`
//! carrying `archived` cannot be written.

use std::sync::Arc;

use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::repo::mount::{
    LifecycleActor, RepoMountHealth, RepoMountHealthChangedPayload, RepoMountId,
    WorkspaceDestination, WorkspaceId, WorkspaceLifecyclePayload, WorkspaceState,
};
use sidekicks_contracts::session::controls::events::{SessionNotice, SessionNoticePostedPayload};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::statement::{StatementResult, WriteStatement};
use sidekicks_store::events::log_service::{EventLogAppendReceipt, EventLogService};
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventEmitError, SessionEventLinkage,
};
use sidekicks_store::events::session::version::SESSION_EVENT_VERSION;
use tokio_util::sync::CancellationToken;

/// What every workspace event names: the session whose log takes it, the workspace, the mount when
/// the event names one, and who acted.
#[derive(Clone, Debug)]
pub(crate) struct EmitWorkspaceEventInput {
    /// The session whose log takes the event, written into both envelope and payload.
    pub(crate) session_id: SessionId,
    /// The workspace the event is about.
    pub(crate) workspace_id: WorkspaceId,
    /// The workspace's mount, set on `workspace.preparing` and on a detach's `workspace.archived`,
    /// so a reader knowing only the mount can place the event.
    pub(crate) repo_mount_id: Option<RepoMountId>,
    /// The person's or agent's id that acted; `None` when the daemon did.
    pub(crate) actor: Option<LifecycleActor>,
}

/// Appends workspace lifecycle events, mount health and notices for the sessions affected.
pub struct WorkspaceEventEmitter {
    appender: SessionEventAppender,
}

/// The workspace lifecycle events, each naming the one state its workspace is in after it.
#[derive(Clone, Copy, Debug)]
enum WorkspaceTransition<'a> {
    Preparing,
    Prepared(Option<&'a WorkspaceDestination>),
    RootLost,
    Archived,
}

impl WorkspaceEventEmitter {
    /// An emitter appending to `event_log` at the session events' envelope version.
    pub fn new(event_log: Arc<EventLogService>) -> Self {
        Self {
            appender: SessionEventAppender::new(event_log, SESSION_EVENT_VERSION.clone()),
        }
    }

    /// Appends `workspace.preparing`: the workspace's preparation began. Fails as
    /// [`SessionEventEmitError`] says.
    pub(crate) async fn emit_workspace_preparing(
        &self,
        input: EmitWorkspaceEventInput,
        linkage: SessionEventLinkage,
    ) -> Result<EventLogAppendReceipt, SessionEventEmitError> {
        self.append_workspace_event(WorkspaceTransition::Preparing, input, linkage)
            .await
    }

    /// Appends `workspace.prepared`: the workspace is ready for runs. Fails as
    /// [`SessionEventEmitError`] says.
    pub(crate) async fn emit_workspace_prepared(
        &self,
        input: EmitWorkspaceEventInput,
        moved_to: Option<&WorkspaceDestination>,
        linkage: SessionEventLinkage,
    ) -> Result<EventLogAppendReceipt, SessionEventEmitError> {
        self.append_workspace_event(WorkspaceTransition::Prepared(moved_to), input, linkage)
            .await
    }

    /// Appends `workspace.rootLost`: the workspace's working root became unavailable, and it needs
    /// preparing again before further use. Fails as [`SessionEventEmitError`] says.
    pub(crate) async fn emit_workspace_root_lost(
        &self,
        input: EmitWorkspaceEventInput,
        linkage: SessionEventLinkage,
    ) -> Result<EventLogAppendReceipt, SessionEventEmitError> {
        self.append_workspace_event(WorkspaceTransition::RootLost, input, linkage)
            .await
    }

    /// Appends `workspace.archived`: the workspace reached its terminal state; the input names the
    /// mount when the archival is a detach's. Fails as [`SessionEventEmitError`] says.
    pub(crate) async fn emit_workspace_archived(
        &self,
        input: EmitWorkspaceEventInput,
        linkage: SessionEventLinkage,
    ) -> Result<EventLogAppendReceipt, SessionEventEmitError> {
        self.append_workspace_event(WorkspaceTransition::Archived, input, linkage)
            .await
    }

    /// Appends `repoMount.health.changed` on `session_id`'s log: the mount `repo_mount_id` now
    /// reads `health`, naming
    /// `replaced_repo_mount_id` when a re-attach or a move ended that mount to make this one or,
    /// for a session that never heard of that one, when it is the nearest earlier one whose health
    /// the session heard; none for a session that was on none of them. The payload names no
    /// session, so it is given beside it. Fails as [`SessionEventEmitError`] says.
    pub(crate) async fn emit_mount_health_changed(
        &self,
        session_id: SessionId,
        repo_mount_id: RepoMountId,
        health: RepoMountHealth,
        replaced_repo_mount_id: Option<RepoMountId>,
        linkage: SessionEventLinkage,
    ) -> Result<EventLogAppendReceipt, SessionEventEmitError> {
        let event = SessionEvent::RepoMountHealthChanged(RepoMountHealthChangedPayload {
            repo_mount_id,
            health,
            replaced_repo_mount_id,
        });
        let draft = SessionEventDraft::of_session(session_id, &event)?;
        Ok(self.appender.append(draft, linkage).await?)
    }

    /// Commits a project move and one notice for each session that moved. The move's guards
    /// and its readback travel in the first notice's prelude.
    pub(crate) async fn emit_captures_left_behind(
        &self,
        sessions: &[SessionId],
        path: &FilesystemPath,
        mut statements: Vec<WriteStatement>,
        mut cancellation: Option<&CancellationToken>,
    ) -> Result<Vec<StatementResult>, SessionEventEmitError> {
        let mut notices = Vec::with_capacity(sessions.len());
        for &session_id in sessions {
            let event = SessionEvent::SessionNoticePosted(SessionNoticePostedPayload::Notice(
                SessionNotice::CapturesLeftBehind {
                    session_id,
                    path: path.clone(),
                },
            ));
            let draft = SessionEventDraft::of_session(session_id, &event)?;
            notices.push((
                draft,
                SessionEventLinkage {
                    cancel_before_queue: cancellation.take().cloned().map(Into::into),
                    transactional_prelude: std::mem::take(&mut statements),
                    ..SessionEventLinkage::default()
                },
            ));
        }
        let receipts = self.appender.append_together(notices).await?;
        Ok(receipts
            .into_iter()
            .next()
            .expect("the move has at least one session to notify")
            .prelude_results)
    }

    /// Commits the rebuild notice and workspace adoption together. A run-owned
    /// workspace emits only the notice. Fails if either append or its guards fail.
    pub(crate) async fn emit_rebuilt_workspace(
        &self,
        input: EmitWorkspaceEventInput,
        is_run_owned: bool,
        branch: GitRefName,
        linkage: SessionEventLinkage,
    ) -> Result<(), SessionEventEmitError> {
        let session_id = input.session_id;
        let event = SessionEvent::SessionNoticePosted(SessionNoticePostedPayload::Notice(
            SessionNotice::WorktreeRebuilt { session_id, branch },
        ));
        let notice = SessionEventDraft::of_session(session_id, &event)?;
        if is_run_owned {
            self.appender.append(notice, linkage).await?;
        } else {
            let prepared = workspace_draft(WorkspaceTransition::Prepared(None), input)?;
            self.appender
                .append_together(vec![
                    (prepared, linkage),
                    (notice, SessionEventLinkage::default()),
                ])
                .await?;
        }
        Ok(())
    }

    async fn append_workspace_event(
        &self,
        transition: WorkspaceTransition<'_>,
        input: EmitWorkspaceEventInput,
        linkage: SessionEventLinkage,
    ) -> Result<EventLogAppendReceipt, SessionEventEmitError> {
        let draft = workspace_draft(transition, input)?;
        Ok(self.appender.append(draft, linkage).await?)
    }
}

/// The initial event for a binding written in the same transaction as its session.
/// A transfer has already completed its preparation.
pub(crate) fn binding_draft(
    prepared: bool,
    input: EmitWorkspaceEventInput,
) -> Result<SessionEventDraft, SessionEventEmitError> {
    workspace_draft(
        if prepared {
            WorkspaceTransition::Prepared(None)
        } else {
            WorkspaceTransition::Preparing
        },
        input,
    )
}

fn workspace_draft(
    transition: WorkspaceTransition<'_>,
    input: EmitWorkspaceEventInput,
) -> Result<SessionEventDraft, SessionEventEmitError> {
    let payload = WorkspaceLifecyclePayload {
        moved_to: match transition {
            WorkspaceTransition::Prepared(destination) => destination.cloned(),
            WorkspaceTransition::Preparing
            | WorkspaceTransition::RootLost
            | WorkspaceTransition::Archived => None,
        },
        session_id: input.session_id,
        repo_mount_id: input.repo_mount_id,
        workspace_id: Some(input.workspace_id),
        worktree_id: None,
        state: transition.state(),
        // Written as `null` when the daemon acted.
        actor: Some(input.actor),
    };
    Ok(SessionEventDraft::new(payload, transition.event())?)
}

impl WorkspaceTransition<'_> {
    fn state(self) -> WorkspaceState {
        match self {
            Self::Preparing => WorkspaceState::Preparing,
            Self::Prepared(_) => WorkspaceState::Ready,
            Self::RootLost => WorkspaceState::RootLost,
            Self::Archived => WorkspaceState::Archived,
        }
    }

    fn event(self) -> fn(WorkspaceLifecyclePayload) -> SessionEvent {
        match self {
            Self::Preparing => SessionEvent::WorkspacePreparing,
            Self::Prepared(_) => SessionEvent::WorkspacePrepared,
            Self::RootLost => SessionEvent::WorkspaceRootLost,
            Self::Archived => SessionEvent::WorkspaceArchived,
        }
    }
}
