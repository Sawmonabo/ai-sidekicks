//! Creating a session: its lead as the request names it, on its provider's current account, bound
//! where it works. A chat's managed workspace is made before the chat exists, so a workspace that
//! cannot be made leaves no chat, and a chat that is not born takes its workspace with it; a
//! project session binds to its project's attached mount.
//!
//! - The session is born `provisioning` with `session.created`, whose write also records the
//!   request's idempotency key with where the session works, re-checks the lead's account, the
//!   project and its group, and writes a picked advisor; it reads `active` once bound.
//! - A session made in a project still cloning stays `provisioning` until the clone attaches.
//! - Creates of one key run one at a time, each whole in a task of its own: a create with a
//!   recorded key answers the session that key made, finishing it first when it was left
//!   `provisioning`.
//! - A plan handed to a fresh session births it here under the id its verdict fixed, in the
//!   planning session's project or folder, and finishes it with the seeding port's writes and the
//!   verdict's level; see [`hand_off`].

use std::borrow::Cow;
use std::collections::HashSet;
use std::error::Error;
use std::sync::{Arc, LazyLock, Mutex, Weak};

use rusqlite::types::Value;
use rusqlite::{OptionalExtension, named_params};
use serde_json::json;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::AgentProviderBinding;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::ProviderRowValues;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::project::{ProjectId, ProjectState};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::repo::mount::{ExecutionMode, RepoMountState};
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::session::directory::{
    SessionCreateRequest, SessionCreateResponse, SessionLead,
};
use sidekicks_contracts::session::events::{SessionCreatedPayload, SessionRenameOrigin};
use sidekicks_contracts::session::groups::SessionGroupId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::session::name::SESSION_NAME_MAX_LEN;
use sidekicks_contracts::wire::id::{ClientUuid, UuidText, mint_uuid_v7};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::account::resolver::{current_account_guard, select_current_account};
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::LeadBindingCheckParams;
use sidekicks_provider::driver::error_causes::ProviderAxisInvalid;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::keyed_lock::{HeldWorkEnd, KeyedLock};
use sidekicks_std::mutex_lock::lock;
#[cfg(test)]
use sidekicks_std::pause_point::PausePoint;
use sidekicks_std::settle_all::SettleFailures;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::place_column;
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventAppender, SessionEventDraft, SessionEventDraftError,
    SessionEventLinkage,
};
use sidekicks_workspace::machine_settings::MachineSettingsReader;
use sidekicks_workspace::managed::service::{ManagedWorkspaceError, ManagedWorkspaceService};
use sidekicks_workspace::repo::errors::RepoRefusal;
use sidekicks_workspace::schema::MountOrigin;
use sidekicks_workspace::service::{WorkspaceService, WorkspaceServiceError};
use tokio::sync::SetOnce;

use crate::changes::renamed_event;
use crate::console_state::INSERT_CONSOLE_STATE_SQL;
use crate::create::hand_off::HandOffSeeding;
use crate::create::provisioning::{SessionFinishFailure, SessionToFinish};

use crate::create::record::RECORD_CREATE_REQUEST_SQL;
use sidekicks_contracts::agent::definition::AgentDefinitionId;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;

mod definition;
pub mod fork;
pub mod hand_off;
pub mod import;
pub use definition::session_lead;
mod provisioning;
mod record;
mod repair;
mod workflow;

/// The statements the creation's reads keep prepared on each read connection: a recorded create,
/// the current account, a project's target, the sessions left provisioning, a session's mount,
/// whether a project clones, the unborn chats, whether one chat is unborn, a session's state, a
/// session's state with whether a hand-off names it, the key a session's create was recorded
/// under, for a hand-off's birth its record, the planning session's working folder and its
/// project, and for the start pass every hand-off and its seed's queue item. Forks also read
/// their saved result, the parent's source and its name. Unattended runs look up a workflow session.
pub const SESSION_CREATION_STATEMENT_CAPACITY: usize = 20;

// Each statement's position in `session.created`'s write: the request's record, then the account
// guard; a project session's project and folder guards and its group guard follow.
const ACCOUNT_GUARD_INDEX: usize = 1;
const PROJECT_GUARD_INDEX: usize = 2;
const FOLDER_GUARD_INDEX: usize = 3;
const GROUP_GUARD_INDEX: usize = 4;

