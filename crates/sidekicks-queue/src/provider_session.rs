//! First admission opens or resumes the session's provider conversation. The driver can restart
//! a process that stayed down. Each run gets a binding on the session's current leg.
//! The transition lock serializes opens, restarts, binding writes, level and mode changes, and
//! process exits. A close holds it through `session.closed` so no opening can revive the session.
//! This owner reports opens and closes to idle sleep and wakes a sleeping process on request.

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_contracts::approval::ApprovalRequestId;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::machine::settings::LastLeadModel;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::question::QuestionId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_platforms::Spawner;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    SessionProcessState, SpawnedVersionBindingCarriers,
};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::run_control::DaemonTurnProcess;
use sidekicks_provider::driver::session_control::{
    CloseSessionParams, CreateSessionParams, SessionAccountPin, SessionCloseCause,
};
use sidekicks_provider::driver::session_messages::{WriterRead, require_desktop_writer};
use sidekicks_provider::run::posture::{
    ExecutionPostureRejection, ExecutionPostureService, StoredSessionPosture,
    compose_execution_posture, compose_folderless_posture,
};
use sidekicks_provider::runtime_binding::store::{
    CreateRuntimeBindingInput, RuntimeBindingSpawnConfig, mint_runtime_binding_id,
};
use sidekicks_session::agent_tree::reattach::HELPER_REATTACH_STATEMENT_CAPACITY;
use sidekicks_session::agent_tree::sweep::AgentTreeSweep;
use sidekicks_session::directory::provider_port::{OpeningSource, SessionProviderOpening};
use sidekicks_session::idle_sleep::openings::SessionProcessFollower;
use sidekicks_session::run::agent::SessionLead;
use sidekicks_session::run::binding_cursors::RunBindingCursors;
use sidekicks_session::run::session_posture::SessionPostureSource;
use sidekicks_session::run::stored_leg::{read_agent_leg, returning_payer};
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::{PortRegistration, PortRegistrationError};
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::appender::SessionEventAppender;
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use tokio_util::sync::CancellationToken;

use crate::agent_switch::RunTarget;
use crate::provider_session::account_starts::{SessionAccountStarts, StartAccountHold};
use crate::provider_session::errors::ProviderSessionError;
use crate::provider_session::held_run_continue::{ContinueHands, OrphanedAnswerSource};
use crate::provider_session::resume::Relaunch;
use crate::provider_session::resumed_runs::ResumedRunsIngress;

pub mod account_starts;
mod agent;
pub mod auto_memory;
mod continue_refusal;
pub mod controls;
mod crash_loop_restart;
mod create;
pub mod errors;
pub mod hand_over;
pub mod held_run_continue;
pub mod held_tool_calls;
mod kept_turns;
mod ownership;
mod plan;
mod provider_missing;
mod provider_move;
pub mod resume;
pub mod resumed_runs;
mod terminal;
#[cfg(any(test, feature = "test-support"))]
pub mod test_opening;

/// The statements the provider sessions' reads prepare: a session's state, its live runs and their
/// open turns, their bindings, its mode, its level, its kept schedules and its place, and the read
/// of the helpers a relaunch re-attaches. Auto memory also reads the switch, every binding of
/// the session’s runs and the conversations it left. Writer checks include pending recovery briefs.
/// A returning provider also reads the latest account move.
pub const PROVIDER_SESSIONS_STATEMENT_CAPACITY: usize = 13 + HELPER_REATTACH_STATEMENT_CAPACITY;

