//! The session directory's answer to the provider side: where and as whom each of a session's
//! provider processes runs and the folder its runs work in, what its provider session opens with,
//! the binding each resume a driver started on its own minted, and the function legs each
//! process is handed. The lead is read from the session's log; a session opens and resumes at the
//! permission level stored on it, using the session's working folder.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension};
use serde_json::Map;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::machine::settings::{
    MachineSettings, ProviderKnobValues, ProviderRowValues, ProviderSettingValues,
};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::driver::tools::SessionCallbackTool;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::repo::mount::{
    RepoMountId, RepoMountState, VcsType, WorkspaceId, WorkspaceState,
};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::controls::methods::{AutoCompactPercent, SessionMode};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::{FreeFormText, TextError};
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_mcp::binding::resolver::McpAttributionTable;
use sidekicks_mcp::binding::session_tool_servers::{
    McpSessionToolServers, McpSessionToolServersError,
};
use sidekicks_mcp::status::McpServerStatusTracker;
use sidekicks_provider::driver::callback_tool::SessionCallbacks;
use sidekicks_provider::driver::context_window::CompactionSetting;
use sidekicks_provider::driver::session_control::{
    CreateSessionParams, DriverResumeResult, ProviderTurnAnswer, RequestedEffort, ResumedBinding,
    ResumedRunAnswer, SessionAccountPin, SessionToolServer, SubagentPolicy,
};
use sidekicks_provider::driver::{
    AccountFoldersError, ProviderAccountReader, ProviderDescriptorLookup,
};
use sidekicks_provider::left_conversations::LeftConversation;
use sidekicks_provider::run::posture::compose_execution_posture;
use sidekicks_provider::runtime_binding::store::{
    RuntimeBindingRelaunch, RuntimeBindingStoreError,
};
use sidekicks_std::port_registration::{PortRegistration, PortRegistrationError};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, place_value};
use sidekicks_store::database::stored_column::{closed_word, place_column, text_column};
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, session_read_bound};
use sidekicks_workspace::git::process::{
    GIT_FATAL_EXIT_CODE, GitError, GitRunner, read_git_common_folder,
};
use sidekicks_workspace::machine_settings::MachineSettingsReader;
use sidekicks_workspace::project::records::{ProjectReadError, ProjectRecords};
use sidekicks_workspace::row_guards::{BOUND_ROOT_METADATA_PATH, CHECKOUT_ROOT_METADATA_PATH};
use sidekicks_workspace::working_folder::WorkingFolderReadError;

pub mod agents;

use self::function_legs::SessionFunctionLegsFor;
use crate::console_state::{read_auto_compact, read_session_mode};
use crate::permission_level::read_session_permission_level;
use crate::run::agent::{SessionLead, read_session_lead};
use crate::run::binding_cursors::{RunBindingCursorError, RunBindingCursors};
use crate::run::read::RunStateReader;
use crate::run::stored_leg::read_lead_leg;

pub mod function_legs;
mod spawn;

/// The statements the port prepares for a session's lead, folders, level, mode, compaction,
/// step bound, advisor, auto-memory switch, run ids and bindings.
pub const SESSION_DIRECTORY_PROVIDER_PORT_STATEMENT_CAPACITY: usize = 11;

static RUN_FOLDER_SQL: LazyLock<String> = LazyLock::new(|| run_folder_sql("?1", "?2"));

/// A workflow keeps its admitted root even if its session moves. Other runs use the newest
/// live workspace's prepared root, or the folder it was bound to before its first preparation.
pub(crate) fn run_folder_sql(session: &str, workflow: &str) -> String {
    let archived = <&'static str>::from(WorkspaceState::Archived);
    let attached = <&'static str>::from(RepoMountState::Attached);
    format!(
        "SELECT COALESCE(mount.place, sessions.place) AS place, mount.vcs_type,
                COALESCE(context.execution_root, workspace.fs_root,
                         json_extract(workspace.metadata, '{BOUND_ROOT_METADATA_PATH}'),
                         json_extract(workspace.metadata, '{CHECKOUT_ROOT_METADATA_PATH}')) AS root,
                workspace.id AS workspace_id, mount.id AS repo_mount_id, mount.project_id
           FROM sessions
           JOIN workspaces AS workspace ON workspace.session_id = sessions.id
           JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
           LEFT JOIN run_execution_contexts AS context
             ON context.run_id = {workflow} AND context.session_id = sessions.id
            AND context.workspace_id = workspace.id
          WHERE sessions.id = {session} AND mount.state = '{attached}' AND (
                ({workflow} IS NULL AND workspace.workflow_run_id IS NULL
                 AND workspace.state <> '{archived}')
                OR (context.run_id IS NOT NULL AND context.released_at IS NULL))
          ORDER BY workspace.created_at DESC, workspace.id DESC
          LIMIT 1"
    )
}

