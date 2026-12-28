//! A conversation a workflow or another agent opens alongside the lead in the same session.
//! A run holds the conversation through its close. Opening and last close serialize per agent.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::{
    AgentDefinitionId, AgentHooks, AgentId, AgentNativeAccess, AgentNativeRole, ToolName,
};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::events::{
    ProviderWarningSource, SessionNotice, SessionNoticePostedPayload,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;

use crate::callback_tools::tasks;
use crate::driver::contract::error::{DriverError, read_provider_words};
use crate::driver::contract::params_and_results::SpawnedVersionBindingCarriers;
use crate::driver::error_causes::{read_provider_failure_words, session_process_unavailable};
use crate::driver::run_control::{OverrideDenialParams, ResumeRunParams};
use crate::driver::session_control::{
    CreateSessionParams, DriverGoalResult, DriverResumeResult, ProviderSessionHandle,
    ResumeSessionParams, SessionGoalTarget,
};
use crate::driver::{SessionSpawnContext, SessionSpawnContextResolver};
use crate::installation::same_place;
use crate::port::inbound_dispatch::InboundDispatch;
use crate::run::delivery::InboundDelivery;
use crate::runtime_binding::store::RuntimeBinding;
use crate::wsl::GuestHome;

pub mod memory;

/// A hand-back changed the effective payer before the driver took this opening.
/// The caller can read the binding again because no input has been submitted.
#[derive(Debug, thiserror::Error)]
#[error("the agent's account changed before opening")]
pub struct AgentPayerChanged;

impl From<AgentPayerChanged> for DriverError {
    fn from(error: AgentPayerChanged) -> Self {
        Self::Internal(Box::new(error))
    }
}

/// Operations on independent conversations opened for agents and workflow steps.
pub trait AgentRunDriver {
    /// Opens or resumes a conversation apart from the lead. Its binding precedes the first turn.
    fn open_agent_run(
        &self,
        params: OpenAgentRunParams,
    ) -> BoxFuture<'_, Result<ProviderSessionHandle, DriverError>>;

    /// Waits out a relaunch and fails if the agent no longer has a live conversation.
    fn settle_agent(&self, agent_id: AgentId) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Unbinds one run, closing the agent's conversation after its last run.
    fn close_agent_run(&self, run_id: RunId) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Whether admitting this agent starts another process on the named account.
    fn starts_agent_process(
        &self,
        agent_id: AgentId,
        provider_account_id: ProviderAccountId,
        opening: Option<&CreateSessionParams>,
        workspace: Option<&AgentWorkspace>,
    ) -> BoxFuture<'_, bool>;

    /// Whether this driver can restore an absent independent conversation
    /// solely to deliver a native helper's approval.
    fn needs_helper_resume(&self, _agent_id: AgentId) -> bool {
        false
    }

    /// The live process to measure for this agent, when the driver can observe one.
    fn agent_process_id(&self, agent_id: AgentId) -> Option<u32>;
}

#[cfg(any(test, feature = "test-support"))]
impl AgentRunDriver for super::contract::MockProviderDriver {
    fn open_agent_run(
        &self,
        _params: OpenAgentRunParams,
    ) -> BoxFuture<'_, Result<ProviderSessionHandle, DriverError>> {
        unreachable!("independent runs need an agent driver")
    }

    fn settle_agent(&self, _agent_id: AgentId) -> BoxFuture<'_, Result<(), DriverError>> {
        unreachable!("no independent conversation was opened")
    }

    fn close_agent_run(&self, _run_id: RunId) -> BoxFuture<'_, Result<(), DriverError>> {
        unreachable!("no independent conversation was opened")
    }

    fn starts_agent_process(
        &self,
        _agent_id: AgentId,
        _account: ProviderAccountId,
        _opening: Option<&CreateSessionParams>,
        _workspace: Option<&AgentWorkspace>,
    ) -> BoxFuture<'_, bool> {
        Box::pin(std::future::ready(false))
    }

    fn agent_process_id(&self, _agent_id: AgentId) -> Option<u32> {
        None
    }
}

