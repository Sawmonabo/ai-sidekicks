//! The steps a session takes from `provisioning` to `active`: the bind in the folder its create
//! recorded, or at its mount's root once that folder is no longer a live tree of the mount, the
//! draft choices or the provider defaults, and `session.activated`. A create runs them at once;
//! a project's clone runs them for the sessions made while it cloned; the person's unarchive runs
//! them for a session archived before its create finished; the daemon's start runs them for every
//! session a stop left provisioning, after removing the workspace of each chat whose create
//! stopped before the chat was born. The clone and the start then hand each hand-off whose seed no
//! run has taken, the clone only its project's, to the seeding port. A session a hand-off names is
//! finished only by its hand-off's finish, which shares the bind and the activation.

use std::borrow::Cow;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::{OptionalExtension, named_params};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::AgentProviderBinding;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::plan::PlanHandOffStep;
use sidekicks_contracts::project::{ProjectId, ProjectState};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::repo::mount::{ExecutionMode, RepoMountId, RepoMountState};
use sidekicks_contracts::repo::workspace::WorkspaceBindRequest;
use sidekicks_contracts::session::controls::events::{
    ProviderWarningSource, SessionNotice, SessionNoticePostedPayload,
};
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::session::directory::SessionRequestHead;
use sidekicks_contracts::session::events::SessionLifecycleChangePayload;
use sidekicks_contracts::session::groups::SessionGroupId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::id::{ClientUuid, UuidText};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_provider::driver::session_control::permission_level_not_offered;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::settle_all::settle_all;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, place_value, text_binding,
};
use sidekicks_store::database::stored_column::{closed_word, place_column, text_column};
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_workspace::clone::service::CloneAttachedListener;
use sidekicks_workspace::git::links::{self, PortableLink};
use sidekicks_workspace::schema::MountOrigin;
use sidekicks_workspace::service::WorkspaceServiceError;

use super::destination::{StartChoice, StartTarget};
use crate::changes::UnarchivedCreateListener;
use crate::console_state::session_mode_change_statement;
use crate::create::hand_off::{HandOffFolder, HandOffStepFailure, SessionHandOff};
use crate::create::{SessionCreateError, SessionCreation, project_folder_not_attached};
use crate::groups::store::session_group_placement_statement;
use crate::permission_level::{SessionPermission, permission_level_change_statement};

// `session.activated`'s first statement, which holds only while the session is still provisioning,
// so a session archived or closed meanwhile is never set active.
const PROVISIONING_GUARD_INDEX: usize = 0;

// The sessions left provisioning with the key that made each, those of one project when
// `@projectId` names it.
static SELECT_PROVISIONING_CREATES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT request.client_idempotency_key, request.session_id
   FROM session_create_requests AS request
   JOIN sessions AS session ON session.id = request.session_id
  WHERE session.state = '{provisioning}'
    AND (@projectId IS NULL OR request.project_id = @projectId)
  ORDER BY request.session_id",
        provisioning = <&'static str>::from(SessionState::Provisioning),
    )
});

// The mount a session binds to: the one managed folder a chat holds, made for it or handed to it
// by a plan, or its project's attached mount, which a project still cloning has not yet.
static SELECT_SESSION_MOUNT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, canonical_root, local_path,
          COALESCE(place, (SELECT place FROM projects WHERE id = @projectId)) AS mount_place
   FROM repo_mounts
  WHERE state = '{attached}'
    AND CASE WHEN @projectId IS NULL
             THEN id IN (SELECT repo_mount_id FROM current_managed_folders
                          WHERE session_id = @sessionId)
             ELSE origin = '{attached_origin}' AND project_id = @projectId END",
        attached = <&'static str>::from(RepoMountState::Attached),
        attached_origin = <&'static str>::from(MountOrigin::Attached),
    )
});

static PROVISIONING_GUARD_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM sessions WHERE id = @sessionId AND state = '{}'",
        <&'static str>::from(SessionState::Provisioning)
    )
});