/// The run's execution place and folder, including before its first turn prepares a workspace.
pub(crate) struct RunFolder {
    /// The workspace to name on a send that must keep this selection.
    pub(crate) workspace_id: WorkspaceId,
    /// The mount currently holding the workspace.
    pub(crate) repo_mount_id: RepoMountId,
    /// The installation place of this run.
    pub(crate) place: Option<Place>,
    vcs_type: VcsType,
    /// The prepared or bound root.
    pub(crate) path: PathBuf,
}

/// Require a session's non-workflow runs to still use this folder and place at commit.
pub(crate) fn run_folder_guard(
    session_id: SessionId,
    place: Option<&Place>,
    path: &Path,
) -> WriteStatement {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT 1 FROM ({}) WHERE place IS ?3 AND root = ?4",
            *RUN_FOLDER_SQL
        )
    });
    WriteStatement {
        sql: std::borrow::Cow::Borrowed(&SQL),
        bindings: StatementBindings::Positional(vec![
            session_id.to_string().into(),
            rusqlite::types::Value::Null,
            place_value(place),
            path.to_string_lossy().into_owned().into(),
        ]),
        expected_row_count: Some(1),
    }
}

/// Read the actual run folder in the caller's snapshot. Fails on a missing column or database error.
pub(crate) fn read_run_folder_on(
    reader: &Connection,
    session_id: SessionId,
    workflow: Option<WorkflowRunId>,
) -> rusqlite::Result<Option<RunFolder>> {
    let row = reader
        .prepare_cached(&RUN_FOLDER_SQL)?
        .query_row(
            (
                session_id.text().as_str(),
                workflow.map(|id| id.text().as_str().to_owned()),
            ),
            |row| {
                let place = place_column(row, 0)?;
                let vcs_type = text_column(row, 1, closed_word)?;
                let workspace_id = text_column(row, 3, |id| WorkspaceId::new(&id))?;
                let repo_mount_id = text_column(row, 4, |id| RepoMountId::new(&id))?;
                Ok(row.get::<_, Option<String>>(2)?.map(|path| RunFolder {
                    workspace_id,
                    repo_mount_id,
                    place,
                    vcs_type,
                    path: PathBuf::from(path),
                }))
            },
        )
        .optional()?;
    Ok(row.flatten())
}