/// The definition captured when the session or independent agent started.
#[derive(Clone, PartialEq, Eq)]
pub struct AgentSettings {
    /// Native-file access rules, used only by the matching driver.
    pub native_access: Option<AgentNativeAccess>,
    /// The selected provider's own role and its source for any private declarations.
    pub native_role: Option<(AgentDefinitionId, AgentNativeRole)>,
    /// The configured hooks.
    pub hooks: Option<AgentHooks>,
    /// The chosen scope and folder survive a restart even when memory is switched off.
    pub memory: Option<memory::AgentMemory>,
    /// Stops the agent after this many model rounds.
    pub turn_cap: Option<SafeInt<1>>,
    /// Absent allows defaults, empty allows no tools.
    pub tool_allowlist: Option<Vec<ToolName>>,
    /// Instructions from the saved definition, independent of the current memory switch.
    pub instructions: String,
}

/// The checkout's own placement and environment when a workflow runs in a named project.
#[derive(Clone)]
pub struct AgentWorkspace {
    /// The prepared root admitted for this workflow.
    pub working_folder: Option<PathBuf>,
    /// The project's registration at admission. A detached or replaced mount loses its notes.
    pub project: Option<sidekicks_workspace::project::records::AttachedProjectRoot>,
    /// The mount that determines which process server to use.
    pub place: Option<sidekicks_contracts::place::Place>,
    /// The workflow project's environment, empty for a run with no project.
    pub project_rows: Vec<sidekicks_contracts::machine::settings::EnvironmentRow>,
}

impl std::fmt::Debug for AgentWorkspace {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentWorkspace")
            .field("place", &self.place)
            .finish_non_exhaustive()
    }
}

/// The queue reserves this binding before opening a provider conversation and
/// releases its admission after recording the payer or abandoning the opening.
#[derive(Clone)]
pub struct OpeningBinding {
    /// The binding that will be published for this opening.
    pub id: RuntimeBindingId,
    /// The payer held through publication.
    pub admission: BindingAdmission,
}

impl OpeningBinding {
    /// Start with the id of the provisional cursor.
    pub fn new(id: RuntimeBindingId) -> Self {
        Self {
            id,
            admission: BindingAdmission::default(),
        }
    }
}

/// A driver's payer reservation for a single opening, including cold resumes.
#[derive(Clone, Default)]
pub struct BindingAdmission(Arc<OnceLock<Box<dyn Send + Sync>>>);

impl BindingAdmission {
    /// Keep the driver's original payer admission until the queue finishes publication.
    pub fn hold(&self, lease: impl Send + Sync + 'static) {
        let _ = self.0.set(Box::new(lease));
    }
}

/// The admitted run and its fixed settings. The caller stores the returned handle before starting
/// the turn and closes the run even if the binding write or turn start fails.
pub struct OpenAgentRunParams {
    /// The binding the run starts under, held through publication.
    pub opening: OpeningBinding,
    /// The agent, owning session, admitted account, permission level and launch settings.
    pub session: CreateSessionParams,
    /// The agent's name in this session, including on a later automatic resume.
    pub name: ToolName,
    /// The run to route to this conversation.
    pub run_id: RunId,
    /// Keeps deliveries on this route attributable until the route is released.
    pub delivery: Arc<()>,
    /// The root prepared for this run.
    pub working_folder: PathBuf,
    /// Present when a workflow binds a workspace independently of the session.
    pub workspace: Option<Arc<AgentWorkspace>>,
    /// The run's common git folder, absent for a run outside git.
    pub git_common_folder: Option<PathBuf>,
    /// The goal to set on the first turn of a new conversation.
    pub goal: Option<String>,
    /// A previous binding of this agent to resume in place.
    pub resume: Option<ProviderSessionHandle>,
}

/// The settings every launch of a conversation apart from the lead keeps.
#[derive(Debug)]
pub struct AgentRunSettings {
    /// The agent holding the conversation.
    pub agent_id: AgentId,
    /// The name shown with notices for this independent conversation.
    pub name: ToolName,
    // Recovery can run without an opening request. Keep the driver's resolver reachable
    // without retaining the daemon or a snapshot of its account and memory settings.
    resolver: Weak<dyn SessionSpawnContextResolver>,
    /// The prepared root that remains fixed even if the parent session moves.
    pub working_folder: PathBuf,
    /// Present when a workflow binds a workspace independently of the session.
    pub workspace: Option<Arc<AgentWorkspace>>,
    /// The prepared root's repository, absent outside git.
    pub git_common_folder: Option<PathBuf>,
    /// Settings captured when the agent started.
    pub agent_settings: Option<AgentSettings>,
}