const SELECT_SESSION_STATE_SQL: &str = "SELECT state FROM sessions WHERE id = @sessionId";

// A session's state, with whether a hand-off names it.
const SELECT_FINISH_STATE_SQL: &str = "SELECT state,
        EXISTS (SELECT 1 FROM session_hand_offs WHERE session_id = @sessionId)
   FROM sessions WHERE id = @sessionId";

static SELECT_PROJECT_CLONING_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT EXISTS (SELECT 1 FROM projects WHERE id = @projectId AND state = '{}')",
        <&'static str>::from(ProjectState::Cloning)
    )
});

fn is_project_cloning(
    reader: &rusqlite::Connection,
    project_id: &ProjectId,
) -> rusqlite::Result<bool> {
    reader
        .prepare_cached(&SELECT_PROJECT_CLONING_SQL)?
        .query_row(
            named_params! { "@projectId": project_id.text().as_str() },
            |row| row.get(0),
        )
}

// Holds for a session whose create never wrote `session.created`: it has no directory row, no
// recorded create and no event, each of which that write leaves.
fn never_born_sql(session_id_sql: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM sessions WHERE id = {session_id_sql})
     AND NOT EXISTS (SELECT 1 FROM session_create_requests WHERE session_id = {session_id_sql})
     AND NOT EXISTS (SELECT 1 FROM session_events WHERE session_id = {session_id_sql})
     AND NOT EXISTS (SELECT 1 FROM session_transfers WHERE incoming = 1
                       AND destination_session_id = {session_id_sql}
                       AND phase NOT IN ('complete','failed','canceled'))"
    )
}

// The chats whose managed workspace was made but whose create stopped before the chat was born,
// and which no other chat holds. No hold can appear before the removal: a handed-off hold needs
// its planning chat's `sessions` row, which a chat never born lacks.
static SELECT_UNBORN_CHATS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT mount.managed_session_id, mount.place FROM repo_mounts AS mount
  WHERE mount.origin = '{managed}' AND {}
    AND EXISTS (SELECT 1 FROM current_managed_folders AS founding
                 WHERE founding.repo_mount_id = mount.id
                   AND founding.session_id = mount.managed_session_id)
    AND NOT EXISTS (SELECT 1 FROM managed_folder_holds AS hold
                     WHERE hold.repo_mount_id = mount.id
                       AND hold.session_id <> mount.managed_session_id)
  ORDER BY mount.managed_session_id",
        never_born_sql("mount.managed_session_id"),
        managed = <&'static str>::from(MountOrigin::Managed),
    )
});

static SELECT_SESSION_NEVER_BORN_SQL: LazyLock<String> =
    LazyLock::new(|| format!("SELECT {}", never_born_sql("@sessionId")));

const SELECT_CREATE_KEY_SQL: &str =
    "SELECT client_idempotency_key FROM session_create_requests WHERE session_id = @sessionId";