/// Why the port could not answer for a session.
#[derive(Debug, thiserror::Error)]
pub enum SessionDirectoryProviderPortError {
    /// A run named by the relaunch could not be reconciled before recording its new binding.
    #[error("the provider's resumed runs could not be reconciled")]
    ResumedRuns(#[source] Box<dyn Error + Send + Sync>),
    /// The session has no workspace whose root is ready to run a process in.
    #[error("session {session_id} has no workspace ready to run in")]
    NoWorkingFolder {
        /// The session.
        session_id: SessionId,
    },
    /// The session's readable log names no lead.
    #[error("session {session_id} names no lead to open")]
    NoLead {
        /// The session.
        session_id: SessionId,
    },
    /// A relaunch was reported for a session with no binding holding a conversation to replace.
    #[error("session {session_id} has no binding with a conversation its relaunch replaced")]
    NoLeg {
        /// The session.
        session_id: SessionId,
    },
    /// The session's working folder could not be read, or the session is not this daemon's.
    #[error(transparent)]
    WorkingFolder(#[from] WorkingFolderReadError),
    /// SQLite refused a read, or a stored column does not read as its type.
    #[error("the session's records could not be read")]
    Read(#[from] rusqlite::Error),
    /// The read pool did not run the read.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// git did not answer the repository's git folder.
    #[error("the git folder of the session's repository could not be read")]
    Git(#[from] GitError),
    /// The session's git folder is unavailable, so no process of it can open.
    #[error("session {session_id}'s git folder is unavailable")]
    GitFolderUnavailable {
        /// The session.
        session_id: SessionId,
        /// Why it is unavailable.
        #[source]
        why: GitFolderUnavailable,
    },
    /// The repository's git folder is a path the wire's path rule refuses.
    #[error("the git folder of the session's repository is no path a posture can name")]
    GitFolderPath(#[source] TextError),
    /// The machine's settings file could not be read.
    #[error("the machine's settings could not be read")]
    MachineSettings(#[source] Box<dyn Error + Send + Sync>),
    /// A workflow project's environment rows could not be read.
    #[error(transparent)]
    WorkflowRows(#[from] sidekicks_workspace::working_folder::ProjectEnvironmentReadError),
    /// The session's project's environment rows could not be read.
    #[error(transparent)]
    ProjectRows(#[from] ProjectReadError),
    /// The accounts port is not registered, so an account's folders cannot be read.
    #[error(transparent)]
    AccountsPort(#[from] PortRegistrationError),
    /// The account's folders could not be read.
    #[error("the folders of the session's account could not be read")]
    AccountFolders(#[source] AccountFoldersError),
    /// A relaunch's binding cursor was not opened or its row not recorded.
    #[error(transparent)]
    BindingCursor(#[from] RunBindingCursorError),
    /// The session's bindings could not be read.
    #[error(transparent)]
    Bindings(#[from] RuntimeBindingStoreError),
    /// The session's project root is no path its MCP servers can be attributed at.
    #[error("the session's project root is no path its MCP servers can be attributed at")]
    McpRootPath(#[source] TextError),
    /// The set of tool servers the session opens with could not be composed.
    #[error("the session's tool servers could not be read")]
    McpToolServers(#[source] McpSessionToolServersError),
}

/// Why a session's git folder is unavailable, each answered as a refusal rather than a fault.
#[derive(Debug, thiserror::Error)]
pub enum GitFolderUnavailable {
    /// The session names no folder to work in yet, as before its workspace is set up.
    #[error("the session names no folder to work in yet")]
    NoRunFolder,
    /// git refuses the folder the session names. Its exit 128 is git's exit for every fatal error:
    /// no repository there, the folder gone or unreadable, a pruned worktree record, an owner git
    /// does not trust, or a corrupt `.git`.
    #[error("git refuses the folder the session works in")]
    Refused(#[source] GitError),
}

/// The session's git folder, a plain project, or a workspace that cannot run.
#[derive(Debug)]
pub enum SessionGitFolder {
    /// The common git folder of the repository the session runs in.
    Available(FilesystemPath),
    /// The attached project runs in its own folder without git.
    Plain,
    /// The session has no working folder or its repository could not be read.
    Unavailable(GitFolderUnavailable),
}

/// The project and tool servers a provider conversation opens on.
#[derive(Debug)]
pub enum OpeningSource {
    /// The person's set at the session's project root, composed once the table's first fill of
    /// the provider ended, where the provider's driver takes a set.
    Composed,
    /// Stored switches to apply only to the same bindings on the resumed account.
    Stored(Option<Vec<SessionToolServer>>),
    /// A workflow step takes its own checkout and the project's tools.
    Workflow(WorkflowRunId),
}

/// What a session's provider session opens with, composed from its lead as the session's log and
/// records stand now, and the function legs of each binding the caller mints for it.
pub struct SessionProviderOpening {
    /// A workflow's own project placement and environment, absent for ordinary runs.
    pub workspace: Option<std::sync::Arc<sidekicks_provider::driver::agent_run::AgentWorkspace>>,
    /// The provider the lead runs on.
    pub provider: ProviderId,
    /// The common git folder Sandboxed may write to, absent for a plain project.
    pub git_folder: Option<FilesystemPath>,
    /// The create's data legs, its posture the one of the level the session stands at.
    pub create_params: CreateSessionParams,
    /// The function legs of each binding the session's processes run under.
    pub function_legs_for: SessionFunctionLegsFor,
}

/// What [`SessionDirectoryProviderPort`] reads and records through.
pub struct SessionDirectoryProviderPortDeps {
    /// Resolves the WSL launch context for a session on a distribution.
    pub homes: sidekicks_provider::wsl::DistributionHomes,
    /// The queue's resumed-runs ingress, also used by a driver-initiated restart or wake.
    pub resumed_runs: RelaunchRuns,
    /// The read pool every read goes through, sized with
    /// [`SESSION_DIRECTORY_PROVIDER_PORT_STATEMENT_CAPACITY`].
    pub pool: Arc<DatabaseReadPool>,
    /// The sequence a damaged session's log reads stop before, which bounds the lead's read.
    pub read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    /// Opens and records the binding of each relaunch.
    pub binding_cursors: Arc<RunBindingCursors>,
    /// The git the repository's git folder is read with.
    pub git: GitRunner,
    /// The machine's settings: the `Every project` environment rows and each provider's row
    /// values.
    pub settings: Arc<dyn MachineSettingsReader>,
    /// The session's project's environment rows.
    pub project_records: Arc<ProjectRecords>,
    /// The folders of the account a process runs on, read through the port its owner registers.
    pub provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    /// The keeper of every MCP binding's status, on which each process's leg is opened.
    pub mcp_status: Arc<McpServerStatusTracker>,
    /// Which binding each server name a session reports resolves to at its root.
    pub mcp_attribution: Arc<McpAttributionTable>,
    /// The set of tool servers each opening sends.
    pub mcp_tool_servers: Arc<McpSessionToolServers>,
    /// Finds the descriptor of a lead's provider, which says whether its driver takes a set of
    /// tool servers and names its own tool for waking itself later.
    pub find_descriptor: ProviderDescriptorLookup,
    /// The daemon's own tools a spawn offers, given its provider's own tool for waking itself
    /// later, which its descriptor names.
    pub callback_tools: SpawnCallbackTools,
}

/// Reconciles live runs before the directory publishes a driver-initiated relaunch.
pub type RelaunchRuns = Arc<
    dyn Fn(
            ResumedBinding,
            ProviderId,
            Vec<ResumedRunAnswer>,
        ) -> BoxFuture<'static, Result<(), Box<dyn Error + Send + Sync>>>
        + Send
        + Sync,
>;

/// The daemon's own tools a spawn offers, selected by its provider's declared capabilities.
pub type SpawnCallbackTools = Arc<
    dyn Fn(Option<&sidekicks_provider::driver::ProviderDescriptor>) -> Vec<SessionCallbackTool>
        + Send
        + Sync,
>;

/// The session directory's reads and records that the provider side calls: the spawn context of
/// each process, a session's opening, and each relaunch's binding.
pub struct SessionDirectoryProviderPort {
    deps: SessionDirectoryProviderPortDeps,
}

// The session's level's posture, its mode and every provider's row values and knobs, as they
// stand now, and the git folder the posture is built on.
struct StandingOpening {
    git_folder: Option<FilesystemPath>,
    execution_posture: ExecutionPosture,
    mode: SessionMode,
    auto_compact: Option<AutoCompactPercent>,
    provider_settings: ProviderSettingValues,
    provider_knobs: ProviderKnobValues,
}

impl SessionDirectoryProviderPort {
    /// The port over `deps`.
    pub fn new(deps: SessionDirectoryProviderPortDeps) -> Self {
        Self { deps }
    }

    /// Composes a process from the requested lead or the stored lead when none is given.
    /// Fails if the lead, workspace, settings, git folder or tool servers cannot be resolved.
    pub async fn compose_opening(
        &self,
        session_id: SessionId,
        lead: Option<SessionLead>,
        provider_account_id: ProviderAccountId,
        tool_servers: OpeningSource,
    ) -> Result<SessionProviderOpening, SessionDirectoryProviderPortError> {
        let SessionLead { agent_id, binding } = match lead {
            Some(lead) => lead,
            None => self
                .read_lead(session_id)
                .await?
                .ok_or(SessionDirectoryProviderPortError::NoLead { session_id })?,
        };
        let workflow = match &tool_servers {
            OpeningSource::Workflow(run_id) => Some(*run_id),
            OpeningSource::Stored(_) | OpeningSource::Composed => None,
        };
        let standing = self.read_standing_opening(session_id, workflow).await?;
        let row_values = row_values_of(&standing.provider_settings, &binding.provider_name);
        let knobs = standing.provider_knobs.knobs_of(&binding.provider_name);
        let (root, workspace) = self.opening_project(session_id, workflow).await?;
        let descriptor = (self.deps.find_descriptor)(binding.provider_name.as_str());
        let takes_tool_servers =
            descriptor.is_some_and(|descriptor| descriptor.takes_session_tool_servers);
        let saved = match tool_servers {
            OpeningSource::Stored(stored) => stored,
            OpeningSource::Composed | OpeningSource::Workflow(_) => None,
        };
        let tool_servers = if takes_tool_servers {
            Some(
                self.deps
                    .mcp_tool_servers
                    .compose(
                        &binding.provider_name,
                        &provider_account_id,
                        root.as_ref(),
                        saved.as_deref().unwrap_or_default(),
                    )
                    .await
                    .map_err(SessionDirectoryProviderPortError::McpToolServers)?,
            )
        } else {
            saved
        };
        let create_params = CreateSessionParams {
            opening: None,
            session_id,
            agent_id,
            config: Map::new(),
            model: binding.model_id,
            use_provider_model: false,
            effort: binding.effort.map(RequestedEffort::from_token),
            larger_window: binding.larger_window,
            execution_posture: Some(standing.execution_posture),
            mode: standing.mode,
            output_speed: binding.output_speed,
            options: binding
                .options
                .map_or_default(|options| options.as_slice().to_vec()),
            row_values,
            subagent_policy: Some(SubagentPolicy::from_helper_limit(
                knobs.helpers_at_once_limit(),
                knobs.helper_depth(),
                Vec::new(),
            )),
            auto_compact_percent: CompactionSetting::for_session(
                knobs.auto_compact_percent,
                standing.auto_compact,
            ),
            callback_tools: Some(SessionCallbacks::new((self.deps.callback_tools)(
                descriptor,
            ))),
            tool_servers,
            agent_pack: Vec::new(),
            agent_settings: None,
            output_schema: None,
            provider_account_id,
            account_pin: SessionAccountPin::for_binding(binding.provider_account_id.as_ref()),
            on_mcp_server_status: None,
        };
        let function_legs_for = self
            .compose_function_legs(
                session_id,
                binding.provider_name.clone(),
                root.as_ref(),
                workspace.as_deref(),
                create_params.tool_servers.as_deref().unwrap_or_default(),
            )
            .await?;
        Ok(SessionProviderOpening {
            workspace,
            git_folder: standing.git_folder,
            create_params,
            provider: binding.provider_name,
            function_legs_for,
        })
    }

    async fn read_lead(
        &self,
        session_id: SessionId,
    ) -> Result<Option<SessionLead>, SessionDirectoryProviderPortError> {
        let read_bound = session_read_bound(
            self.deps.read_damaged_from_sequence.as_ref(),
            &session_id,
            None,
        );
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, SessionDirectoryProviderPortError>(read_session_lead(
                    reader,
                    &session_id,
                    read_bound,
                )?)
            })
            .await
    }

    // Read the root and its mount together, including before a workspace is prepared.
    async fn read_run_folder(
        &self,
        session_id: SessionId,
        workflow: Option<WorkflowRunId>,
    ) -> Result<Option<RunFolder>, SessionDirectoryProviderPortError> {
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, SessionDirectoryProviderPortError>(read_run_folder_on(
                    reader, session_id, workflow,
                )?)
            })
            .await
    }

    /// Reads the common git folder only on Git mounts. Missing workspaces and git refusals
    /// return `Unavailable`, while database and other git failures fail the read.
    pub async fn read_git_folder(
        &self,
        session_id: SessionId,
    ) -> Result<SessionGitFolder, SessionDirectoryProviderPortError> {
        self.read_opening_folder(session_id, None).await
    }

    async fn read_opening_folder(
        &self,
        session_id: SessionId,
        workflow: Option<WorkflowRunId>,
    ) -> Result<SessionGitFolder, SessionDirectoryProviderPortError> {
        let Some(folder) = self.read_run_folder(session_id, workflow).await? else {
            if workflow.is_some() {
                return Ok(SessionGitFolder::Plain);
            }
            return Ok(SessionGitFolder::Unavailable(
                GitFolderUnavailable::NoRunFolder,
            ));
        };
        let git_folder = match self.read_common_folder(&folder).await {
            Ok(Some(path)) => path,
            Ok(None) => return Ok(SessionGitFolder::Plain),
            Err(
                refusal @ GitError::Exited {
                    code: Some(GIT_FATAL_EXIT_CODE),
                    ..
                },
            ) => {
                return Ok(SessionGitFolder::Unavailable(
                    GitFolderUnavailable::Refused(refusal),
                ));
            }
            Err(error) => return Err(error.into()),
        };
        FilesystemPath::new(git_folder.to_string_lossy().into_owned())
            .map(SessionGitFolder::Available)
            .map_err(SessionDirectoryProviderPortError::GitFolderPath)
    }

    async fn read_common_folder(&self, folder: &RunFolder) -> Result<Option<PathBuf>, GitError> {
        match folder.vcs_type {
            VcsType::None => Ok(None),
            VcsType::Git => {
                read_git_common_folder(&self.deps.git, folder.place.as_ref(), &folder.path, None)
                    .await
                    .map(Some)
            }
        }
    }

    // What an opening and a resume take from the session's records and the settings file now: the
    // git folder of the repository its runs work in, the posture of its level there, its mode,
    // and every provider's row values and knobs.
    async fn read_standing_opening(
        &self,
        session_id: SessionId,
        workflow: Option<WorkflowRunId>,
    ) -> Result<StandingOpening, SessionDirectoryProviderPortError> {
        let (level, mode, auto_compact) = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, SessionDirectoryProviderPortError>((
                    read_session_permission_level(reader, &session_id)?,
                    read_session_mode(reader, &session_id)?,
                    read_auto_compact(reader, &session_id)?,
                ))
            })
            .await?;
        let (git_folder, settings) = tokio::try_join!(
            self.read_opening_folder(session_id, workflow),
            self.read_settings()
        )?;
        let git_folder = match git_folder {
            SessionGitFolder::Available(git_folder) => Some(git_folder),
            SessionGitFolder::Plain => None,
            SessionGitFolder::Unavailable(why) => {
                return Err(SessionDirectoryProviderPortError::GitFolderUnavailable {
                    session_id,
                    why,
                });
            }
        };
        Ok(StandingOpening {
            execution_posture: compose_execution_posture(level, git_folder.clone()),
            git_folder,
            mode,
            auto_compact,
            provider_settings: settings.provider_settings,
            provider_knobs: settings.provider_knobs,
        })
    }

    async fn read_settings(&self) -> Result<MachineSettings, SessionDirectoryProviderPortError> {
        self.deps
            .settings
            .read_machine_settings()
            .await
            .map_err(SessionDirectoryProviderPortError::MachineSettings)
    }

    async fn record_relaunch(
        &self,
        session_id: SessionId,
        provider: ProviderId,
        result: DriverResumeResult,
    ) -> Result<(), SessionDirectoryProviderPortError> {
        let opened = self
            .deps
            .binding_cursors
            .take_driver_relaunch(session_id, &provider);
        let (binding_id, resume_handle, spawned_version, runs, live_route) = match result {
            DriverResumeResult::Failed {
                recovery_condition,
                failure,
                provider_failure_detail,
                ..
            } => {
                tracing::warn!(
                    session_id = %session_id,
                    recovery_condition = ?recovery_condition,
                    failure,
                    provider_words = provider_failure_detail.as_ref().map(FreeFormText::as_str),
                    "the provider could not resume the session on its own"
                );
                if let Some((opened_id, _, _)) = opened {
                    self.deps.binding_cursors.forget_binding(&opened_id);
                }
                return Ok(());
            }
            // No process was started, so the opened binding is never recorded; a deferral is no
            // failure, so nothing is logged.
            DriverResumeResult::Deferred { .. } => {
                if let Some((opened_id, _, _)) = opened {
                    self.deps.binding_cursors.forget_binding(&opened_id);
                }
                return Ok(());
            }
            DriverResumeResult::Resumed {
                binding_id,
                resume_handle,
                spawned_version,
                runs,
                live_route,
                ..
            } => (binding_id, resume_handle, spawned_version, runs, live_route),
        };
        // The leg the opening continued, read again only for a relaunch that opened nothing.
        let (opened, predecessor) = match opened {
            Some((opened_id, predecessor, unrecorded)) => {
                (Some((opened_id, unrecorded)), predecessor)
            }
            None => (
                None,
                read_lead_leg(
                    &self.deps.pool,
                    self.deps.read_damaged_from_sequence.as_ref(),
                    session_id,
                    Some(provider),
                )
                .await?
                .ok_or(SessionDirectoryProviderPortError::NoLeg { session_id })?,
            ),
        };
        // A wake can reopen the conversation without naming runs for the process to resume.
        // Compare the runs it already had, leaving their state alone when the records agree.
        let runs = if runs.is_empty() {
            self.deps
                .pool
                .read(ReadLength::Short, move |reader| {
                    let live = RunStateReader::new(reader).list_live_run_resumes(&session_id)?;
                    Ok::<_, SessionDirectoryProviderPortError>(
                        live.into_iter()
                            .filter(|run| {
                                run.independent_owner.is_none()
                                    && !run.is_stopping
                                    && !matches!(
                                        run.run_state,
                                        RunState::Starting | RunState::Queued
                                    )
                            })
                            .map(|run| ResumedRunAnswer {
                                run_id: run.run_id,
                                turn: if run.run_state == RunState::Running
                                    && !run.open_turns.is_empty()
                                {
                                    ProviderTurnAnswer::StillRunning
                                } else {
                                    ProviderTurnAnswer::Waiting
                                },
                            })
                            .collect::<Vec<_>>(),
                    )
                })
                .await?
        } else {
            runs
        };
        // A resumed process can hold early frames even when no run needs a comparison.
        if let Err(error) = (self.deps.resumed_runs)(
            ResumedBinding {
                session_id,
                binding_id: binding_id.clone(),
            },
            predecessor.provider_name.clone(),
            runs,
        )
        .await
        {
            if let Some((opened_id, _)) = opened {
                self.deps.binding_cursors.forget_binding(&opened_id);
            }
            return Err(SessionDirectoryProviderPortError::ResumedRuns(error));
        }
        // The hold of the binding recorded, kept until the record lands or this call ends.
        let _unrecorded = match opened {
            Some((opened_id, unrecorded)) if opened_id == binding_id => unrecorded,
            opened => {
                // The binding the opening opened is never recorded.
                if let Some((opened_id, _)) = opened {
                    self.deps.binding_cursors.forget_binding(&opened_id);
                }
                // A process already up on the leg's own binding, which another resume recorded,
                // is answered with that binding: nothing new is opened or recorded.
                if predecessor.id == binding_id {
                    return Ok(());
                }
                self.deps
                    .binding_cursors
                    .open_relaunch(session_id, &predecessor, binding_id.clone())
                    .await?
            }
        };
        // A provider that continued the conversation in a new one left the old one behind.
        let left_conversations =
            LeftConversation::of_relaunch(session_id, &predecessor, resume_handle.as_str())
                .into_iter()
                .collect();
        self.deps
            .binding_cursors
            .record_relaunch(RuntimeBindingRelaunch {
                returning_payer: None,
                live_route,
                predecessor_id: predecessor.id,
                binding_id,
                resume_handle: resume_handle.as_str().to_owned(),
                spawned_version,
                left_conversations,
            })
            .await?;
        Ok(())
    }
}

// The row values set in the app on `provider`'s rows, empty where none is set.
fn row_values_of(settings: &ProviderSettingValues, provider: &ProviderId) -> ProviderRowValues {
    settings.as_map().get(provider).cloned().unwrap_or_default()
}

#[cfg(test)]
mod tests;