impl AgentRunSettings {
    /// Resolve fresh session settings at the agent's own fixed checkout. Fails if the
    /// daemon is gone or the session, account or workspace cannot be read.
    pub async fn resolve_context(
        &self,
        session_id: SessionId,
        account: &ProviderAccountId,
    ) -> Result<SessionSpawnContext, Box<dyn std::error::Error + Send + Sync>> {
        self.resolver
            .upgrade()
            .ok_or_else(|| session_process_unavailable(session_id))?
            .resolve_agent_spawn_context(
                session_id,
                account.clone(),
                self.working_folder.clone(),
                self.git_common_folder.clone(),
                self.workspace.clone(),
            )
            .await
    }

    fn matches_checkout(
        &self,
        working_folder: &Path,
        git_common_folder: Option<&Path>,
        workspace: Option<&AgentWorkspace>,
    ) -> bool {
        self.working_folder == working_folder
            && self.git_common_folder.as_deref() == git_common_folder
            && match (self.workspace.as_deref(), workspace) {
                (None, None) => true,
                (Some(active), Some(next)) => {
                    active.working_folder == next.working_folder
                        && active.project == next.project
                        && same_place(active.place.as_ref(), next.place.as_ref())
                        && active.project_rows == next.project_rows
                }
                _ => false,
            }
    }

    /// Confirm the same prepared checkout and notes mount after resolving the new run.
    pub fn matches_storage(
        &self,
        directory: &Path,
        active: Option<&GuestHome>,
        selected: Option<&GuestHome>,
    ) -> bool {
        self.working_folder == directory
            && match (active, selected) {
                (None, None) => true,
                (Some(owner), Some(next)) => owner.shares_storage(next),
                _ => false,
            }
    }
}

// Instructions, memory and saved hooks can all carry private text.
impl std::fmt::Debug for AgentSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentSettings")
            .field("turn_cap", &self.turn_cap)
            .field("tool_allowlist", &self.tool_allowlist)
            .finish_non_exhaustive()
    }
}

impl AgentSettings {
    /// The saved instructions with only the active memory head.
    pub fn instructions(&self) -> std::borrow::Cow<'_, str> {
        match &self.memory {
            Some(memory) => memory.with_instructions(&self.instructions),
            None => std::borrow::Cow::Borrowed(&self.instructions),
        }
    }

    /// A writable folder only while notes are enabled.
    pub fn memory_folder(&self) -> Option<&std::path::Path> {
        self.memory
            .as_ref()
            .and_then(memory::AgentMemory::active_folder)
    }

    /// Align the next launch with its switch. An enabled launch takes a fresh head and
    /// propagates any failure to read it.
    pub async fn apply_memory_switch(
        &mut self,
        enabled: bool,
        guest: Option<&crate::wsl::GuestHome>,
    ) -> std::io::Result<()> {
        if let Some(memory) = &mut self.memory {
            if enabled {
                memory
                    .enable(guest.map(|home| (&home.place, home.mounted_data.as_path())))
                    .await?;
            } else {
                memory.disable();
            }
        }
        Ok(())
    }

    /// A task control belongs to the call that produced its handle and checks the calling
    /// agent when it runs. The saved list governs only independently selectable tools.
    pub fn allows_callback(&self, name: &str) -> bool {
        is_task_control(name) || self.allows_tool(name)
    }

    /// Whether the agent admits this tool, or uses provider defaults.
    pub fn allows_tool(&self, name: &str) -> bool {
        self.tool_allowlist
            .as_ref()
            .is_none_or(|list| list.iter().any(|tool| tool.as_str() == name))
    }
}

/// These controls authorize against an existing task handle, independently of tool selection.
pub fn is_task_control(name: &str) -> bool {
    matches!(name, tasks::OUTPUT | tasks::STOP)
}

/// Opening a conversation or resuming one, using the same paths as the session's own lead.
pub enum AgentConversationStart {
    /// Open a fresh conversation.
    Create(Box<CreateSessionParams>),
    /// Resume the agent's recorded conversation, keeping its provider id and metadata.
    Resume(Box<(ResumeSessionParams, ProviderSessionHandle)>),
}

/// The independent agent's handle as recorded, including a fork or account move
/// since its previous run opened. A leg without a resume handle cannot be reopened.
pub fn stored_agent_handle(leg: RuntimeBinding) -> Option<ProviderSessionHandle> {
    let resume_handle = leg.resume_handle?;
    Some(ProviderSessionHandle {
        resolved_model: None,
        provider_session_id: resume_handle.clone(),
        resume_handle,
        spawned_version: SpawnedVersionBindingCarriers {
            cli_version: leg.cli_version,
            resolved_executable_path: PathBuf::from(leg.resolved_executable_path),
        },
        runtime_metadata: leg.runtime_metadata,
    })
}