/// A brief can open on a destination before the lead's binding changes.
#[derive(Clone, Copy)]
pub(crate) enum OpeningTarget<'a> {
    /// A driver can start its own turn only on its own provider. Keep its
    /// process requirement through binding, including on an already open process.
    Daemon(&'a ProviderId, DaemonTurnProcess),
    /// The lead chosen for the run. Its payer is resolved again at launch.
    Admitted(&'a RunTarget),
    /// A switch or recovery that must deliver its brief on this destination.
    HandOver(&'a RunTarget, Option<&'a hand_over::RecoveryHandOver>),
}

/// Composes a session's opening from its lead, on the account given, which its create carries,
/// with the tool servers the [`OpeningSource`] names. Fails when the session has no lead or no
/// workspace, or its repository's git folder cannot be read.
pub type ProviderSessionOpeningComposer = Arc<
    dyn Fn(
            SessionId,
            Option<SessionLead>,
            ProviderAccountId,
            OpeningSource,
        )
            -> BoxFuture<'static, Result<SessionProviderOpening, Box<dyn Error + Send + Sync>>>
        + Send
        + Sync,
>;

/// Reads the common git folder for Sandboxed, or `None` for a plain project.
/// Fails with [`GitFolderReadError::Unavailable`] when the session names no folder or git refuses
/// the one it names, and with [`GitFolderReadError::Failed`] when the reads fail.
pub type ProviderSessionGitFolderReader = Arc<
    dyn Fn(SessionId) -> BoxFuture<'static, Result<Option<FilesystemPath>, GitFolderReadError>>
        + Send
        + Sync,
>;

/// Why a session's git folder was not read.
#[derive(Debug, thiserror::Error)]
pub enum GitFolderReadError {
    /// The session names no folder to work in yet, or git refuses the one it names: no repository
    /// there, the folder gone or unreadable, or a repository git will not use.
    #[error("the session's repository folder is unavailable")]
    Unavailable(#[source] Box<dyn Error + Send + Sync>),
    /// The session's records could not be read, or git could not be run.
    #[error("the session's git folder could not be read")]
    Failed(#[source] Box<dyn Error + Send + Sync>),
}

/// What the provider sessions read, write and call.
pub struct ProviderSessionsDeps {
    /// The local device records a provider-selected model on the lead.
    pub machine_device_id: DeviceId,
    /// Commits an opening whose model needs no change event.
    pub writer: Arc<DatabaseWriter>,
    /// Keep an explicit effort once its provider has chosen the model it applies to.
    pub keep_resolved_effort:
        Arc<dyn Fn(SessionId, LastLeadModel) -> BoxFuture<'static, ()> + Send + Sync>,
    /// Home of the shared agent memory and each session's retained transcripts.
    pub data_folder: RemovalRoot,
    /// Resolve the receiving provider's running guest mount at delivery.
    pub spawner: Spawner,
    /// The read pool every read of a session's bindings, mode and level goes through.
    pub pool: Arc<DatabaseReadPool>,
    /// The appender a level or mode move is stored through, with the notice that tells every
    /// client of it.
    pub appender: Arc<SessionEventAppender>,
    /// Records each binding with its epoch cursor open: a new session's, opened before its
    /// provider runs, a run's on the session's leg, and the one a resume minted.
    pub binding_cursors: Arc<RunBindingCursors>,
    /// The drivers, and the contract version each declares.
    pub providers: Arc<ProviderRegistry>,
    /// Composes a session's opening from its lead.
    pub compose_opening: ProviderSessionOpeningComposer,
    /// Reads a session's git folder, where no process of the session is open to name it.
    pub read_git_folder: ProviderSessionGitFolderReader,
    /// The session-wide transition lock, which a session's close holds from its driver's close
    /// until its `session.closed` write; each opening, run binding, level or mode move and the
    /// forgetting of a process gone takes it.
    pub transition_lock: Arc<KeyedLock<SessionId>>,
    /// The idle sleep, told of each session whose process opens or resumes and each close.
    pub process_follower: Arc<dyn SessionProcessFollower>,
    /// The runs' resolved postures, which a level move carries to the session's moved posture and
    /// a close forgets.
    pub execution_postures: Arc<ExecutionPostureService>,
    /// Settles each run a resume named as the provider answered for it, before the resumed
    /// binding is recorded.
    pub resumed_runs: Arc<PortRegistration<Arc<dyn ResumedRunsIngress>>>,
    /// The answers to approval cards kept while no process held their session, which a held
    /// lead's continue carries.
    pub orphaned_approvals: Arc<dyn OrphanedAnswerSource<ApprovalRequestId>>,
    /// The answers to questions kept while no process held their session, which a held lead's
    /// continue carries.
    pub orphaned_questions: Arc<dyn OrphanedAnswerSource<QuestionId>>,
    /// The sweep that stops a session's live helpers before its process moves to another
    /// provider, registered once the interventions it stops through are built; held weakly, as
    /// those interventions hold the queue over these sessions.
    pub helper_sweep: Arc<PortRegistration<Weak<AgentTreeSweep>>>,
    /// Where each session's damaged history starts, which bounds the helpers a move reads.
    pub read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    /// The daemon's stop, once begun refusing every start before any driver call.
    pub stop: CancellationToken,
}

// A session this daemon opened, where its process stands as the driver answers, and that driver.
struct OpenedProcess {
    state: SessionProcessState,
    opened: OpenedSession,
    driver: Arc<dyn ProviderDriver>,
}

// One opened session: the provider it runs on, the posture its process runs at, which each of its
// runs is requested at, and its common git folder when the project has one.
#[derive(Clone)]
struct OpenedSession {
    provider: ProviderId,
    execution_posture: ExecutionPosture,
    git_folder: Option<FilesystemPath>,
}

// A conversation and its driver for cleanup without a running session.
struct StoredConversation {
    driver: Arc<dyn ProviderDriver>,
    provider_account_id: ProviderAccountId,
    conversation: String,
    runtime_metadata: Map<String, Value>,
}

/// Opens each session's provider session once per daemon process, at its first admission, and the
/// runtime binding of each run on it. A session holds one entry from its first admission until it
/// closes, its process is gone with no restart pending, or the daemon stops.
pub struct ProviderSessions {
    deps: ProviderSessionsDeps,
    opened: Mutex<HashMap<SessionId, OpenedSession>>,
    /// The answers handed to a driver and the writes the queue drains on stop.
    pub(crate) continues: ContinueHands,
    // The driver of each session's unrecorded fork whose close failed, which runs until a close
    // of it succeeds.
    unclosed_forks: Mutex<HashMap<SessionId, Arc<dyn ProviderDriver>>>,
    // The account switch each start waits on and each resume failed on a removed account asks.
    account_starts: PortRegistration<Arc<dyn SessionAccountStarts>>,
}

impl ProviderSessions {
    /// The provider sessions over `deps`, none open.
    pub fn new(deps: ProviderSessionsDeps) -> Self {
        Self {
            deps,
            opened: Mutex::new(HashMap::new()),
            continues: ContinueHands::default(),
            unclosed_forks: Mutex::new(HashMap::new()),
            account_starts: PortRegistration::new("session account starts"),
        }
    }

    /// Registers the account switch every start waits on while a sign-in or a reset holds its
    /// account, and that a resume failed on a removed account asks to follow its provider's
    /// current account. Fails once one is registered.
    pub fn register_account_starts(
        &self,
        starts: Arc<dyn SessionAccountStarts>,
    ) -> Result<(), PortRegistrationError> {
        self.account_starts.register(starts)
    }

    /// The epoch cursors of every session's bindings, which name the binding a session runs on now
    /// and fence an undo's conversation cut.
    pub(crate) fn binding_cursors(&self) -> &RunBindingCursors {
        &self.deps.binding_cursors
    }

    /// The posture the session's process runs at, which each of its runs is requested at: the open
    /// one's, else the one it opens at on `provider_account_id`. Fails with
    /// [`ProviderSessionError::NoPosture`] for a session whose lead runs at none, and as the
    /// opening's composition fails.
    pub(crate) async fn read_execution_posture(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        target: Option<&RunTarget>,
    ) -> Result<ExecutionPosture, ProviderSessionError> {
        if let Some(opened) = self.lock_opened().get(&session_id)
            && target.is_none_or(|target| opened.provider == target.lead.binding.provider_name)
        {
            return Ok(opened.execution_posture.clone());
        }
        posture_of(
            session_id,
            &self
                .compose(
                    session_id,
                    target.map(|target| target.lead.clone()),
                    provider_account_id,
                    OpeningSource::Composed,
                )
                .await?,
        )
    }

    /// Opens on the requested binding before a hand-over commits, or the run's current binding.
    /// Fails if the previous process cannot close or the new process cannot start and be recorded.
    pub(crate) async fn open(
        &self,
        session_id: SessionId,
        run_id: RunId,
        opening: Option<OpeningTarget<'_>>,
    ) -> Result<(), ProviderSessionError> {
        let (target, hand_over, recovery, expected) = match opening {
            Some(OpeningTarget::Daemon(provider, _)) => (None, false, None, Some(provider)),
            Some(OpeningTarget::Admitted(target)) => (Some(target), false, None, None),
            Some(OpeningTarget::HandOver(target, recovery)) => (Some(target), true, recovery, None),
            None => (None, false, None, None),
        };
        let mut account_hold: Option<StartAccountHold<'_>> = None;
        loop {
            let hold = self.hold_start(session_id).await?;
            let lead = if let Some(target) = target {
                target.lead.clone()
            } else {
                let agent = self.read_run_agent(session_id, run_id).await?;
                SessionLead {
                    agent_id: agent.agent_id,
                    binding: agent.binding,
                }
            };
            let provider = &lead.binding.provider_name;
            let opened_provider = self.opened_provider(session_id);
            // An account wait releases the transition. Recheck before any process change.
            if expected.is_some_and(|id| {
                id != provider || opened_provider.as_ref().is_some_and(|open| open != id)
            }) {
                return Err(ProviderSessionError::NotOpen { session_id });
            }
            self.close_held_fork(session_id).await?;
            let is_fresh = target.is_some_and(|target| target.is_fresh);
            if let Some(claim) = recovery {
                let driver = self.deps.providers.lookup(provider)?;
                let source = &claim.source;
                let (current, leg) = self
                    .read_resume_source(session_id, None)
                    .await?
                    .ok_or(ProviderSessionError::NoConversation { session_id })?;
                if !is_fresh
                    || current != lead
                    || leg.id != source.id
                    || leg.resume_handle != source.resume_handle
                    || leg.spawn_config.provider_account_id
                        != source.spawn_config.provider_account_id
                    || driver
                        .conversation_home(&leg)
                        .is_none_or(|home| driver.conversation_home(source).as_ref() != Some(&home))
                    || opened_provider
                        .as_ref()
                        .is_some_and(|opened| opened != provider)
                {
                    return Err(ProviderSessionError::NoConversation { session_id });
                }
            }
            if hand_over && is_fresh {
                // The recovery answer already compared the original record under
                // its run lock. A new conversation cannot inherit that record.
                require_desktop_writer(
                    session_id,
                    self.conversation_writer(session_id, WriterRead::Current)
                        .await?,
                )?;
            } else {
                self.require_writer(session_id, WriterRead::Current).await?;
            }
            if !is_fresh && opened_provider.as_ref() == Some(provider) {
                return self.check_reviewed(session_id, None).await;
            }
            let leg = if is_fresh {
                None
            } else {
                read_agent_leg(
                    &self.deps.pool,
                    &*self.deps.read_damaged_from_sequence,
                    session_id,
                    lead.agent_id,
                    provider.clone(),
                )
                .await?
            };
            // Stored conversations follow the driver's landing, including a failed switch.
            // A fresh recovery is tied to its source. Other first openings follow the
            // current choice even if the message waited at a gate or across a restart.
            let account = match leg.as_ref().or_else(|| recovery.map(|claim| &claim.source)) {
                Some(leg)
                    if hand_over && !is_fresh && lead.binding.provider_account_id.is_none() =>
                {
                    returning_payer(
                        &self.deps.pool,
                        &*self.deps.read_damaged_from_sequence,
                        session_id,
                        lead.agent_id,
                        leg,
                    )
                    .await?
                }
                Some(leg) => leg.spawn_config.provider_account_id.clone(),
                None => self.first_account(&lead).await?,
            };
            // Wait without blocking a close or holding the previous account. A move can change
            // the target while we wait, so check it again before stopping the old process.
            if account_hold
                .as_ref()
                .is_none_or(|held| !held.covers(provider, &account))
            {
                drop(hold);
                drop(account_hold.take());
                let resuming = !hand_over && leg.is_some();
                account_hold = self
                    .hold_lead_start(session_id, &lead, account, resuming)
                    .await?;
                continue;
            }
            if let Some(target) = &leg {
                self.deps
                    .providers
                    .lookup(&target.provider_name)?
                    .require_leg_writer(session_id, target, WriterRead::Current)
                    .await?;
            }
            if let Some(opened_provider) = opened_provider {
                self.close_moved_process(session_id, &opened_provider)
                    .await?;
            }
            if let Some(leg) = leg {
                // A failed binding fails this run alone. The resumed process stays open, so the
                // next admission binds to it without resuming it again.
                let changed = (account != leg.spawn_config.provider_account_id).then_some(account);
                self.relaunch(session_id, leg, Relaunch::Resume, lead, changed)
                    .await?;
                self.bind_run(&hold, run_id, target, expected).await?;
            } else {
                self.create(session_id, run_id, lead, account, hand_over, recovery)
                    .await?;
            }
            return Ok(());
        }
    }

    /// Binds the run to the open conversation and returns its id and the committed lead
    /// together, including any model the provider chose during launch.
    /// Fails if the process or conversation is missing or shutdown interrupts an idle start.
    /// A provider task cannot wait on a transition that might be calling it.
    pub(crate) async fn open_run_binding(
        &self,
        run_id: RunId,
        session_id: SessionId,
        opening: Option<OpeningTarget<'_>>,
    ) -> Result<(RuntimeBindingId, SessionLead), ProviderSessionError> {
        let expected = match opening {
            Some(OpeningTarget::Daemon(provider, _)) => Some(provider),
            Some(OpeningTarget::Admitted(_) | OpeningTarget::HandOver(..)) | None => None,
        };
        let (hold, _provider) = match opening {
            // A continue (no new target) still has unsent words.
            None
            | Some(
                OpeningTarget::Admitted(_)
                | OpeningTarget::Daemon(_, DaemonTurnProcess::OpenWhenAbsent),
            ) => self.hold_idle_turn(session_id, expected).await?,
            // The brief itself must settle before the destination can move.
            Some(
                OpeningTarget::HandOver(..) | OpeningTarget::Daemon(_, DaemonTurnProcess::LiveOnly),
            ) => {
                let hold = self.deps.transition_lock.acquire(session_id).await;
                self.refuse_ended(session_id).await?;
                (hold, None)
            }
            Some(OpeningTarget::Daemon(_, DaemonTurnProcess::ProviderStarted)) => {
                (self.try_hold_existing(session_id).await?, None)
            }
        };
        self.bind_run(&hold, run_id, None, expected).await
    }

    /// Keep the session on its current conversation without opening one. A caller
    /// holding the provider or queue must never wait on a transition that needs it.
    /// Refuse a busy, closed or deleting session before touching its provider.
    pub(crate) async fn try_hold_existing(
        &self,
        session_id: SessionId,
    ) -> Result<KeyHold<'_, SessionId>, ProviderSessionError> {
        let hold = self
            .deps
            .transition_lock
            .try_acquire(session_id)
            .map_err(|_wait| DriverError::SessionTurnInFlight { session_id })?;
        self.refuse_ended(session_id).await?;
        Ok(hold)
    }

    /// Refuses a start that waited for a session lock or a binding while shutdown began.
    pub(crate) fn refuse_stopping(
        &self,
        session_id: SessionId,
    ) -> Result<(), ProviderSessionError> {
        if self.deps.stop.is_cancelled() {
            return Err(ProviderSessionError::daemon_stopping(session_id));
        }
        Ok(())
    }

    /// Forgets a closed session's provider session, whose process its close ended, with what the
    /// posture service kept for it, and has the idle sleep forget it too.
    pub(crate) fn forget(&self, session_id: SessionId) {
        self.lock_opened().remove(&session_id);
        self.continues.forget(session_id);
        lock(&self.unclosed_forks).remove(&session_id);
        self.deps.execution_postures.forget_session(&session_id);
        self.deps.process_follower.forget_closed(session_id);
    }

    /// Closes the fork `driver` moved `session_id` onto for an undo's cut that the daemon did not
    /// record. The fork is forgotten as opened either way, so nothing is handed to it and the
    /// session's next admission opens it again on its source binding's conversation; one whose
    /// close fails is held until a later close of it succeeds, and no process opens for the
    /// session meanwhile. The caller holds no lock the driver's close appends under. Fails as the
    /// close does.
    pub(crate) async fn close_unrecorded_fork(
        &self,
        driver: Arc<dyn ProviderDriver>,
        session_id: SessionId,
    ) -> Result<(), DriverError> {
        let closed = driver
            .close_session(CloseSessionParams {
                session_id,
                cause: SessionCloseCause::UnrecordedOpening,
            })
            .await;
        if closed.is_err() {
            lock(&self.unclosed_forks).insert(session_id, driver);
        }
        self.lock_opened().remove(&session_id);
        self.deps
            .execution_postures
            .forget_moved_posture(&session_id);
        closed
    }

    /// Closes the unrecorded fork of `session_id` an earlier close left running, under the
    /// session's transition lock, so the session runs again on its source binding's conversation;
    /// a session holding none answers at once. Fails with [`ProviderSessionError::UnclosedFork`]
    /// while the close fails, the fork still held.
    pub(crate) async fn close_unclosed_fork(
        &self,
        session_id: SessionId,
    ) -> Result<(), ProviderSessionError> {
        let _hold = self.deps.transition_lock.acquire(session_id).await;
        self.close_held_fork(session_id).await
    }

    // `close_unclosed_fork` under the session's transition lock, which the caller took.
    async fn close_held_fork(&self, session_id: SessionId) -> Result<(), ProviderSessionError> {
        let Some(driver) = lock(&self.unclosed_forks).get(&session_id).cloned() else {
            return Ok(());
        };
        driver
            .close_session(CloseSessionParams {
                session_id,
                cause: SessionCloseCause::UnrecordedOpening,
            })
            .await
            .map_err(|closed| ProviderSessionError::UnclosedFork { session_id, closed })?;
        lock(&self.unclosed_forks).remove(&session_id);
        Ok(())
    }

    /// Whether this daemon opened `session_id`'s process: created, resumed or joined, and not
    /// deferred, closed or forgotten since.
    pub(crate) fn is_opened(&self, session_id: SessionId) -> bool {
        self.lock_opened().contains_key(&session_id)
    }

    fn opened_provider(&self, session_id: SessionId) -> Option<ProviderId> {
        self.lock_opened()
            .get(&session_id)
            .map(|opened| opened.provider.clone())
    }

    // Records `session_id`'s process as opened in this daemon, and the idle sleep follows it awake.
    fn record_opened(&self, session_id: SessionId, opened: OpenedSession) {
        self.lock_opened().insert(session_id, opened);
        self.deps.process_follower.follow_awake(session_id);
    }

    /// Forgets the session's provider session once its process is gone and its driver answers,
    /// under the session's transition lock, that none comes back until the daemon opens it, so the
    /// next admission opens it again from the store; a process the driver brings back keeps it.
    /// Fails with [`ProviderSessionError::Provider`] when no driver answers the provider it opened
    /// on.
    pub(crate) async fn forget_gone_process(
        &self,
        session_id: SessionId,
    ) -> Result<(), ProviderSessionError> {
        let _hold = self.deps.transition_lock.acquire(session_id).await;
        let state = self.process_state(session_id)?.map(|process| process.state);
        match state {
            // The session is not closed, so the idle sleep keeps its stored timed fires.
            Some(SessionProcessState::Down | SessionProcessState::StoppedAfterCrashLoop) => {
                self.lock_opened().remove(&session_id);
                self.deps
                    .execution_postures
                    .forget_moved_posture(&session_id);
            }
            Some(SessionProcessState::Live | SessionProcessState::Restarting) | None => {}
        }
        Ok(())
    }

    // `open_run_binding` under the session's `hold`, which the caller took.
    async fn bind_run(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        target: Option<&RunTarget>,
        expected: Option<&ProviderId>,
    ) -> Result<(RuntimeBindingId, SessionLead), ProviderSessionError> {
        let session_id = *hold.key();
        let provider = self.require_turn_provider(hold, expected)?;
        // Read after any landing, or publish in time to ride that same move.
        let _publication = self
            .deps
            .binding_cursors
            .hold_binding_publication(session_id)
            .await;
        let (lead, mut current) = self
            .read_resume_source(session_id, Some(provider))
            .await?
            .ok_or(ProviderSessionError::NoConversation { session_id })?;
        // A hand-over may temporarily have the destination open before it commits.
        // Neither driver can claim an unrelated turn on that pair.
        if expected.is_some_and(|id| id != &lead.binding.provider_name) {
            return Err(ProviderSessionError::NotOpen { session_id });
        }
        if current.run_id == run_id {
            return Ok((current.id, lead));
        }
        if let Some(target) = target {
            current
                .spawn_config
                .output_speed
                .clone_from(&target.lead.binding.output_speed);
            current.spawn_config.is_account_pinned =
                target.lead.binding.provider_account_id.is_some();
        }
        let binding = self
            .deps
            .binding_cursors
            .create(
                session_id,
                CreateRuntimeBindingInput {
                    id: mint_runtime_binding_id(),
                    run_id,
                    provider_name: current.provider_name,
                    contract_version: current.contract_version,
                    spawned_version: SpawnedVersionBindingCarriers {
                        cli_version: current.cli_version,
                        resolved_executable_path: PathBuf::from(current.resolved_executable_path),
                    },
                    resume_handle: current.resume_handle,
                    spawn_config: current.spawn_config,
                    // The provider's recovery data goes with the leg, so a run bound before any
                    // usage report keeps what the leg's provider stored, its fixed start among it.
                    runtime_metadata: current.runtime_metadata,
                },
                Some(&current.id),
            )
            .await?;
        Ok((binding.id, lead))
    }

    /// Composes a process on the supplied binding and account, using the opening's project.
    pub(crate) async fn compose(
        &self,
        session_id: SessionId,
        lead: Option<SessionLead>,
        provider_account_id: ProviderAccountId,
        tool_servers: OpeningSource,
    ) -> Result<SessionProviderOpening, ProviderSessionError> {
        (self.deps.compose_opening)(session_id, lead, provider_account_id, tool_servers)
            .await
            .map_err(|cause| ProviderSessionError::Compose { session_id, cause })
    }

    // Where the session's process stands, as the driver of the provider it opened on answers;
    // read under the caller's hold of the session. `None` for a session this daemon has not
    // opened, which is down: a driver runs or brings back only a process the daemon opened.
    fn process_state(
        &self,
        session_id: SessionId,
    ) -> Result<Option<OpenedProcess>, ProviderSessionError> {
        let Some(opened) = self.lock_opened().get(&session_id).cloned() else {
            return Ok(None);
        };
        let driver = self.deps.providers.lookup(&opened.provider)?;
        Ok(Some(OpenedProcess {
            state: driver.session_process_state(&session_id),
            opened,
            driver,
        }))
    }

    // The posture the session's process runs at at `level`, over the opened process's git folder,
    // else the session's as read now, which only a level whose posture names it reads. Fails with
    // `PostureRefused` where that folder is unavailable, and as its read fails otherwise.
    async fn level_posture(
        &self,
        session_id: SessionId,
        level: PermissionLevel,
    ) -> Result<ExecutionPosture, ProviderSessionError> {
        if let Some(posture) = compose_folderless_posture(level) {
            return Ok(posture);
        }
        let opened_folder = self
            .lock_opened()
            .get(&session_id)
            .map(|opened| opened.git_folder.clone());
        let git_folder =
            match opened_folder {
                Some(git_folder) => git_folder,
                None => (self.deps.read_git_folder)(session_id)
                    .await
                    .map_err(|failure| match failure {
                        GitFolderReadError::Unavailable(cause) => {
                            ProviderSessionError::PostureRefused {
                                session_id,
                                cause: ExecutionPostureRejection::UnavailableFolder(cause),
                            }
                        }
                        GitFolderReadError::Failed(cause) => {
                            ProviderSessionError::GitFolder { session_id, cause }
                        }
                    })?,
            };
        Ok(compose_execution_posture(level, git_folder))
    }

    fn set_posture(&self, session_id: SessionId, posture: ExecutionPosture) {
        if let Some(opened) = self.lock_opened().get_mut(&session_id) {
            opened.execution_posture = posture;
        }
    }

    fn lock_opened(&self) -> MutexGuard<'_, HashMap<SessionId, OpenedSession>> {
        // No code panics while it holds the map, so a poisoned lock still holds a whole one.
        lock(&self.opened)
    }

    async fn read_stored_conversation(
        &self,
        session_id: SessionId,
    ) -> Result<Option<StoredConversation>, ProviderSessionError> {
        let Some((_, leg)) = self
            .read_resume_source(session_id, self.opened_provider(session_id))
            .await?
        else {
            return Ok(None);
        };
        let Some(conversation) = leg.resume_handle else {
            return Ok(None);
        };
        Ok(Some(StoredConversation {
            driver: self.deps.providers.lookup(&leg.provider_name)?,
            provider_account_id: leg.spawn_config.provider_account_id,
            conversation,
            runtime_metadata: leg.runtime_metadata,
        }))
    }
}

impl StoredSessionPosture for ProviderSessions {
    /// The stored level's posture, over the opened process's git folder or the session's as read
    /// now where it names one. A folder that is unavailable fails with the posture's own
    /// rejection, which names no move, so the gate counts it a posture the session cannot run.
    fn stored_posture<'a>(
        &'a self,
        session_id: SessionId,
        requested: &'a ExecutionPosture,
    ) -> BoxFuture<'a, Result<Option<ExecutionPosture>, Box<dyn Error + Send + Sync>>> {
        async move {
            let (stored, _mode) = self.read_controls(session_id).await?;
            let level = stored.effective;
            if level == requested.permission_level() {
                return Ok(None);
            }
            Ok(Some(self.level_posture(session_id, level).await?))
        }
        .map(|read: Result<_, ProviderSessionError>| {
            read.map_err(|failure| match failure {
                ProviderSessionError::PostureRefused { cause, .. } => {
                    Box::new(cause) as Box<dyn Error + Send + Sync>
                }
                failure @ (ProviderSessionError::Compose { .. }
                | ProviderSessionError::NoPosture { .. }
                | ProviderSessionError::NoContractVersion { .. }
                | ProviderSessionError::Provider(_)
                | ProviderSessionError::Driver(_)
                | ProviderSessionError::ResumeRefused { .. }
                | ProviderSessionError::NotResumable(_)
                | ProviderSessionError::Closed { .. }
                | ProviderSessionError::BeingDeleted { .. }
                | ProviderSessionError::DaemonStopping { .. }
                | ProviderSessionError::NotOpen { .. }
                | ProviderSessionError::HeldCallsOpen { .. }
                | ProviderSessionError::NoConversation { .. }
                | ProviderSessionError::Cursor(_)
                | ProviderSessionError::ResumedRuns { .. }
                | ProviderSessionError::OrphanedAnswers { .. }
                | ProviderSessionError::ContinueNotReleased { .. }
                | ProviderSessionError::AfterCarriedContinue { .. }
                | ProviderSessionError::Port(_)
                | ProviderSessionError::UnrecordedNotClosed { .. }
                | ProviderSessionError::UnclosedFork { .. }
                | ProviderSessionError::ProviderMissingNotPosted { .. }
                | ProviderSessionError::Store(_)
                | ProviderSessionError::Sweep(_)
                | ProviderSessionError::HelpersNotStopped { .. }
                | ProviderSessionError::RunAgent { .. }
                | ProviderSessionError::GitFolder { .. }
                | ProviderSessionError::LevelNotStored { .. }
                | ProviderSessionError::LevelNotMovedBack { .. }
                | ProviderSessionError::ModeNotStored { .. }
                | ProviderSessionError::ModeNotMovedBack { .. }
                | ProviderSessionError::AutoMemoryCanceled
                | ProviderSessionError::AutoMemoryNotApplied { .. }
                | ProviderSessionError::AutoMemoryNotStored { .. }
                | ProviderSessionError::AutoMemoryNotMovedBack { .. }
                | ProviderSessionError::Read(_)
                | ProviderSessionError::Pool(_)) => Box::new(failure),
            })
        })
        .boxed()
    }
}