/// Draft the guarded activation so imports can commit their history in the same write.
pub(super) fn activation_events(
    session_id: SessionId,
    group_id: Option<&SessionGroupId>,
    level: SessionPermission,
    mode: SessionMode,
    provider_warning: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
) -> Result<Vec<(SessionEventDraft, SessionEventLinkage)>, SessionCreateError> {
    let activated_at = WireInstant::now();
    let mut transactional_prelude = vec![WriteStatement {
        sql: Cow::Borrowed(PROVISIONING_GUARD_SQL.as_str()),
        bindings: StatementBindings::Named(vec![text_binding(
            "@sessionId",
            session_id.text().as_str(),
        )]),
        expected_row_count: Some(1),
    }];
    // A group removed since the create took its sessions out with it, so a placement that
    // matches no group leaves this one out too.
    if let Some(group_id) = group_id {
        let mut placement = session_group_placement_statement(&session_id, group_id);
        placement.expected_row_count = None;
        transactional_prelude.push(placement);
    }
    transactional_prelude.push(permission_level_change_statement(&session_id, level));
    transactional_prelude.push(session_mode_change_statement(
        &session_id,
        mode,
        activated_at.as_str(),
    ));
    // A reply may be lost after activation. Keep the original defaults next to the
    // explicit choices so a later send cannot mistake another window's edits for them.
    transactional_prelude.push(WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE session_create_requests
                    SET opening_level = NULLIF(@effective, COALESCE(permission_level, @level)),
                        permission_level = COALESCE(permission_level, @level),
                        session_mode = COALESCE(session_mode, @mode)
                  WHERE session_id = @sessionId",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            text_binding("@effective", <&'static str>::from(level.effective)),
            text_binding("@level", <&'static str>::from(level.requested)),
            text_binding("@mode", <&'static str>::from(mode)),
        ]),
        expected_row_count: Some(1),
    });
    let draft = SessionEventDraft::of_session(
        session_id,
        &SessionEvent::SessionActivated(SessionLifecycleChangePayload {
            session_id,
            previous_state: Some(SessionState::Provisioning),
            new_state: SessionState::Active,
            actor: None,
        }),
    )?;
    // The activation and its prelude come first, so the guard keeps its index in the write.
    let mut appends = vec![(
        draft,
        SessionEventLinkage {
            occurred_at: Some(activated_at.clone()),
            transactional_prelude,
            ..SessionEventLinkage::default()
        },
    )];
    if let Some(text) = provider_warning {
        let notice = SessionNotice::ProviderWarning {
            session_id,
            source: ProviderWarningSource::Warning,
            text: Some(text),
            details: None,
        };
        appends.push((
            SessionEventDraft::of_session(
                session_id,
                &SessionEvent::SessionNoticePosted(SessionNoticePostedPayload::Notice(notice)),
            )?,
            SessionEventLinkage {
                occurred_at: Some(activated_at),
                ..SessionEventLinkage::default()
            },
        ));
    }
    Ok(appends)
}

/// A session a create made, with what its finish binds and starts it on.
pub(crate) struct SessionToFinish {
    /// The session.
    pub(crate) session_id: SessionId,
    /// Its project, `None` for a chat.
    pub(crate) project_id: Option<ProjectId>,
    /// Where in the mount it works.
    pub(crate) execution_mode: ExecutionMode,
    /// The reviewed revision to link when activation commits.
    pub(crate) request_head: Option<Box<SessionRequestHead>>,
    /// The group of its project it asked for.
    pub(crate) group_id: Option<SessionGroupId>,
    /// The draft's access choice, if set before its first send.
    pub(crate) permission_level: Option<PermissionLevel>,
    /// The draft's mode choice, if set before its first send.
    pub(crate) session_mode: Option<SessionMode>,
    /// Its lead.
    pub(crate) agent_id: AgentId,
    /// The binding its lead was born on.
    pub(crate) lead: AgentProviderBinding,
    /// The account its lead was born on.
    pub(crate) provider_account_id: ProviderAccountId,
    /// Where in the mount it works, `None` at the mount's root.
    pub(crate) directory: Option<FilesystemPath>,
    /// Whether falling back to the mount's root would put the session on the wrong checkout.
    pub(crate) directory_required: bool,
}

/// One session a stopped create's finish, or one chat workspace's removal, could not complete.
#[derive(Debug, thiserror::Error)]
#[error("session {session_id}'s stopped create could not be finished")]
pub struct SessionFinishFailure {
    /// The session.
    pub session_id: SessionId,
    /// Why.
    #[source]
    pub failure: Box<SessionCreateError>,
}

// The mount that a fresh session will bind, even if its planning session
// no longer has a live workspace.
pub(super) struct SessionMount {
    pub(super) id: RepoMountId,
    pub(super) root: PathBuf,
    local_path: PathBuf,
    pub(super) place: Option<Place>,
}