// The project a session is made in: whether it clones, whether a folder of it is attached, and
// where it is, by its attached folder's place, else its own.
static SELECT_PROJECT_TARGET_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT project.state = '{cloning}', mount.id IS NOT NULL,
        coalesce(mount.place, project.place)
   FROM projects AS project
   LEFT JOIN repo_mounts AS mount
     ON mount.project_id = project.id AND {ATTACHED_PROJECT_MOUNT}
  WHERE project.id = @projectId
  LIMIT 1",
        cloning = <&'static str>::from(ProjectState::Cloning),
        ATTACHED_PROJECT_MOUNT = *ATTACHED_PROJECT_MOUNT_SQL,
    )
});

// A project's own attached folder, as `mount` reads it.
static ATTACHED_PROJECT_MOUNT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "mount.origin = '{attached_origin}' AND mount.state = '{attached}'",
        attached_origin = <&'static str>::from(MountOrigin::Attached),
        attached = <&'static str>::from(RepoMountState::Attached),
    )
});

// Holds only while the project a session is made in exists.
const PROJECT_GUARD_SQL: &str = "SELECT 1 FROM projects WHERE id = @projectId";

// Holds only while the project clones or has an attached folder to bind to.
static FOLDER_GUARD_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM projects AS project
  WHERE project.id = @projectId
    AND (project.state = '{cloning}'
         OR EXISTS (SELECT 1 FROM repo_mounts AS mount
                     WHERE mount.project_id = project.id AND {attached}))",
        cloning = <&'static str>::from(ProjectState::Cloning),
        attached = *ATTACHED_PROJECT_MOUNT_SQL,
    )
});

// Holds only while the group belongs to the project the session is made in.
const GROUP_GUARD_SQL: &str =
    "SELECT 1 FROM session_groups WHERE id = @groupId AND project_id = @projectId";

/// What creating a session reads, appends and binds through.
pub struct SessionCreationDeps {
    /// Records the keys of additional requests that reuse a scratch chat.
    pub writer: Arc<DatabaseWriter>,
    /// The read pool, sized with [`SESSION_CREATION_STATEMENT_CAPACITY`].
    pub reads: Arc<DatabaseReadPool>,
    /// Appends the session's `session.created` and `session.activated`.
    pub appender: Arc<SessionEventAppender>,
    /// The drivers, which name the lead and read its starting level and advisor.
    pub providers: Arc<ProviderRegistry>,
    /// Binds the session to the mount it works in.
    pub workspaces: Arc<WorkspaceService>,
    /// Makes a chat's managed workspace, and removes it when the chat is not born.
    pub managed_workspaces: Arc<ManagedWorkspaceService>,
    /// The machine's settings, whose provider rows hold the advisor the app picked.
    pub settings: Arc<dyn MachineSettingsReader>,
}

/// Creates sessions as the person asks for them, one create at a time for each idempotency key.
/// See the module doc.
pub struct SessionCreation {
    writer: Arc<DatabaseWriter>,
    scratch_sessions: KeyedLock<AgentDefinitionId>,
    workflow_sessions: KeyedLock<WorkflowDefinitionId>,
    reads: Arc<DatabaseReadPool>,
    appender: Arc<SessionEventAppender>,
    providers: Arc<ProviderRegistry>,
    workspaces: Arc<WorkspaceService>,
    managed_workspaces: Arc<ManagedWorkspaceService>,
    settings: Arc<dyn MachineSettingsReader>,
    key_lock: Arc<KeyedLock<ClientUuid>>,
    // The chats whose workspace is made or being made and whose `session.created` has not settled,
    // so the removal of unborn chats' workspaces never takes one of theirs.
    chats_being_created: Mutex<HashSet<SessionId>>,
    // The daemon's writes of a hand-off's transcript file and seed plan, and its finish of a
    // hand-off a stop left; held weakly, as the daemon's side holds the creation.
    hand_off_seeding: SetOnce<Weak<dyn HandOffSeeding>>,
    /// Where a test holds a create just before it appends `session.created`.
    #[cfg(test)]
    pub(crate) created_append_pause: PausePoint,
    /// Where a test holds a finish just before it appends `session.activated`.
    #[cfg(test)]
    pub(crate) activated_append_pause: PausePoint,
}

