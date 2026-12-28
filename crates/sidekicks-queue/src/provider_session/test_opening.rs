//! Provider sessions for queue tests. The first provider opens a plain project read-only.
//! The idle sleep and resumed runs record each opening and resume. Tests supply the answers
//! to orphaned requests and record the provider's contract version.

use std::collections::HashSet;
use std::error::Error;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::Map;
use sidekicks_contracts::approval::ApprovalRequestId;
use sidekicks_contracts::machine::settings::ProviderRowValues;
use sidekicks_contracts::question::QuestionId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
#[cfg(test)]
use sidekicks_contracts::wire::text::FreeFormText;
#[cfg(test)]
use sidekicks_provider::driver::capabilities::{
    DriverCapabilities, DriverCapabilityFlag, DriverCapabilityFlags,
};
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_control::{
    CreateSessionParams, RequestedEffort, SessionAccountPin,
};
use sidekicks_provider::driver::test_registry::first_provider;
use sidekicks_provider::run::posture::{ExecutionPostureService, compose_execution_posture};
use sidekicks_provider::runtime_binding::resume::ResumeFunctionLegs;
use sidekicks_provider::runtime_binding::store::RuntimeBindingStore;
use sidekicks_session::console_state::read_session_mode;
use sidekicks_session::directory::provider_port::{OpeningSource, SessionProviderOpening};
use sidekicks_session::idle_sleep::openings::SessionProcessFollower;
use sidekicks_session::run::agent::read_session_lead;
use sidekicks_session::run::binding_cursors::RunBindingCursors;
use sidekicks_session::run::epochs::ExecutionEpochs;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::log_service::EventLogService;
use sidekicks_store::events::session::appender::SessionEventAppender;
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_store::events::session::version::SESSION_EVENT_VERSION;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::provider_session::ProviderSessionsDeps;
use crate::provider_session::held_run_continue::{
    OrphanedAnswerFuture, OrphanedAnswerSource, OwedAnswer,
};
use crate::provider_session::resumed_runs::{ResumedRuns, ResumedRunsIngress};
use crate::provider_session::{
    OpenedSession, ProviderSessionGitFolderReader, ProviderSessionOpeningComposer, ProviderSessions,
};

/// Each `providerMissing` notice posted in the database `reader` reads, in the order posted.
#[cfg(test)]
pub(crate) fn read_provider_missing_notices(
    reader: &rusqlite::Connection,
) -> Vec<sidekicks_contracts::session::controls::events::SessionNotice> {
    use sidekicks_contracts::session::controls::events::SessionNotice;

    read_notices(reader)
        .into_iter()
        .filter(|notice| matches!(notice, SessionNotice::ProviderMissing { .. }))
        .collect()
}

/// Each session notice of the common kinds posted in the database `reader` reads, in the order
/// posted.
#[cfg(test)]
pub(crate) fn read_notices(
    reader: &rusqlite::Connection,
) -> Vec<sidekicks_contracts::session::controls::events::SessionNotice> {
    use sidekicks_contracts::event::registry::SessionEventType;
    use sidekicks_contracts::session::controls::events::SessionNoticePostedPayload;

    reader
        .prepare("SELECT payload FROM session_events WHERE type = ?1 ORDER BY sequence")
        .expect("the test reads the notices")
        .query_map([SessionEventType::SessionNoticePosted.as_str()], |row| {
            row.get::<_, String>(0)
        })
        .expect("the notices read")
        .map(|payload| {
            serde_json::from_str::<SessionNoticePostedPayload>(&payload.expect("each notice reads"))
                .expect("a stored notice parses")
        })
        .filter_map(|posted| {
            if let SessionNoticePostedPayload::Notice(notice) = posted {
                Some(notice)
            } else {
                None
            }
        })
        .collect()
}