impl SessionMount {
    // Only an attachment made at the main root itself proves that its
    // implicit checkout is the planning folder without another admission.
    pub(super) fn names_default(&self, directory: &Path) -> bool {
        self.local_path.as_os_str() == self.root.as_os_str()
            && self.root.as_os_str() == directory.as_os_str()
    }

    pub(super) fn guard(
        &self,
        session_id: SessionId,
        project_id: Option<ProjectId>,
    ) -> WriteStatement {
        static SQL: LazyLock<String> = LazyLock::new(|| {
            format!(
                "SELECT 1 FROM ({}) WHERE id = @mountId
                   AND canonical_root = @root AND local_path = @local AND mount_place IS @place",
                *SELECT_SESSION_MOUNT_SQL
            )
        });
        let project = project_id.map(|id| id.text());
        WriteStatement {
            sql: Cow::Borrowed(&SQL),
            bindings: StatementBindings::Named(vec![
                nullable_text_binding("@projectId", project.as_ref().map(UuidText::as_str)),
                text_binding("@sessionId", session_id.text().as_str()),
                text_binding("@mountId", self.id.text().as_str()),
                text_binding("@root", &self.root.to_string_lossy()),
                text_binding("@local", &self.local_path.to_string_lossy()),
                (Cow::Borrowed("@place"), place_value(self.place.as_ref())),
            ]),
            expected_row_count: Some(1),
        }
    }
}

impl SessionHandOff {
    /// Holds while this hand-off can still publish its copies and activate the session.
    /// A finish can outlive its plan lock. Unarchiving a withdrawn session can put it
    /// back in provisioning without the original hand-off.
    pub fn provisioning_guard(&self) -> WriteStatement {
        WriteStatement {
            sql: Cow::Borrowed(
                "SELECT 1 FROM session_hand_offs AS h JOIN sessions AS s ON s.id = h.session_id
                  WHERE h.session_id = @sessionId AND h.plan_id = @planId
                    AND h.planning_session_id = @planning AND h.permission_level = @level
                    AND h.end_requested = 0 AND h.seed_queued = 0 AND s.state = @provisioning",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", self.session_id.text().as_str()),
                text_binding("@planId", self.plan_id.text().as_str()),
                text_binding("@planning", self.planning_session_id.text().as_str()),
                text_binding("@level", self.permission_level.into()),
                text_binding("@provisioning", SessionState::Provisioning.into()),
            ]),
            expected_row_count: Some(1),
        }
    }
}

// Only a directory outside the live trees allows a bind at the mount root.
fn optional_folder_gone(error: &WorkspaceServiceError) -> bool {
    matches!(error, WorkspaceServiceError::Refused(refusal)
        if refusal.code == RefusalCode::RepoMountOutsideTrustEnvelope)
}

impl SessionCreation {
    /// Finishes what a stop left of the creates: the managed workspace of each chat never born is
    /// removed with its mount, but for one whose create runs now, then every session left
    /// `provisioning` is finished as a retry of its create would, but for one a hand-off names,
    /// and every hand-off whose seed no run has taken is handed to the seeding port's
    /// `finish_hand_off`, holding no key, so the port takes the plan's lock before the key. Every
    /// one is tried, and the failures are answered together as [`SessionCreateError::Finish`], a
    /// port unset or failing as [`SessionCreateError::HandOffSeeding`]; what failed is left for
    /// the next start or a retry of its create.
    pub async fn finish_stopped_creates(&self) -> Result<(), SessionCreateError> {
        let mut outcomes = Vec::new();
        for (session_id, place) in self.read_unborn_chats().await? {
            outcomes.push(
                self.remove_unborn_chat_workspace(session_id, place.as_ref())
                    .await
                    .map_err(|failure| finish_failure(session_id, failure)),
            );
        }
        outcomes.extend(self.retire_unclaimed_workflows().await?);
        outcomes.extend(self.finish_each_provisioning(None).await?);
        outcomes.extend(self.hand_unseeded_hand_offs_to_port(None).await?);
        settle_all(outcomes, "finishing the creates a stop left part way")?;
        Ok(())
    }