impl SessionPostureSource for ProviderSessions {
    fn opened_execution_posture(&self, session_id: &SessionId) -> Option<ExecutionPosture> {
        self.lock_opened()
            .get(session_id)
            .map(|opened| opened.execution_posture.clone())
    }
}

// The posture a session's process opens or resumes at, the one its opening names.
fn posture_of(
    session_id: SessionId,
    opening: &SessionProviderOpening,
) -> Result<ExecutionPosture, ProviderSessionError> {
    opening
        .create_params
        .execution_posture
        .clone()
        .ok_or(ProviderSessionError::NoPosture { session_id })
}

// The spawn-bound legs a resume rebuilds the session from.
fn spawn_config_of(params: &CreateSessionParams) -> RuntimeBindingSpawnConfig {
    RuntimeBindingSpawnConfig {
        execution_posture: params.execution_posture.clone(),
        tool_servers: params.tool_servers.clone(),
        output_schema: params.output_schema.clone(),
        provider_account_id: params.provider_account_id.clone(),
        output_speed: params.output_speed.clone(),
        is_account_pinned: params.account_pin == SessionAccountPin::Pinned,
    }
}

/// Closes the process `driver` opened for `session_id` whose binding was not recorded, so none runs
/// under a binding with no row, and answers `recorded`, or `UnrecordedNotClosed` carrying both when
/// the close fails. The caller holds no lock the driver's close appends under.
pub(crate) async fn close_unrecorded(
    driver: &dyn ProviderDriver,
    session_id: SessionId,
    recorded: ProviderSessionError,
) -> ProviderSessionError {
    match driver
        .close_session(CloseSessionParams {
            session_id,
            cause: SessionCloseCause::UnrecordedOpening,
        })
        .await
    {
        Ok(()) => recorded,
        Err(closed) => ProviderSessionError::UnrecordedNotClosed {
            session_id,
            recorded: Box::new(recorded),
            closed,
        },
    }
}

#[cfg(test)]
mod tests;