/// Composes the requested or stored lead read-only in a plain project, with the given account
/// and tool servers. Fails when no lead can be read for a resume.
pub fn test_opening_composer(pool: Arc<DatabaseReadPool>) -> ProviderSessionOpeningComposer {
    Arc::new(move |session_id, lead, provider_account_id, tool_servers| {
        let pool = Arc::clone(&pool);
        async move {
            let (lead, mode) = pool
                .read(ReadLength::Short, move |reader| {
                    let lead = if let Some(lead) = lead {
                        lead
                    } else {
                        let bound = session_read_bound(|_| None, &session_id, None);
                        read_session_lead(reader, &session_id, bound)?
                            .ok_or("the test session has no lead")?
                    };
                    let mode = read_session_mode(reader, &session_id)?;
                    Ok::<_, Box<dyn Error + Send + Sync>>((lead, mode))
                })
                .await?;
            let binding = lead.binding;
            Ok(SessionProviderOpening {
                provider: binding.provider_name,
                workspace: None,
                git_folder: None,
                create_params: CreateSessionParams {
                    opening: None,
                    session_id,
                    agent_id: lead.agent_id,
                    config: Map::new(),
                    model: binding.model_id,
                    use_provider_model: false,
                    effort: binding.effort.map(RequestedEffort::from_token),
                    larger_window: binding.larger_window,
                    execution_posture: Some(compose_execution_posture(
                        PermissionLevel::Readonly,
                        None,
                    )),
                    mode,
                    output_speed: binding.output_speed,
                    options: binding
                        .options
                        .map_or_default(|values| values.as_slice().to_vec()),
                    row_values: ProviderRowValues::default(),
                    callback_tools: None,
                    subagent_policy: None,
                    auto_compact_percent: None,
                    tool_servers: match tool_servers {
                        OpeningSource::Stored(stored) => stored,
                        OpeningSource::Composed | OpeningSource::Workflow(_) => None,
                    },
                    agent_pack: Vec::new(),
                    agent_settings: None,
                    output_schema: None,
                    provider_account_id,
                    account_pin: SessionAccountPin::for_binding(
                        binding.provider_account_id.as_ref(),
                    ),
                    on_mcp_server_status: None,
                },
                function_legs_for: Arc::new(|_| ResumeFunctionLegs::default()),
            })
        }
        .boxed()
    })
}

impl ProviderSessions {
    /// Records `session_id`'s process opened in this daemon on the table's first provider,
    /// read-only in a plain project, as a test's live lead stands once its process opened.
    pub fn record_test_opening(&self, session_id: SessionId) {
        self.record_opened(
            session_id,
            OpenedSession {
                provider: first_provider(),
                execution_posture: compose_execution_posture(PermissionLevel::Readonly, None),
                git_folder: None,
            },
        );
    }
}

/// Reads every session as a plain project, as [`test_opening_composer`] composes it.
pub fn test_git_folder_reader() -> ProviderSessionGitFolderReader {
    Arc::new(|_session_id| async { Ok(None) }.boxed())
}

/// An idle sleep standing in for the provider sessions' tests, recording each session it was told
/// opened; a close it is told of changes nothing the tests read.
#[derive(Default)]
pub struct RecordedProcessFollowing {
    followed: Mutex<Vec<SessionId>>,
}

impl RecordedProcessFollowing {
    /// Each session it was told opened, in order.
    pub fn followed(&self) -> Vec<SessionId> {
        lock(&self.followed).clone()
    }
}

impl SessionProcessFollower for RecordedProcessFollowing {
    fn follow_awake(&self, session_id: SessionId) {
        lock(&self.followed).push(session_id);
    }

    fn release_hold<'a>(
        &'a self,
        _session_id: SessionId,
        _driver: &'a dyn ProviderDriver,
    ) -> BoxFuture<'a, Result<Option<watch::Receiver<()>>, DriverError>> {
        std::future::ready(Ok(None)).boxed()
    }

    fn release_idle_process<'a>(
        &'a self,
        _hold: &'a KeyHold<'_, SessionId>,
        close: BoxFuture<'a, Result<(), DriverError>>,
    ) -> BoxFuture<'a, bool> {
        async move { close.await.is_ok() }.boxed()
    }

    fn forget_closed(&self, _session_id: SessionId) {}
}

/// A posture service for the provider sessions' tests, whose credential list no test resolves.
pub fn test_execution_postures() -> Arc<ExecutionPostureService> {
    Arc::new(ExecutionPostureService::new(
        Path::new("/home"),
        PathBuf::from("/home/daemon.token"),
    ))
}

/// What a resumed runs' stand-in runs as each resume's runs are handed to it.
pub type ResumedRunsHook = Box<dyn Fn(&ResumedRuns) + Send + Sync>;

/// A resumed runs' ingress standing in for the provider sessions' tests, settling nothing and
/// recording each resume's runs it was handed, after running its hook on them, and each run it
/// was asked to move on from an answered wait; while refused, it fails each take instead.
pub struct RecordedResumedRuns {
    taken: Mutex<Vec<ResumedRuns>>,
    continued: Mutex<Vec<(RunId, RunState, i64)>>,
    on_take: ResumedRunsHook,
    is_refused: AtomicBool,
}