    /// The bind and the activation of a session left provisioning, answering the state it reads
    /// after: `provisioning`, with nothing done, while its project is still cloning or while a
    /// hand-off names it, which only the hand-off's finish binds and activates; `active` once
    /// activated; and as it reads now when it left `provisioning` meanwhile, an archive among
    /// them, which nothing binds or activates. Runs while its create's key is held, which it never
    /// takes. Fails with [`SessionCreateError::ChatWithoutMount`] for a chat holding no managed
    /// folder, refuses `repoMount.notFound` for a project with no attached folder,
    /// `agent.providerAxisInvalid` for a lead whose provider no driver answers now and
    /// `session.notFound` for a session purged meanwhile, and fails as the bind, the starting
    /// level's read and the append fail; a provider's refusal of its own settings is no failure,
    /// the session starting at the level the driver answers with the provider's words.
    pub(crate) async fn finish(
        &self,
        session: &SessionToFinish,
    ) -> Result<SessionState, SessionCreateError> {
        let (state, is_handed_off) = self.read_finish_state(session.session_id).await?;
        // A session that left provisioning meanwhile is answered as it reads, and one a hand-off
        // names reads `provisioning`, both with nothing bound.
        if state != SessionState::Provisioning || is_handed_off {
            return Ok(state);
        }
        self.finish_at_starting_level(session)
            .await
            .map_err(|failed| failed.failure)
    }

    /// The bind and the activation at the draft choices or the provider defaults,
    /// with the driver's provider warning posted once in the activation's write where it answers
    /// one, of a session no hand-off names or whose hand-off ended, answering as [`Self::finish`]
    /// does once its state is read. Binding fails at [`PlanHandOffStep::Bind`].
    /// The starting read and the append fail at
    /// [`PlanHandOffStep::Activation`].
    pub(super) async fn finish_at_starting_level(
        &self,
        session: &SessionToFinish,
    ) -> Result<SessionState, HandOffStepFailure> {
        if !self
            .bind_session(session)
            .await
            .map_err(failed_at(PlanHandOffStep::Bind))?
        {
            return Ok(SessionState::Provisioning);
        }
        self.activate_at_level(session, None, session.session_mode)
            .await
            .map_err(failed_at(PlanHandOffStep::Activation))
    }

    /// Resolve the payer after binding, including a create delayed by a clone.
    /// A hand-off requires the exact approved level on the current destination.
    /// Fails if the selection changes or the driver or guarded activation fails.
    pub(super) async fn activate_at_level(
        &self,
        session: &SessionToFinish,
        hand_off: Option<&SessionHandOff>,
        mode: Option<SessionMode>,
    ) -> Result<SessionState, SessionCreateError> {
        let id = session.session_id;
        let exact = hand_off.map(|record| record.permission_level);
        let mut retried = false;
        loop {
            let choice = match exact {
                Some(level) => StartChoice::HandOff(level),
                None => StartChoice::Draft(session.permission_level),
            };
            let mut target = self
                .reads
                .read(ReadLength::Short, move |reader| {
                    let snapshot = reader.unchecked_transaction()?;
                    let bound = session_read_bound(|_| None, &id, None);
                    StartTarget::read(&snapshot, id, bound, choice)
                })
                .await?;
            let lead = &target.lead;
            let requested = exact.or(session.permission_level);
            if lead.agent_id != session.agent_id
                || lead.binding != session.lead
                || lead
                    .binding
                    .provider_account_id
                    .as_ref()
                    .is_some_and(|pin| *pin != session.provider_account_id)
            {
                return Err(permission_level_not_offered(
                    requested.unwrap_or(PermissionLevel::Ask),
                )
                .into());
            }
            let (starting, permission) = target.check(self).await?;
            if let Some(record) = hand_off {
                target.guards.push(record.provisioning_guard());
            }
            let result = self
                .activate(
                    session,
                    permission,
                    mode.unwrap_or(starting.session_mode),
                    starting.provider_warning,
                    target.guards,
                )
                .await;
            if exact.is_none()
                && !retried
                && let Err(SessionCreateError::Append(error)) = &result
                && error.refused_statement_index().is_some()
            {
                retried = true;
                continue;
            }
            return result;
        }
    }