/// Converts the provider's resumed handle, failing without substitution when it did not resume.
pub fn resumed_agent_handle(
    mut handle: ProviderSessionHandle,
    result: DriverResumeResult,
) -> Result<ProviderSessionHandle, DriverError> {
    match result {
        DriverResumeResult::Resumed {
            resume_handle,
            spawned_version,
            live_route,
            ..
        } => {
            live_route.apply(&mut handle.runtime_metadata);
            resume_handle.as_str().clone_into(&mut handle.resume_handle);
            handle.spawned_version = spawned_version;
            Ok(handle)
        }
        DriverResumeResult::Failed {
            failure,
            provider_failure_detail,
            ..
        } => Err(DriverError::Internal(
            provider_failure_detail
                .map_or(
                    failure,
                    sidekicks_contracts::wire::text::FreeFormText::into_string,
                )
                .into(),
        )),
        DriverResumeResult::Deferred { .. } => Err(DriverError::Internal(
            "The provider deferred the agent's conversation.".into(),
        )),
    }
}

/// Both leads and independent conversations have already taken their first message
/// when the goal is installed. A goal failure is a warning about that conversation.
pub fn initial_goal_warning(
    session_id: SessionId,
    result: Result<DriverGoalResult, DriverError>,
) -> Option<SessionNotice> {
    let (explanation, details) = match result {
        Ok(DriverGoalResult::Applied {}) => return None,
        Ok(DriverGoalResult::Read { .. } | DriverGoalResult::Edit(_)) => (None, None),
        Ok(DriverGoalResult::Degraded { fallback_action }) => {
            (fallback_action.map(|words| words.into_string()), None)
        }
        Err(error) => {
            tracing::warn!(
                %session_id,
                error = &error as &(dyn std::error::Error + 'static),
                "the saved agent's goal failed"
            );
            let details = read_provider_failure_words(&error).cloned();
            let refusal = match &error {
                DriverError::Refused(refusal) => Some(refusal.as_ref()),
                DriverError::Unanswered(error) => Some(&error.refusal),
                _ => None,
            };
            let explanation = refusal.and_then(|refusal| {
                error
                    .fallback_action()
                    .map(str::to_owned)
                    .or_else(|| details.is_none().then(|| refusal.message.clone()))
            });
            (explanation, details)
        }
    };
    let mut text = "Couldn’t set the saved Sidekick’s goal".to_owned();
    if let Some(reason) = explanation {
        text.push_str(" · ");
        text.push_str(&reason);
    }
    Some(SessionNotice::ProviderWarning {
        session_id,
        source: ProviderWarningSource::Warning,
        text: read_provider_words(&text),
        details,
    })
}

/// Post a late refusal on the session. Returning a start failure would offer the already
/// accepted message for delivery again.
pub async fn report_initial_goal(
    dispatch: &dyn InboundDispatch,
    session_id: SessionId,
    result: Result<DriverGoalResult, DriverError>,
) {
    if let Some(warning) = initial_goal_warning(session_id, result)
        && let Err(error) = dispatch
            .dispatch(InboundDelivery::SessionNotice {
                session_id,
                notice: SessionNoticePostedPayload::Notice(warning),
            })
            .await
    {
        tracing::warn!(%session_id, %error, "could not report the saved goal failure");
    }
}

fn agent_resume(
    session: CreateSessionParams,
    binding_id: RuntimeBindingId,
    handle: &ProviderSessionHandle,
) -> ResumeSessionParams {
    ResumeSessionParams {
        planning_transcript: None,
        admission: session.opening.map(|binding| binding.admission),
        session_id: session.session_id,
        binding_id,
        agent_id: session.agent_id,
        resume_handle: handle.resume_handle.clone(),
        runtime_metadata: handle.runtime_metadata.clone(),
        model: session.model,
        larger_window: session.larger_window,
        mode: session.mode,
        execution_posture: session.execution_posture,
        output_speed: session.output_speed,
        effort: session.effort,
        options: session.options,
        row_values: session.row_values,
        callback_tools: session.callback_tools,
        agent_settings: session.agent_settings,
        agent_pack: session.agent_pack,
        subagent_policy: session.subagent_policy,
        auto_compact_percent: session.auto_compact_percent,
        tool_servers: session.tool_servers,
        output_schema: session.output_schema,
        provider_account_id: session.provider_account_id,
        on_mcp_server_status: session.on_mcp_server_status,
        kept_schedules: Vec::new(),
        live_runs: Vec::new(),
        held_run_continue: None,
    }
}

struct Conversation<Parts> {
    session_id: SessionId,
    settings: Arc<AgentRunSettings>,
    handle: Arc<ProviderSessionHandle>,
    parts: Arc<Parts>,
    goal: Option<String>,
}

// Each run keeps the handle passed to its binding writer. A later opening of
// the same agent can return a different thread before this run's first turn.
struct AgentBinding {
    _delivery: Arc<()>,
    agent_id: AgentId,
    binding_id: RuntimeBindingId,
    handle: Arc<ProviderSessionHandle>,
}

struct Routes<Parts> {
    agents: HashMap<AgentId, Conversation<Parts>>,
    runs: HashMap<RunId, AgentBinding>,
}

/// The running agents of one driver, each with its own live state and normalizer.
pub struct AgentRuns<Parts> {
    transitions: KeyedLock<AgentId>,
    routes: Mutex<Routes<Parts>>,
}

impl<Parts> Default for AgentRuns<Parts> {
    fn default() -> Self {
        Self {
            transitions: KeyedLock::new(),
            routes: Mutex::new(Routes {
                agents: HashMap::new(),
                runs: HashMap::new(),
            }),
        }
    }
}

impl<Parts> AgentRuns<Parts> {
    /// Binds an admitted run to its agent's conversation. Fails as the prepared root's read,
    /// launch or resume fails, or if another session or checkout owns it. The driver
    /// verifies the effective payer when it opens the conversation.
    pub async fn open<Opening>(
        &self,
        params: OpenAgentRunParams,
        resolver: &Arc<dyn SessionSpawnContextResolver>,
        launch: impl FnOnce(
            Arc<AgentRunSettings>,
            AgentConversationStart,
            Option<Arc<Parts>>,
        ) -> Opening,
    ) -> Result<ProviderSessionHandle, DriverError>
    where
        Opening: Future<Output = Result<(Arc<Parts>, ProviderSessionHandle), DriverError>>,
    {
        let OpenAgentRunParams {
            opening,
            mut session,
            name,
            run_id,
            delivery,
            goal,
            working_folder,
            workspace,
            git_common_folder,
            resume,
        } = params;
        let agent_id = session.agent_id;
        let session_id = session.session_id;
        let _hold = self.transitions.acquire(agent_id).await;
        let (settings, existing, resume) = {
            let routes = lock(&self.routes);
            if let Some(live) = routes.agents.get(&agent_id) {
                // A relaunch still reads the original prepared checkout from its driver parts.
                if live.session_id != session_id
                    || !live.settings.matches_checkout(
                        &working_folder,
                        git_common_folder.as_deref(),
                        workspace.as_deref(),
                    )
                {
                    return Err(session_process_unavailable(session_id).into());
                }
                (
                    Arc::clone(&live.settings),
                    Some(Arc::clone(&live.parts)),
                    Some((*live.handle).clone()),
                )
            } else {
                let settings = Arc::new(AgentRunSettings {
                    agent_id,
                    name,
                    resolver: Arc::downgrade(resolver),
                    working_folder,
                    workspace,
                    git_common_folder,
                    agent_settings: session.agent_settings.clone(),
                });
                (settings, None, resume)
            }
        };
        let goal = goal.filter(|_| resume.is_none());
        let binding_id = opening.id.clone();
        session.opening = Some(opening);
        let start = match resume {
            None => AgentConversationStart::Create(Box::new(session)),
            Some(handle) => AgentConversationStart::Resume(Box::new((
                agent_resume(session, binding_id.clone(), &handle),
                handle,
            ))),
        };
        let (parts, handle) = launch(Arc::clone(&settings), start, existing).await?;
        let opened = Arc::new(handle.clone());
        let mut routes = lock(&self.routes);
        if let Some(live) = routes.agents.get_mut(&agent_id) {
            // The previous run could have taken its goal while the resume was in flight.
            // Only the first successful turn takes it, even across a process replacement.
            live.handle = Arc::clone(&opened);
            live.parts = parts;
        } else {
            routes.agents.insert(
                agent_id,
                Conversation {
                    session_id,
                    settings,
                    handle: Arc::clone(&opened),
                    parts,
                    goal,
                },
            );
        }
        routes.runs.insert(
            run_id,
            AgentBinding {
                _delivery: delivery,
                agent_id,
                binding_id,
                handle: opened,
            },
        );
        Ok(handle)
    }

    /// The live conversation and the resume a new run would ask it for, for memory admission.
    pub fn live_resume(
        &self,
        opening: &CreateSessionParams,
    ) -> Option<(Arc<Parts>, ResumeSessionParams)> {
        let (parts, binding, handle) = {
            let routes = lock(&self.routes);
            let live = routes.agents.get(&opening.agent_id)?;
            if live.session_id != opening.session_id {
                return None;
            }
            let binding = routes
                .runs
                .values()
                .find(|binding| binding.agent_id == opening.agent_id)?;
            (
                Arc::clone(&live.parts),
                binding.binding_id.clone(),
                (*live.handle).clone(),
            )
        };
        Some((parts, agent_resume(opening.clone(), binding, &handle)))
    }

    /// Releases the run if still bound. Only the final release waits for the conversation to close.
    pub async fn close<Closing>(
        &self,
        run_id: RunId,
        close: impl FnOnce(SessionId, Arc<Parts>) -> Closing,
    ) where
        Closing: Future<Output = ()>,
    {
        let Some(agent_id) = lock(&self.routes)
            .runs
            .get(&run_id)
            .map(|binding| binding.agent_id)
        else {
            return;
        };
        let _hold = self.transitions.acquire(agent_id).await;
        let live = {
            let mut routes = lock(&self.routes);
            if routes.runs.remove(&run_id).is_none() {
                return;
            }
            if routes
                .runs
                .values()
                .any(|binding| binding.agent_id == agent_id)
            {
                return;
            }
            routes.agents.remove(&agent_id)
        };
        if let Some(live) = live {
            close(live.session_id, live.parts).await;
        }
    }

    /// Snapshot each independent conversation of one session once. Several runs
    /// can share one process. Callers can do I/O after the route lock is released.
    pub fn session_parts(&self, session_id: SessionId) -> Vec<Arc<Parts>> {
        lock(&self.routes)
            .agents
            .values()
            .filter(|live| live.session_id == session_id)
            .map(|live| Arc::clone(&live.parts))
            .collect()
    }

    /// Snapshot every live independent conversation once, even when several runs share it.
    pub fn all_parts(&self) -> Vec<Arc<Parts>> {
        lock(&self.routes)
            .agents
            .values()
            .map(|live| Arc::clone(&live.parts))
            .collect()
    }

    /// Every run still bound, for shutdown.
    pub fn bound_runs(&self) -> Vec<RunId> {
        lock(&self.routes).runs.keys().copied().collect()
    }

    /// The agent's live conversation and the session it delivers into.
    pub fn live(&self, agent_id: AgentId) -> Option<(SessionId, Arc<Parts>)> {
        let routes = lock(&self.routes);
        let live = routes.agents.get(&agent_id)?;
        Some((live.session_id, Arc::clone(&live.parts)))
    }

    /// Resolves an addressed goal without ever falling back to the lead if a helper ended.
    pub fn goal_conversation(
        &self,
        target: SessionGoalTarget,
        lead: &Arc<Parts>,
    ) -> Result<Arc<Parts>, DriverError> {
        let Some(agent) = target.independent_agent else {
            return Ok(Arc::clone(lead));
        };
        self.live(agent)
            .filter(|(session, _)| *session == target.session_id)
            .map(|(_, parts)| parts)
            .ok_or_else(|| session_process_unavailable(target.session_id).into())
    }

    /// The conversation bound to this run, absent on the session's own provider leg.
    pub fn running(&self, run_id: RunId) -> Option<Arc<Parts>> {
        let routes = lock(&self.routes);
        let binding = routes.runs.get(&run_id)?;
        Some(Arc::clone(&routes.agents.get(&binding.agent_id)?.parts))
    }

    /// Resolve the recorded agent and conversation. A native helper can outlive its
    /// original parent run, so its driver must check the helper itself on that process.
    pub fn approval_conversation(
        &self,
        params: &OverrideDenialParams,
        lead: &Arc<Parts>,
    ) -> Result<Arc<Parts>, DriverError> {
        let Some(owner) = &params.independent else {
            return Ok(Arc::clone(lead));
        };
        let unavailable = || session_process_unavailable(params.session_id);
        if owner.opening.as_ref().is_some_and(|opening| {
            params.helper_parent.is_some()
                || opening.agent_id != owner.agent_id
                || opening.binding_id != owner.binding_id
        }) {
            return Err(unavailable().into());
        }
        let routes = lock(&self.routes);
        let live = routes
            .agents
            .get(&owner.agent_id)
            .filter(|live| {
                live.session_id == params.session_id
                    && Some(&live.handle.resume_handle) == params.resume_handle.as_ref()
            })
            .ok_or_else(unavailable)?;
        if params.helper_parent.is_none()
            && !routes.runs.get(&owner.run_id).is_some_and(|run| {
                run.agent_id == owner.agent_id
                    && run.binding_id == owner.binding_id
                    && live.handle.resume_handle == run.handle.resume_handle
            })
        {
            return Err(unavailable().into());
        }
        Ok(Arc::clone(&live.parts))
    }

    /// Checks the run route the driver resolved before it releases a pause. A helper can
    /// outlive the run that opened its conversation. In that case the helper's own route
    /// must still name a live independent process of the same session.
    pub fn check_resume(
        &self,
        params: &ResumeRunParams,
        parts: &Arc<Parts>,
    ) -> Result<(), DriverError> {
        let Some(owner) = params.independent_owner else {
            return Ok(());
        };
        let routes = lock(&self.routes);
        let matches = |live: &Conversation<Parts>| {
            live.session_id == params.session_id && Arc::ptr_eq(&live.parts, parts)
        };
        let owned = match routes.runs.get(&owner) {
            Some(run) => routes.agents.get(&run.agent_id).is_some_and(matches),
            None => owner != params.run_id && routes.agents.values().any(matches),
        };
        if !owned {
            return Err(session_process_unavailable(params.session_id).into());
        }
        Ok(())
    }

    /// The handle recorded for this run's opening, even if the agent has since
    /// moved to a different conversation. A replacement binding owns its own route.
    pub fn opened_handle(
        &self,
        run_id: RunId,
        binding_id: &RuntimeBindingId,
    ) -> Option<Arc<ProviderSessionHandle>> {
        let routes = lock(&self.routes);
        let binding = routes.runs.get(&run_id)?;
        (&binding.binding_id == binding_id).then(|| Arc::clone(&binding.handle))
    }

    /// A command listing belongs to one independent conversation even between turns.
    /// Sessions and live bindings must agree before and after a provider read.
    pub fn command_writer(
        &self,
        session: SessionId,
        agent: AgentId,
        binding: &RuntimeBindingId,
    ) -> Option<Arc<Parts>> {
        let (owner, parts) = self.live(agent)?;
        (owner == session
            && self
                .for_binding(binding)
                .is_some_and(|writer| Arc::ptr_eq(&writer, &parts)))
        .then_some(parts)
    }

    /// Command control arrives by binding even after a different agent started in this session.
    pub fn for_binding(&self, binding_id: &RuntimeBindingId) -> Option<Arc<Parts>> {
        let routes = lock(&self.routes);
        let binding = routes
            .runs
            .values()
            .find(|binding| &binding.binding_id == binding_id)?;
        Some(Arc::clone(&routes.agents.get(&binding.agent_id)?.parts))
    }

    /// Finds the conversation that owns a provider's tool call or a native helper's run.
    pub fn find(&self, mut matches: impl FnMut(&Parts) -> bool) -> Option<Arc<Parts>> {
        self.find_map(|parts| matches(parts).then(|| Arc::clone(parts)))
    }

    /// Finds the first answer a live agent has for a native tool or thread.
    pub fn find_map<Answer>(
        &self,
        mut read: impl FnMut(&Arc<Parts>) -> Option<Answer>,
    ) -> Option<Answer> {
        lock(&self.routes)
            .agents
            .values()
            .find_map(|live| read(&live.parts))
    }

    /// Takes the preflighted objective for installation once the first turn has started.
    pub fn take_goal(&self, run_id: RunId) -> Option<String> {
        let mut routes = lock(&self.routes);
        let agent_id = routes.runs.get(&run_id)?.agent_id;
        routes.agents.get_mut(&agent_id)?.goal.take()
    }
}