impl RecordedResumedRuns {
    /// A stand-in that runs `on_take` as each resume's runs are handed to it.
    pub fn new(on_take: ResumedRunsHook) -> Self {
        Self {
            taken: Mutex::new(Vec::new()),
            continued: Mutex::new(Vec::new()),
            on_take,
            is_refused: AtomicBool::new(false),
        }
    }

    /// Fails every take from now on while `is_refused`, as a settle whose write fails.
    pub fn set_refused(&self, is_refused: bool) {
        self.is_refused.store(is_refused, Ordering::SeqCst);
    }

    /// Each resume's runs it was handed, in order.
    pub fn taken(&self) -> Vec<ResumedRuns> {
        lock(&self.taken).clone()
    }

    /// Each answered run with its original waiting state and version, in order.
    pub fn continued(&self) -> Vec<(RunId, RunState, i64)> {
        lock(&self.continued).clone()
    }

    /// The resumed runs' port with this stand-in registered on it.
    pub fn registered(self: &Arc<Self>) -> Arc<PortRegistration<Arc<dyn ResumedRunsIngress>>> {
        let port = PortRegistration::new("resumed runs");
        port.register(Arc::clone(self) as Arc<dyn ResumedRunsIngress>)
            .expect("a new port holds no ingress yet");
        Arc::new(port)
    }
}

impl Default for RecordedResumedRuns {
    fn default() -> Self {
        Self::new(Box::new(|_| {}))
    }
}

impl ResumedRunsIngress for RecordedResumedRuns {
    fn return_history<'read>(
        &'read self,
        _session_id: sidekicks_contracts::session::id::SessionId,
        _leg: &'read sidekicks_provider::runtime_binding::store::RuntimeBinding,
        _driver: Arc<dyn ProviderDriver>,
    ) -> BoxFuture<'read, sidekicks_contracts::session::ownership::ConversationWriter> {
        Box::pin(async { sidekicks_contracts::session::ownership::ConversationWriter::Available })
    }

    fn take_resumed_runs(
        &self,
        _driver: Arc<dyn ProviderDriver>,
        resumed: ResumedRuns,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        if self.is_refused.load(Ordering::SeqCst) {
            return async { Err("the resumed runs' settle failed".into()) }.boxed();
        }
        (self.on_take)(&resumed);
        lock(&self.taken).push(resumed);
        async { Ok(()) }.boxed()
    }

    fn continue_answered_runs(
        &self,
        runs: Vec<(RunId, RunState, i64)>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        lock(&self.continued).extend(runs);
        async { Ok(()) }.boxed()
    }
}

/// The current account used by the queue's admitted runs and the driver's stand-in.
#[cfg(test)]
pub(crate) fn register_opening_account(reader: &rusqlite::Connection) {
    use sidekicks_contracts::wire::instant::WireInstant;
    use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;

    reader
        .execute(
            "INSERT INTO provider_accounts (account_id, provider, credential_home_path,
               billing_mode, is_default, created_at, updated_at)
             VALUES (?1, ?2, '/home', 'unknown', 1, ?3, ?3)",
            rusqlite::params![
                test_provider_account_id().as_str(),
                first_provider().as_str(),
                WireInstant::now().as_str(),
            ],
        )
        .expect("the queue registers its test account");
}

/// Records the first provider's capabilities in `providers`, so its contract version reads and it
/// offers each of `offered`, and no other.
#[cfg(test)]
pub(crate) fn record_first_provider_capabilities(
    providers: &ProviderRegistry,
    offered: &[DriverCapabilityFlag],
) {
    providers
        .record_capabilities(
            &first_provider(),
            DriverCapabilities {
                flags: DriverCapabilityFlags::from_fn(|flag| offered.contains(&flag)),
                contract_version: FreeFormText::new("1.0.0".to_owned())
                    .expect("a contract version"),
            },
        )
        .expect("the first provider is registered");
}