    /// Resolve the same optional checkout as bind before reading a provider's
    /// personal settings. Fails if the workspace service refuses the checkout.
    pub(super) async fn hand_off_folder(
        &self,
        selected: SessionMount,
        directory: &mut Option<PathBuf>,
    ) -> Result<HandOffFolder, SessionCreateError> {
        let mount = selected.id;
        let path = match self
            .workspaces
            .check_binding(mount, directory.as_deref())
            .await
        {
            Ok(path) => path,
            Err(error) if directory.is_some() && optional_folder_gone(&error) => {
                *directory = None;
                self.workspaces.check_binding(mount, None).await?
            }
            Err(error) => return Err(error.into()),
        };
        Ok(HandOffFolder {
            mount,
            place: selected.place,
            path,
        })
    }

    /// Binds the session in the folder its create recorded, or at its mount's root when it
    /// recorded none or the bind refuses an optional folder `repoMount.outsideTrustEnvelope`, as it
    /// refuses a folder no longer a live tree of the mount. Returns false only
    /// while the project is still cloning. Fails with
    /// [`SessionCreateError::ChatWithoutMount`] for a chat holding no managed folder, refuses
    /// `repoMount.notFound` for a project with no attached folder, and fails as the bind does, a
    /// folder whose read timed out among them.
    pub(super) async fn bind_session(
        &self,
        session: &SessionToFinish,
    ) -> Result<bool, SessionCreateError> {
        let session_id = session.session_id;
        let project_id = session.project_id;
        let Some(SessionMount {
            id: repo_mount_id, ..
        }) = self.read_session_mount(session_id, project_id).await?
        else {
            return match project_id {
                None => Err(SessionCreateError::ChatWithoutMount { session_id }),
                Some(project_id) if self.is_project_cloning(project_id).await? => Ok(false),
                Some(project_id) => Err(project_folder_not_attached(project_id).into()),
            };
        };
        let mut request = WorkspaceBindRequest {
            session_id,
            repo_mount_id,
            execution_mode: session.execution_mode,
            directory: session.directory.clone(),
        };
        match self.workspaces.bind(&request).await {
            Ok(_) => {}
            Err(error)
                if request.directory.is_some()
                    && !session.directory_required
                    && optional_folder_gone(&error) =>
            {
                request.directory = None;
                self.workspaces.bind(&request).await?;
            }
            Err(error) => return Err(error.into()),
        }
        Ok(true)
    }

    /// Sets the session active at `level` and `mode`, placed in the group it asked for, with
    /// `session.activated`, and after it in the same write `provider_warning` as the session's
    /// provider warning where there is one, answering `active`, or the state it reads when it left
    /// `provisioning` meanwhile, with nothing written. Fails as the append fails, and refuses
    /// `session.notFound` for a session purged.
    async fn activate(
        &self,
        session: &SessionToFinish,
        level: SessionPermission,
        mode: SessionMode,
        provider_warning: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
        guards: Vec<WriteStatement>,
    ) -> Result<SessionState, SessionCreateError> {
        let session_id = session.session_id;
        let mut appends = activation_events(
            session_id,
            session.group_id.as_ref(),
            level,
            mode,
            provider_warning,
        )?;
        appends[0].1.transactional_prelude.extend(guards);
        if let Some(head) = &session.request_head {
            let mut link = PortableLink::new(head.request.clone());
            link.request_id = Some(head.review_context.request_id.clone());
            appends[0]
                .1
                .transactional_prelude
                .push(links::ensure(session_id, &link));
        }
        #[cfg(test)]
        self.activated_append_pause.pass().await;
        let appended = self.appender.append_together(appends).await;
        match appended {
            Ok(_) => Ok(SessionState::Active),
            // The session already left provisioning, so there is nothing to activate.
            Err(error) if error.refused_statement_index() == Some(PROVISIONING_GUARD_INDEX) => {
                self.read_session_state(session_id).await
            }
            Err(error) => Err(SessionCreateError::Append(error)),
        }
    }