/// Why a create, or the finish of a session left provisioning, failed.
#[derive(Debug, thiserror::Error)]
pub enum SessionCreateError {
    /// A refusal sent with its code: `provider.unavailable`, `project.notFound`,
    /// `repoMount.notFound`, `session.group.refused` or `session.notFound`.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The lead's driver refused or failed, `agent.providerAxisInvalid` among its refusals, or the
    /// lead's provider has no account: `provider.account.notRegistered`.
    #[error(transparent)]
    Driver(#[from] DriverError),
    /// The current account changed before the saved lead was written. Resolve it again.
    #[error("the sidekick's account changed during creation")]
    LeadAccountChanged,
    /// The bind of the session to its mount was refused or failed.
    #[error(transparent)]
    Workspace(#[from] WorkspaceServiceError),
    /// The chat's managed workspace could not be made.
    #[error(transparent)]
    ManagedWorkspace(#[from] ManagedWorkspaceError),
    /// The chat was not born, and removing its managed workspace failed too.
    #[error(transparent)]
    WorkspaceNotRemoved(Box<CleanupFailures<SessionCreateError, ManagedWorkspaceError>>),
    /// The machine's settings could not be read.
    #[error("the machine's settings could not be read")]
    Settings(#[source] Box<dyn Error + Send + Sync>),
    /// The database could not be read.
    #[error("the session's create could not be read")]
    Read(#[from] DatabaseReadError),
    /// A new request key could not be recorded for the open scratch chat.
    #[error("the scratch session's create key could not be recorded")]
    Write(#[from] WriteError),
    /// A stored row could not be read into its typed facts.
    #[error("a row the session's create reads could not be read")]
    Row(#[from] rusqlite::Error),
    /// An event breaks one of its type's checks.
    #[error("the session's event could not be drafted")]
    Draft(#[from] SessionEventDraftError),
    /// An event and the rows it carries were not kept.
    #[error("the session's event was not appended")]
    Append(#[source] SessionEventAppendError),
    /// A chat holds no managed folder to bind to, which its create or its hand-off always gives it
    /// first.
    #[error("chat {session_id} holds no managed folder to bind to")]
    ChatWithoutMount {
        /// The chat.
        session_id: SessionId,
    },
    /// The task that ran the create under its key ended without answering.
    #[error("the session's create ended without an answer")]
    Unanswered(#[from] HeldWorkEnd),
    /// Some stopped creates could not be finished; every other one was.
    #[error(transparent)]
    Finish(#[from] SettleFailures<SessionFinishFailure>),
    /// The hand-off seeding port is not set, or a step of it failed.
    #[error("the hand-off seeding port is not set, or a step of it failed")]
    HandOffSeeding(#[source] Box<dyn Error + Send + Sync>),
}

impl From<SessionCreateError> for HandlerError {
    /// A refusal answers its code, a driver's or a bind's as they answer it; anything else is a
    /// fault in the daemon.
    fn from(error: SessionCreateError) -> Self {
        match error {
            SessionCreateError::Refused(refusal) => Self::Refused(refusal),
            SessionCreateError::Driver(driver) => driver.into(),
            SessionCreateError::Workspace(workspace) => workspace.into(),
            fault @ (SessionCreateError::ManagedWorkspace(_)
            | SessionCreateError::LeadAccountChanged
            | SessionCreateError::WorkspaceNotRemoved(_)
            | SessionCreateError::Settings(_)
            | SessionCreateError::Read(_)
            | SessionCreateError::Write(_)
            | SessionCreateError::Row(_)
            | SessionCreateError::Draft(_)
            | SessionCreateError::Append(_)
            | SessionCreateError::ChatWithoutMount { .. }
            | SessionCreateError::Unanswered(_)
            | SessionCreateError::Finish(_)
            | SessionCreateError::HandOffSeeding(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

/// The account a lead runs on, with the guard that keeps it current inside the session's first
/// write.
struct ResolvedAccount {
    provider_account_id: ProviderAccountId,
    // Refuses the write once the account is no longer its provider's current one.
    guard: WriteStatement,
}

/// What a request asks for, whichever shape it has.
struct CreateTarget<'request> {
    key: &'request ClientUuid,
    lead: &'request SessionLead,
    permission_level: Option<PermissionLevel>,
    session_mode: Option<SessionMode>,
    shape: SessionShape,
    project_id: Option<ProjectId>,
    execution_mode: ExecutionMode,
    group_id: Option<SessionGroupId>,
    // Where in the mount the session works, `None` at the mount's root.
    directory: Option<String>,
}

/// A session about to be born, as `session.created` records it.
struct NewSession<'request> {
    session_id: SessionId,
    target: CreateTarget<'request>,
    repair: Option<&'request sidekicks_workflow::runs::store::WorkflowFix>,
    agent: AgentSubscribeEntry,
    scratch_for: Option<AgentDefinitionId>,
    place: Option<Place>,
    #[expect(
        clippy::option_option,
        reason = "a pick the app never made differs from one set to no advisor"
    )]
    advisor_pick: Option<Option<String>>,
    // The name its birth gives it, written in the same write; `None` leaves it unnamed.
    name: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
}

impl SessionCreation {
    /// The creation over `deps`.
    pub fn new(deps: SessionCreationDeps) -> Self {
        Self {
            reads: deps.reads,
            writer: deps.writer,
            scratch_sessions: KeyedLock::new(),
            workflow_sessions: KeyedLock::new(),
            appender: deps.appender,
            providers: deps.providers,
            workspaces: deps.workspaces,
            managed_workspaces: deps.managed_workspaces,
            settings: deps.settings,
            key_lock: Arc::new(KeyedLock::new()),
            chats_being_created: Mutex::new(HashSet::new()),
            hand_off_seeding: SetOnce::new(),
            #[cfg(test)]
            created_append_pause: PausePoint::default(),
            #[cfg(test)]
            activated_append_pause: PausePoint::default(),
        }
    }

    /// `session.create`: makes the session and answers once it is bound and active, or
    /// `provisioning` in a project still cloning, with the lead's binding on its provider's
    /// current account. A request whose key already made a session answers that session as it
    /// reads now, binding and activating it first when it was left `provisioning`; one sent while
    /// its key's create runs waits for it. The create runs whole in a task of its own under its
    /// key, so a caller that stops waiting never leaves it part made. Refuses, writing nothing,
    /// `agent.providerAxisInvalid` for a provider no driver answers or a lead binding its driver's
    /// check refuses, `provider.account.notRegistered` for a lead whose provider has no account,
    /// `provider.unavailable` for a provider turned off for new sessions, `project.notFound`,
    /// `repoMount.notFound` for a project with no attached folder that is not cloning, and
    /// `session.group.refused` for a group of another project. A failure after `session.created`
    /// leaves the session `provisioning` for a retry or the daemon's next start to finish.
    pub async fn create(
        self: &Arc<Self>,
        request: SessionCreateRequest,
    ) -> Result<SessionCreateResponse, SessionCreateError> {
        let key = match &request {
            SessionCreateRequest::Project(project) => &project.client_idempotency_key,
            SessionCreateRequest::Chat(chat) => &chat.client_idempotency_key,
            SessionCreateRequest::Definition(definition) => &definition.client_idempotency_key,
        }
        .clone();
        let original_key = key.clone();
        let creation = Arc::clone(self);
        self.key_lock
            .run_held(
                key.clone(),
                async move { creation.create_held(&original_key, &request).await },
                move |answer: &Result<SessionCreateResponse, SessionCreateError>| match answer {
                    Ok(created) => tracing::info!(
                        session_id = %created.session_id,
                        client_idempotency_key = key.as_str(),
                        "a session's create finished after its caller stopped waiting"
                    ),
                    Err(error) => tracing::error!(
                        client_idempotency_key = key.as_str(),
                        error = error as &(dyn Error + 'static),
                        "a session's create failed after its caller stopped waiting"
                    ),
                },
            )
            .await?
    }

    // The create `create` describes, run while its key is held.
    async fn create_held(
        &self,
        key: &ClientUuid,
        request: &SessionCreateRequest,
    ) -> Result<SessionCreateResponse, SessionCreateError> {
        if let Some(recorded) = self.read_recorded(key.clone()).await? {
            return self.answer_recorded(recorded).await;
        }
        match request {
            SessionCreateRequest::Chat(chat) => {
                self.start_session(
                    CreateTarget::chat(key, &chat.lead, chat.permission_level, chat.session_mode),
                    None,
                    None,
                )
                .await
            }
            SessionCreateRequest::Project(project) => {
                self.start_session(
                    CreateTarget {
                        key,
                        lead: &project.lead,
                        permission_level: project.permission_level,
                        session_mode: project.session_mode,
                        shape: SessionShape::Project,
                        project_id: Some(project.binding.project_id),
                        execution_mode: project.binding.execution_mode,
                        group_id: project.group_id,
                        directory: None,
                    },
                    None,
                    None,
                )
                .await
            }
            SessionCreateRequest::Definition(request) => self.start_definition(request).await,
        }
    }

    async fn start_session(
        &self,
        target: CreateTarget<'_>,
        resolved: Option<sidekicks_agent::definition::run_start_resolution::ResolvedAgent>,
        scratch_for: Option<AgentDefinitionId>,
    ) -> Result<SessionCreateResponse, SessionCreateError> {
        let session_id =
            SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is a session id");
        let place = resolved
            .as_ref()
            .and_then(|resolved| resolved.place.clone());
        let project = resolved.as_ref().and_then(|resolved| resolved.project_id);
        let agent = resolved.map(|resolved| resolved.agent);
        let (mut new_session, account) = self.prepare_birth(target, session_id, agent).await?;
        new_session.place = place;
        if scratch_for.is_some() {
            let title = format!("Try {}", new_session.agent.name.as_str());
            new_session.name = crate::changes::session_name_of(&title)
                .expect("a saved name contains no NUL and the title is cut to its bound");
            new_session.scratch_for = scratch_for;
        }
        let agent_id = new_session.agent.agent_id;
        let (lead_binding, provider_account_id) = match new_session.target.project_id {
            None => self.create_chat(&mut new_session, account).await?,
            Some(project_id) => {
                let project_place = self.read_project_place(project_id).await?;
                if project.is_some_and(|owner| owner != project_id)
                    || new_session.place.is_some() && new_session.place != project_place
                {
                    return Err(DomainError::new(
                        "This sidekick belongs to another project or place.",
                        RefusalCode::AgentDefinitionNotFound,
                    )
                    .into());
                }
                new_session.place = project_place;
                self.append_created(&new_session, account).await?
            }
        };
        let session = SessionToFinish {
            session_id,
            project_id: new_session.target.project_id,
            execution_mode: new_session.target.execution_mode,
            group_id: new_session.target.group_id,
            agent_id,
            lead: lead_binding,
            permission_level: new_session.target.permission_level,
            session_mode: new_session.target.session_mode,
            provider_account_id,
            directory: None,
            directory_required: false,
        };
        self.finish(&session).await?;
        self.read_create_response(session, false).await
    }

    // What a session's birth reads and checks before its `session.created`, for `target` under
    // `session_id`: the lead's driver, whether its provider takes new sessions, the driver's check
    // of the lead's binding, the agent's name, the provider's current account and the advisor the
    // app picked, with no place and no name. Refuses as `create` says for the lead, its provider
    // turned off for new sessions and its account.
    async fn prepare_birth<'request>(
        &self,
        target: CreateTarget<'request>,
        session_id: SessionId,
        resolved: Option<AgentSubscribeEntry>,
    ) -> Result<(NewSession<'request>, ResolvedAccount), SessionCreateError> {
        let lead = target.lead;
        let agent_id = resolved.as_ref().map_or_else(
            || AgentId::try_from(mint_uuid_v7()).expect("a minted UUID is an agent id"),
            |agent| agent.agent_id,
        );
        let driver = self.lead_driver(agent_id, &lead.provider_name)?;
        let settings = self
            .settings
            .read_machine_settings()
            .await
            .map_err(SessionCreateError::Settings)?;
        if !settings
            .provider_knobs
            .knobs_of(&lead.provider_name)
            .is_available_for_new_sessions()
        {
            return Err(provider_turned_off(&lead.provider_name).into());
        }
        driver.check_lead_binding(LeadBindingCheckParams {
            agent_id,
            options: lead.options.clone(),
        })?;
        let agent = match resolved {
            Some(agent) => agent,
            None => default_lead(
                agent_id,
                self.providers.descriptor(&lead.provider_name)?.name,
                lead,
            ),
        };
        let account = self.lead_account(&agent).await?;
        let app_values = settings
            .provider_settings
            .as_map()
            .get(&lead.provider_name)
            .cloned()
            .unwrap_or_else(ProviderRowValues::default);
        let advisor_pick = driver.session_advisor_pick(&app_values);
        let new_session = NewSession {
            session_id,
            target,
            repair: None,
            agent,
            scratch_for: None,
            place: None,
            advisor_pick,
            name: None,
        };
        Ok((new_session, account))
    }

    // The lead's driver; a provider no driver answers is refused `agent.providerAxisInvalid` on
    // the lead's provider axis, for the lead `agent_id`.
    fn lead_driver(
        &self,
        agent_id: AgentId,
        provider: &ProviderId,
    ) -> Result<Arc<dyn ProviderDriver>, SessionCreateError> {
        // The registry's one refusal is a provider no driver answers.
        let Ok(driver) = self.providers.lookup(provider) else {
            return Err(
                DriverError::from(ProviderAxisInvalid::provider_not_registered(
                    agent_id, provider,
                ))
                .into(),
            );
        };
        Ok(driver)
    }

    /// Chooses the lead's installed place once for a new chat, preferring native installations.
    pub async fn chat_place(
        &self,
        provider: &ProviderId,
    ) -> Result<Option<Place>, SessionCreateError> {
        let Some(native) = sidekicks_workspace::wsl::native_place() else {
            return Ok(None);
        };
        let distributions =
            sidekicks_platforms::wsl::distributions(self.managed_workspaces.spawner())
                .await
                .map_err(ManagedWorkspaceError::WorkspacesFolder)?;
        let provider = provider.clone();
        self.reads
            .read(ReadLength::Short, move |reader| {
                let preferred = sidekicks_provider::installation::preferred_distribution(
                    reader,
                    &provider,
                    &distributions,
                )?;
                Ok(Some(preferred.map_or(native, Place::Wsl)))
            })
            .await
    }

    // Makes the chat's workspace, then the chat; a chat not born takes its workspace with it.
    async fn create_chat(
        &self,
        new_session: &mut NewSession<'_>,
        account: ResolvedAccount,
    ) -> Result<(AgentProviderBinding, ProviderAccountId), SessionCreateError> {
        let session_id = new_session.session_id;
        let _being_created = ChatBeingCreated::enter(&self.chats_being_created, session_id);
        let place = match &new_session.place {
            Some(place) => Some(place.clone()),
            None => {
                self.chat_place(&new_session.target.lead.provider_name)
                    .await?
            }
        };
        let workspace = self
            .managed_workspaces
            .create(session_id, place.as_ref())
            .await?;
        new_session.place = workspace.place;
        match self.append_created(new_session, account).await {
            Ok(born) => Ok(born),
            Err(creation) => match self
                .managed_workspaces
                .delete(session_id, new_session.place.as_ref())
                .await
            {
                Ok(()) => Err(creation),
                Err(removal) => Err(SessionCreateError::WorkspaceNotRemoved(Box::new(
                    CleanupFailures::new(creation, vec![removal], "creating a chat"),
                ))),
            },
        }
    }

    // Appends `session.created` with the request's record and its guards, and the session's name
    // where its birth gives one, answering the binding the lead was born on and its account. A
    // refused account guard means the current account moved since it was read, so it is read again
    // and the write tried again.
    async fn append_created(
        &self,
        new_session: &NewSession<'_>,
        mut account: ResolvedAccount,
    ) -> Result<(AgentProviderBinding, ProviderAccountId), SessionCreateError> {
        let target = &new_session.target;
        let lead = target.lead;
        loop {
            let (lead_binding, draft, linkage) = created_event(new_session, &account)?;
            #[cfg(test)]
            self.created_append_pause.pass().await;
            let guard_count = linkage.transactional_prelude.len();
            let appended = self.appender.append(draft, linkage).await;
            let Err(error) = appended else {
                return Ok((lead_binding, account.provider_account_id));
            };
            let refused_index = error.refused_statement_index();
            let project_id = target.project_id;
            return Err(match (refused_index, project_id, target.group_id) {
                (Some(ACCOUNT_GUARD_INDEX), _, _) => {
                    if new_session.agent.binding.provider_account_id.is_some() {
                        return Err(DomainError::new(
                            "The sidekick's account is no longer registered.",
                            RefusalCode::ProviderAccountNotRegistered,
                        )
                        .into());
                    }
                    if new_session.agent.resolved_configuration.is_some() {
                        return Err(SessionCreateError::LeadAccountChanged);
                    }
                    account = self.resolve_account(&lead.provider_name).await?;
                    continue;
                }
                (Some(PROJECT_GUARD_INDEX), Some(project_id), _) => {
                    DomainError::from(RepoRefusal::ProjectNotFound { project_id }).into()
                }
                (Some(FOLDER_GUARD_INDEX), Some(project_id), _) => {
                    project_folder_not_attached(project_id).into()
                }
                (Some(GROUP_GUARD_INDEX), Some(_), Some(group_id)) => DomainError::new(
                    "The session cannot sit in that group.",
                    RefusalCode::SessionGroupRefused,
                )
                .with_detail(json!({ "groupId": group_id }))
                .into(),
                (Some(index), _, _) if new_session.repair.is_some() && index + 1 == guard_count => {
                    DomainError::new(
                        "The failed step is no longer available.",
                        RefusalCode::WorkflowStepNotFound,
                    )
                    .into()
                }
                _ => SessionCreateError::Append(error),
            });
        }
    }

    // The lead's provider's current account with its guard. Refuses
    // `provider.account.notRegistered` where the provider has no account.
    async fn resolve_account(
        &self,
        provider: &ProviderId,
    ) -> Result<ResolvedAccount, SessionCreateError> {
        let provider = provider.clone();
        self.reads
            .read(
                ReadLength::Short,
                move |connection| -> Result<_, SessionCreateError> {
                    let provider_account_id =
                        select_current_account(connection, &provider)?.into_required()?;
                    Ok(ResolvedAccount {
                        guard: current_account_guard(&provider_account_id, &provider),
                        provider_account_id,
                    })
                },
            )
            .await
    }

    // Where a project session runs. Refuses `project.notFound`, and `repoMount.notFound` for a
    // project neither cloning nor with an attached folder.
    async fn read_project_place(
        &self,
        project_id: ProjectId,
    ) -> Result<Option<Place>, SessionCreateError> {
        let target = self
            .reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, SessionCreateError>(
                    connection
                        .prepare_cached(&SELECT_PROJECT_TARGET_SQL)?
                        .query_row(
                            named_params! { "@projectId": project_id.text().as_str() },
                            |row| {
                                Ok((
                                    row.get::<_, bool>(0)?,
                                    row.get::<_, bool>(1)?,
                                    place_column(row, 2)?,
                                ))
                            },
                        )
                        .optional()?,
                )
            })
            .await?;
        match target {
            None => Err(DomainError::from(RepoRefusal::ProjectNotFound { project_id }).into()),
            Some((false, false, _)) => Err(project_folder_not_attached(project_id).into()),
            Some((_, _, place)) => Ok(place),
        }
    }
}

/// Keeps a chat among those being created until it is dropped, whatever ends the create.
struct ChatBeingCreated<'creation> {
    chats: &'creation Mutex<HashSet<SessionId>>,
    session_id: SessionId,
}

impl<'creation> ChatBeingCreated<'creation> {
    fn enter(chats: &'creation Mutex<HashSet<SessionId>>, session_id: SessionId) -> Self {
        lock(chats).insert(session_id);
        Self { chats, session_id }
    }
}

impl Drop for ChatBeingCreated<'_> {
    fn drop(&mut self) {
        lock(self.chats).remove(&self.session_id);
    }
}

impl<'a> CreateTarget<'a> {
    fn chat(
        key: &'a ClientUuid,
        lead: &'a SessionLead,
        permission_level: Option<PermissionLevel>,
        session_mode: Option<SessionMode>,
    ) -> Self {
        Self {
            key,
            lead,
            permission_level,
            session_mode,
            shape: SessionShape::Chat,
            project_id: None,
            execution_mode: ExecutionMode::BoundRoot,
            group_id: None,
            directory: None,
        }
    }
}

fn default_lead(agent_id: AgentId, name: &str, lead: &SessionLead) -> AgentSubscribeEntry {
    AgentSubscribeEntry {
        agent_id,
        name: FreeFormText::new(name.to_owned()).expect("a provider's name is short visible text"),
        binding: AgentProviderBinding {
            provider_name: lead.provider_name.clone(),
            model_id: lead.model_id.clone(),
            provider_account_id: None,
            effort: lead.effort.clone(),
            output_speed: lead.output_speed.clone(),
            options: lead.options.clone(),
            larger_window: lead.larger_window,
        },
        observed_effort: None,
        observed_output_speed: None,
        observed_options: None,
        pending_switch: None,
        resolved_configuration: None,
        ancestry: Vec::new(),
        created_at: WireInstant::now(),
    }
}

fn created_event(
    new_session: &NewSession<'_>,
    account: &ResolvedAccount,
) -> Result<(AgentProviderBinding, SessionEventDraft, SessionEventLinkage), SessionCreateError> {
    let session_id = new_session.session_id;
    let target = &new_session.target;
    let created_at = WireInstant::now();
    let mut agent = new_session.agent.clone();
    agent.created_at = created_at.clone();
    let lead_binding = agent.binding.clone();
    let payload = SessionCreatedPayload {
        session_id,
        shape: target.shape,
        main_agent: Some(agent),
        workflow_definition_id: None,
        parent: None,
        scratch_for_definition_id: new_session.scratch_for,
        actor: None,
        place: new_session.place.clone(),
    };
    let created = SessionEventDraft::of_session(
        session_id,
        &SessionEvent::SessionCreated(Box::new(payload)),
    )?;
    let transactional_prelude = created_prelude(new_session, account, &created_at);
    let (draft, linkage) = match &new_session.name {
        None => (
            created,
            SessionEventLinkage {
                occurred_at: Some(created_at),
                transactional_prelude,
                ..SessionEventLinkage::default()
            },
        ),
        // The name is the write's main event, after `session.created`; a preceding event
        // is stamped at the append, so the name takes the clock's instant after it.
        Some(name) => (
            SessionEventDraft::of_session(
                session_id,
                &renamed_event(
                    session_id,
                    Some(name.clone()),
                    None,
                    SessionRenameOrigin::Auto,
                ),
            )?,
            SessionEventLinkage {
                transactional_prelude,
                preceding_events: vec![created],
                ..SessionEventLinkage::default()
            },
        ),
    };
    Ok((lead_binding, draft, linkage))
}

// `session.created`'s prelude, in the order the guard indexes name: the request's record, the
// account guard, a project session's project, folder and group guards, then a picked advisor.
fn created_prelude(
    new_session: &NewSession<'_>,
    account: &ResolvedAccount,
    created_at: &WireInstant,
) -> Vec<WriteStatement> {
    let session_id = new_session.session_id;
    let target = &new_session.target;
    let project_text = target.project_id.map(|project_id| project_id.text());
    let project = project_text.as_ref().map(UuidText::as_str);
    let group_text = target.group_id.map(|group_id| group_id.text());
    let mut prelude = vec![
        WriteStatement {
            sql: Cow::Borrowed(RECORD_CREATE_REQUEST_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@key", target.key.as_str()),
                text_binding("@sessionId", session_id.text().as_str()),
                nullable_text_binding("@projectId", project),
                text_binding("@executionMode", target.execution_mode.into()),
                nullable_text_binding("@groupId", group_text.as_ref().map(UuidText::as_str)),
                text_binding("@providerAccountId", account.provider_account_id.as_str()),
                nullable_text_binding("@directory", target.directory.as_deref()),
                (
                    Cow::Borrowed("@directoryRequired"),
                    Value::Integer(i64::from(
                        new_session.repair.is_some() && target.directory.is_some(),
                    )),
                ),
                nullable_text_binding(
                    "@permissionLevel",
                    target.permission_level.map(<&'static str>::from),
                ),
                nullable_text_binding(
                    "@sessionMode",
                    target.session_mode.map(<&'static str>::from),
                ),
            ]),
            expected_row_count: None,
        },
        account.guard.clone(),
    ];
    if let Some(project) = project {
        prelude.push(project_guard(PROJECT_GUARD_SQL, project, None));
        prelude.push(project_guard(FOLDER_GUARD_SQL.as_str(), project, None));
        if let Some(group) = &group_text {
            prelude.push(project_guard(
                GROUP_GUARD_SQL,
                project,
                Some(group.as_str()),
            ));
        }
    }
    if let Some(advisor) = &new_session.advisor_pick {
        prelude.push(WriteStatement {
            sql: Cow::Borrowed(INSERT_CONSOLE_STATE_SQL),
            bindings: StatementBindings::Positional(vec![
                Value::Text(session_id.to_string()),
                advisor.clone().map_or(Value::Null, Value::Text),
                Value::Text(created_at.as_str().to_owned()),
            ]),
            expected_row_count: None,
        });
    }
    if let Some(repair) = new_session.repair {
        prelude.push(repair.link_session(session_id));
    }
    prelude
}

// A guard on the project bound as `@projectId`, and the group as `@groupId` where one is given,
// that holds while `sql` answers one row.
fn project_guard(sql: &'static str, project: &str, group: Option<&str>) -> WriteStatement {
    let mut bindings = vec![text_binding("@projectId", project)];
    if let Some(group) = group {
        bindings.push(text_binding("@groupId", group));
    }
    WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: Some(1),
    }
}

/// `repoMount.notFound` for a project session: the project is not cloning and none of its folders
/// is attached, so the session has nowhere to work.
pub(crate) fn project_folder_not_attached(project_id: ProjectId) -> DomainError {
    DomainError::new(
        "The project's folder is no longer attached.",
        RefusalCode::RepoMountNotFound,
    )
    .with_detail(json!({ "projectId": project_id }))
}

// `provider.unavailable` for a lead whose provider is turned off for new sessions.
fn provider_turned_off(provider: &ProviderId) -> DomainError {
    DomainError::new(
        "The provider is turned off for new sessions.",
        RefusalCode::ProviderUnavailable,
    )
    .with_detail(json!({ "providerId": provider }))
}

#[cfg(test)]
mod tests;