/// Provider sessions using the event log and its writer. Pass the run engine's
/// posture service when the fixture delivers runs through that engine.
pub fn test_provider_sessions(
    data_folder: &Path,
    pool: Arc<DatabaseReadPool>,
    log: (&Arc<EventLogService>, &Arc<DatabaseWriter>),
    providers: Arc<ProviderRegistry>,
    execution_postures: Arc<ExecutionPostureService>,
    resumed_runs: Arc<PortRegistration<Arc<dyn ResumedRunsIngress>>>,
    orphaned_approvals: Arc<dyn OrphanedAnswerSource<ApprovalRequestId>>,
) -> Arc<ProviderSessions> {
    let (event_log, writer) = log;
    let binding_cursors = Arc::new(RunBindingCursors::new(
        Arc::clone(&pool),
        Arc::new(|_: &SessionId| None),
        Arc::new(RuntimeBindingStore::new(
            Arc::clone(&pool),
            Arc::clone(writer),
        )),
        Arc::new(Mutex::new(ExecutionEpochs::new(
            NonZeroUsize::new(8).expect("the cap is not zero"),
        ))),
    ));
    let sessions = Arc::new(ProviderSessions::new(ProviderSessionsDeps {
        keep_resolved_effort: Arc::new(|_, _| async {}.boxed()),
        machine_device_id: DeviceId::new("machine-device".to_owned())
            .expect("the test names a device"),
        writer: Arc::clone(writer),
        data_folder: RemovalRoot::open(data_folder).expect("the test data folder opens"),
        spawner: sidekicks_platforms::Spawner::new(tokio::runtime::Handle::current())
            .expect("the test spawner starts"),
        pool: Arc::clone(&pool),
        appender: Arc::new(SessionEventAppender::new(
            Arc::clone(event_log),
            SESSION_EVENT_VERSION.clone(),
        )),
        binding_cursors,
        providers,
        compose_opening: test_opening_composer(pool),
        read_git_folder: test_git_folder_reader(),
        transition_lock: Arc::new(KeyedLock::new()),
        process_follower: Arc::new(RecordedProcessFollowing::default()),
        execution_postures,
        resumed_runs,
        orphaned_approvals,
        orphaned_questions: Arc::new(OrphanedAnswersStandIn::<QuestionId>::default()),
        helper_sweep: Arc::new(PortRegistration::new("helper sweep")),
        read_damaged_from_sequence: Arc::new(|_: &SessionId| None),
        stop: CancellationToken::new(),
    }));
    sessions
        .deps
        .execution_postures
        .set_stored_postures(Arc::downgrade(&sessions) as Weak<_>)
        .expect("a new posture service reads no stored level yet");
    sessions
}

/// Orphaned answers standing in for the provider sessions' tests: they owe each answer a test gives
/// them until a continue claims it, and owe it again once that continue gives it back; a run holds
/// an open ask while a test says so.
pub struct OrphanedAnswersStandIn<Id> {
    owed: Mutex<Vec<OwedAnswer<Id>>>,
    claimed: Mutex<Vec<Id>>,
    open_asks: Mutex<HashSet<RunId>>,
}

impl<Id> OrphanedAnswersStandIn<Id> {
    /// Owes `answer` after every answer owed before it.
    pub fn owe(&self, answer: OwedAnswer<Id>) {
        lock(&self.owed).push(answer);
    }

    /// Has `run_id` hold an open ask while `is_open`.
    pub fn set_open_ask(&self, run_id: RunId, is_open: bool) {
        let mut open_asks = lock(&self.open_asks);
        if is_open {
            open_asks.insert(run_id);
        } else {
            open_asks.remove(&run_id);
        }
    }
}

impl<Id> Default for OrphanedAnswersStandIn<Id> {
    fn default() -> Self {
        Self {
            owed: Mutex::new(Vec::new()),
            claimed: Mutex::new(Vec::new()),
            open_asks: Mutex::new(HashSet::new()),
        }
    }
}

impl<Id: Clone + PartialEq + Send + Sync> OrphanedAnswerSource<Id> for OrphanedAnswersStandIn<Id> {
    fn owed_continues(
        &self,
        _session_id: SessionId,
    ) -> OrphanedAnswerFuture<'_, Vec<OwedAnswer<Id>>> {
        let claimed = lock(&self.claimed).clone();
        let owed = lock(&self.owed)
            .iter()
            .filter(|owed| !claimed.contains(&owed.id))
            .cloned()
            .collect();
        async { Ok(owed) }.boxed()
    }

    fn claim_continue(&self, id: Id) -> OrphanedAnswerFuture<'_, bool> {
        let mut claimed = lock(&self.claimed);
        let is_claimed = !claimed.contains(&id);
        if is_claimed {
            claimed.push(id);
        }
        async move { Ok(is_claimed) }.boxed()
    }

    fn release_continue(&self, id: Id) -> OrphanedAnswerFuture<'_, ()> {
        lock(&self.claimed).retain(|claimed| *claimed != id);
        async { Ok(()) }.boxed()
    }

    fn has_open_ask(&self, run_id: RunId) -> OrphanedAnswerFuture<'_, bool> {
        let is_open = lock(&self.open_asks).contains(&run_id);
        async move { Ok(is_open) }.boxed()
    }
}