    async fn read_session_state(
        &self,
        session_id: SessionId,
    ) -> Result<SessionState, SessionCreateError> {
        let state = self
            .reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, SessionCreateError>(
                    connection
                        .prepare_cached(SELECT_SESSION_STATE_SQL)?
                        .query_row(
                            named_params! { "@sessionId": session_id.text().as_str() },
                            |row| text_column(row, 0, closed_word),
                        )
                        .optional()?,
                )
            })
            .await?;
        state.ok_or_else(|| session_not_found(&session_id).into())
    }

    // The session's state, with whether a hand-off names it.
    async fn read_finish_state(
        &self,
        session_id: SessionId,
    ) -> Result<(SessionState, bool), SessionCreateError> {
        let state = self
            .reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, SessionCreateError>(
                    connection
                        .prepare_cached(SELECT_FINISH_STATE_SQL)?
                        .query_row(
                            named_params! { "@sessionId": session_id.text().as_str() },
                            |row| Ok((text_column(row, 0, closed_word)?, row.get::<_, bool>(1)?)),
                        )
                        .optional()?,
                )
            })
            .await?;
        state.ok_or_else(|| session_not_found(&session_id).into())
    }

    // Finishes each session left provisioning, `project_id`'s alone when given, each under its
    // key as a retry would, answering each one's outcome.
    async fn finish_each_provisioning(
        &self,
        project_id: Option<ProjectId>,
    ) -> Result<Vec<Result<(), SessionFinishFailure>>, SessionCreateError> {
        let mut outcomes = Vec::new();
        for (key, session_id) in self.read_provisioning_creates(project_id).await? {
            let finished = self.finish_recorded_key(key).await;
            outcomes.push(finished.map_err(|failure| finish_failure(session_id, failure)));
        }
        Ok(outcomes)
    }

    // Finishes the session `key` made when it still reads provisioning under the key's hold.
    async fn finish_recorded_key(&self, key: ClientUuid) -> Result<(), SessionCreateError> {
        let _hold = self.key_lock.acquire(key.clone()).await;
        if let Some(recorded) = self.read_recorded(key).await?
            && recorded.state == SessionState::Provisioning
        {
            self.finish(&recorded.session).await?;
        }
        Ok(())
    }

    // A chat counts as being created from before its workspace is made until its
    // `session.created` write settles, and is checked as born again just before the removal.
    async fn remove_unborn_chat_workspace(
        &self,
        session_id: SessionId,
        place: Option<&Place>,
    ) -> Result<(), SessionCreateError> {
        if lock(&self.chats_being_created).contains(&session_id)
            || !self.is_never_born(session_id).await?
        {
            return Ok(());
        }
        self.managed_workspaces.delete(session_id, place).await?;
        Ok(())
    }

    // The key the session's create was recorded under, `None` for a session no create recorded.
    async fn read_create_key(
        &self,
        session_id: SessionId,
    ) -> Result<Option<ClientUuid>, SessionCreateError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(SELECT_CREATE_KEY_SQL)?
                    .query_row(
                        named_params! { "@sessionId": session_id.text().as_str() },
                        |row| text_column(row, 0, ClientUuid::new),
                    )
                    .optional()?)
            })
            .await
    }

    async fn read_provisioning_creates(
        &self,
        project_id: Option<ProjectId>,
    ) -> Result<Vec<(ClientUuid, SessionId)>, SessionCreateError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                let project = project_id.map(|project_id| project_id.text().as_str().to_owned());
                Ok(connection
                    .prepare_cached(&SELECT_PROVISIONING_CREATES_SQL)?
                    .query_map(named_params! { "@projectId": project }, |row| {
                        Ok((
                            text_column(row, 0, ClientUuid::new)?,
                            text_column(row, 1, |text| SessionId::new(&text))?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await
    }

    pub(super) async fn read_session_mount(
        &self,
        session_id: SessionId,
        project_id: Option<ProjectId>,
    ) -> Result<Option<SessionMount>, SessionCreateError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                let project = project_id.map(|project_id| project_id.text().as_str().to_owned());
                Ok(connection
                    .prepare_cached(&SELECT_SESSION_MOUNT_SQL)?
                    .query_row(
                        named_params! {
                            "@projectId": project,
                            "@sessionId": session_id.text().as_str(),
                        },
                        |row| {
                            Ok(SessionMount {
                                id: text_column(row, 0, |text| RepoMountId::new(&text))?,
                                root: PathBuf::from(row.get::<_, String>(1)?),
                                local_path: PathBuf::from(row.get::<_, String>(2)?),
                                place: place_column(row, 3)?,
                            })
                        },
                    )
                    .optional()?)
            })
            .await
    }

    async fn is_project_cloning(&self, project_id: ProjectId) -> Result<bool, SessionCreateError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(is_project_cloning(connection, &project_id)?)
            })
            .await
    }

    async fn read_unborn_chats(
        &self,
    ) -> Result<Vec<(SessionId, Option<Place>)>, SessionCreateError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(&SELECT_UNBORN_CHATS_SQL)?
                    .query_map([], |row| {
                        Ok((
                            text_column(row, 0, |text| SessionId::new(&text))?,
                            place_column(row, 1)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await
    }

    async fn is_never_born(&self, session_id: SessionId) -> Result<bool, SessionCreateError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(connection
                    .prepare_cached(&SELECT_SESSION_NEVER_BORN_SQL)?
                    .query_row(
                        named_params! { "@sessionId": session_id.text().as_str() },
                        |row| row.get::<_, bool>(0),
                    )?)
            })
            .await
    }
}

impl CloneAttachedListener for SessionCreation {
    /// Finishes every session made in the project while it cloned, and hands each of its
    /// hand-offs whose seed no run has taken to the seeding port, whose finish binds the fresh
    /// session now that the folder is attached; each is tried, and the failures are answered
    /// together.
    fn clone_attached(
        &self,
        project_id: ProjectId,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            let mut outcomes = self.finish_each_provisioning(Some(project_id)).await?;
            outcomes.extend(
                self.hand_unseeded_hand_offs_to_port(Some(project_id))
                    .await?,
            );
            settle_all(
                outcomes,
                "finishing the sessions made while the project cloned",
            )?;
            Ok(())
        }
        .boxed()
    }
}

impl UnarchivedCreateListener for SessionCreation {
    /// Finishes the session as a retry of its create would, under its create's key, while it
    /// still reads `provisioning`; one a hand-off names is left for its hand-off's finish. Fails
    /// as [`SessionCreation::finish`] fails.
    fn create_unarchived(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            if let Some(key) = self.read_create_key(session_id).await? {
                self.finish_recorded_key(key).await?;
            }
            Ok(())
        }
        .boxed()
    }
}

/// Names `step` as where a failure of a hand-off's finish stopped.
pub(super) fn failed_at<Failure: Into<SessionCreateError>>(
    step: PlanHandOffStep,
) -> impl FnOnce(Failure) -> HandOffStepFailure {
    move |failure| HandOffStepFailure {
        step,
        failure: failure.into(),
    }
}

/// `failure` as the failure of `session_id`'s finish.
pub(super) fn finish_failure(
    session_id: SessionId,
    failure: SessionCreateError,
) -> SessionFinishFailure {
    SessionFinishFailure {
        session_id,
        failure: Box::new(failure),
    }
}
