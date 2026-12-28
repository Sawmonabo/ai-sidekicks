//! The handles every driver reaches that the daemon's start builds after the drivers, most from the
//! provider registry or from what reads it: each a port the start registers once it is built, read
//! by a driver when it needs one. Also the listeners a driver tells of its sessions' processes, and
//! the places the daemon runs sessions in.

use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Weak};

use futures::future::BoxFuture;
use sidekicks_contracts::event::usage::{UsageBillingTurn, UsageSighting};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{QueueItemId, QueueItemNotDeliveredReason};
use sidekicks_contracts::session::cost::UsdMicros;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::writer::DatabaseWriter;

use crate::account::home_lock::AccountHomeLock;
use crate::account::registry::ProviderAccountRegistry;
use crate::account::usage_turns::unpriced::UnpricedUsageKey;
use crate::callback_tools::host::CallbackToolHost;
use crate::callback_tools::tasks::BackgroundCalls;
use crate::command::running_set::RunningCommandSets;
use crate::driver::contract::account::WindowTurnSpend;
use crate::driver::contract::error::DriverError;
use crate::driver::error_causes::setup_refusal;
use crate::driver::mcp_server::private::PrivateMcpServers;
use crate::driver::run_control::{DaemonTurnBindingResolver, RunToolBoundary};
use crate::driver::session_control::DriverResumeResult;
use crate::driver::{ProviderAccountReader, SessionSpawnContextResolver};
use crate::port::agent_tree_lookup::AgentTreeLookup;
use crate::port::bun_program::BunProgram;
use crate::port::command_capture::CommandCapture;
use crate::port::context_reading_publisher::ContextReadingPublisher;
use crate::port::edit_checkpoint::EditCheckpoint;
use crate::port::file_tool_write::FileToolWritePort;
use crate::port::held_tool_calls::HeldToolCallReads;
use crate::port::in_process_tool_servers::InProcessToolServers;
use crate::port::inbound_dispatch::InboundDispatch;
use crate::port::permission_ask::PermissionAskPort;
use crate::port::plan::PlanPort;
use crate::port::question::QuestionPort;
use crate::port::raw_provider_messages::RawProviderMessages;
use crate::port::repository_reader::RepositoryReader;
use crate::port::reviewer_denial::ReviewerDenialPort;
use crate::port::run_host::RunHost;
use crate::port::run_pause::{ContinuedMessages, RunPauses};
use crate::port::server_prompts::ServerPromptPort;
use crate::port::session_account_move::SessionAccountMoveRecorder;
use crate::port::session_advisor_store::SessionAdvisorStore;
use crate::port::session_directory_lookup::SessionDirectoryLookup;
use crate::port::session_level_follower::SessionLevelFollower;
use crate::port::session_message_reading_publisher::SessionMessageReadingPublisher;
use crate::port::session_resume_reader::SessionResumeReader;
use crate::port::session_rules::SessionRulePort;
use crate::port::session_schedule_store::SessionScheduleStore;
use crate::port::session_wake::SessionWaker;
use crate::port::tool_call_status_publisher::ToolCallStatusPublisher;
use crate::port::tool_server_route::ToolServerRoute;
use crate::port::tool_traces::ToolTraces;
use crate::port::turn_reading_publisher::TurnReadingPublisher;
use crate::port::usage_sink::UsageSink;
use crate::pricing::receiver::TelemetryTarget;
use crate::pricing::store::HeldPriceList;
use crate::runtime_binding::resume::ResumeFunctionLegs;
use crate::runtime_binding::store::RuntimeBinding;

/// A listener for changes to a session's observed effort, speed or options.
pub trait BindingReportListener: Send + Sync {
    /// Wakes the session's readers once the driver can answer with its updated observations.
    fn binding_changed(&self, session_id: SessionId);
}

/// The daemon's registration for live binding observations.
pub type BindingReports = Arc<PortRegistration<Arc<dyn BindingReportListener>>>;

/// The queue item and the id on this particular write to the provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MessageDispatch {
    /// Stable across a withdrawal and another hand of the same item.
    pub item_id: QueueItemId,
    /// The id the provider echoes and stores in its conversation.
    pub provider_id: QueueItemId,
}

/// One physical write and the approval attached to its exact queue hand.
pub struct PreparedMessage {
    /// Correlation keys used for receipts.
    pub dispatch: MessageDispatch,
    /// Only a scoped bridge message needs this additional recipient check.
    pub grant: Option<crate::driver::callback_tool::BridgeGrant>,
}

/// What the driver knows about one physical dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageReceipt {
    /// A command started on this run, possibly in a later turn.
    Taken(RunId),
    /// The process refused or discarded a message before taking it.
    Refused,
    /// The process canceled the message or the driver never wrote it.
    Returned,
    /// A deferred write may have reached the provider. Keep its hand for the actual receipt.
    Unanswered {
        /// A priority message may still take the first place.
        priority: bool,
    },
}

/// The run queue's intake of a message the provider took into a run's turn.
pub trait MessageTakenListener: Send + Sync {
    /// The provider reached a step at which the queue may hand over waiting messages.
    fn on_tool_boundary(&self, boundary: RunToolBoundary);

    /// A registered steer or hook took its own message on this session and run.
    /// Called during dispatch, so it never waits for the queue to make progress.
    fn message_taken(&self, session_id: SessionId, message_id: &str, run_id: RunId);

    /// Keep the helper's exact hand without reserving an echo id. Reject a changed hand.
    fn helper_hand(
        self: Arc<Self>,
        session_id: SessionId,
        run_id: RunId,
        item_id: QueueItemId,
    ) -> Result<crate::driver::native_helpers::HelperHand, DriverError>;

    /// Reserve the id and carry any grant to the process that echoes this write.
    fn prepare_message(
        &self,
        session_id: SessionId,
        item_id: QueueItemId,
    ) -> BoxFuture<'_, Result<PreparedMessage, DriverError>>;

    /// Reserve one client id and return the grants of every item in the input.
    fn prepare_input(
        &self,
        session_id: SessionId,
        items: Vec<QueueItemId>,
    ) -> BoxFuture<'_, Result<Vec<crate::driver::callback_tool::BridgeGrant>, DriverError>>;

    /// Read the last write of each item, omitting queue items never dispatched.
    fn written_messages(
        &self,
        session_id: SessionId,
        items: Vec<QueueItemId>,
    ) -> BoxFuture<'_, Result<Vec<MessageDispatch>, DriverError>>;

    /// The result of a deferred write or its first echo. The reader must remain free to
    /// settle a provider request that the session's queue is waiting for.
    fn message_receipt(
        &self,
        session_id: SessionId,
        message: MessageDispatch,
        receipt: MessageReceipt,
    );
}

/// The run queue's intake of a message the provider refused after the queue handed it.
pub trait MessageRefusedListener: Send + Sync {
    /// The provider refused the message `message_id`, which the queue handed it on `session_id`,
    /// for `reason`.
    fn message_refused(
        &self,
        session_id: SessionId,
        message_id: &str,
        reason: QueueItemNotDeliveredReason,
    );
}

/// The run queue's intake of a message the provider was handed and let go unsent, so it waits
/// again.
pub trait MessageGivenBackListener: Send + Sync {
    /// The provider let go unsent the message `message_id`, which the queue handed it on
    /// `session_id`.
    fn message_given_back(&self, session_id: SessionId, message_id: &str);
}

/// The run queue's intake of late evidence for a held lead's continue.
/// Ordinary message delivery has its own, separate listener.
pub trait ContinueGivenBackListener: Send + Sync {
    /// Settle only the original hand after its exact provider echo arrives.
    fn continue_taken(&self, session_id: SessionId, lead_run_id: RunId, hand: &RuntimeBindingId);

    /// Give back just the answers from this relaunch. Its proposed binding
    /// identifies the hand even when the provider reused a running process.
    fn continue_given_back(
        &self,
        session_id: SessionId,
        lead_run_id: RunId,
        hand: &RuntimeBindingId,
    );
}

/// The original conversation a goal command must keep across the queue wait.
#[derive(Clone, Debug, PartialEq)]
pub enum GoalConversation {
    /// The lead has no saved thread yet.
    Missing,
    /// Only the currently running conversation may receive the command.
    Live(Arc<RuntimeBinding>),
    /// The saved conversation must stay at rest.
    Stored(Arc<RuntimeBinding>),
    /// Only this agent's own live or stored conversation may receive the command.
    Independent(Arc<RuntimeBinding>),
}

/// Whether a command needs a running lead before taking the session lock.
pub enum LeadWake {
    /// Wake a previously opened conversation and keep it up for the command.
    IfNeeded,
    /// Never wake the lead or substitute another conversation.
    Existing(GoalConversation),
}

/// Keeps the selected credentials reserved until the service finishes starting,
/// even if the caller stops waiting. Only the queue and startup own the hold.
#[derive(Clone)]
pub struct StartAccount {
    /// The only account whose credentials this start may read.
    pub account: ProviderAccountId,
    /// Held through the launch task, never kept by the running service.
    pub lease: Arc<dyn Send + Sync>,
}

impl std::fmt::Debug for StartAccount {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("StartAccount")
            .field(&self.account)
            .finish()
    }
}

impl PartialEq for StartAccount {
    fn eq(&self, other: &Self) -> bool {
        self.account == other.account && Arc::ptr_eq(&self.lease, &other.lease)
    }
}

/// Runs once under the queue lock, with the selected account held for a possible start.
pub type LeadWork<'a> = Box<dyn FnOnce(Option<StartAccount>) -> BoxFuture<'a, ()> + Send + 'a>;

/// Runs a driver's own write outside every undo's and compaction's hold on the lead.
pub trait LeadFreeRunner: Send + Sync {
    /// Runs `work` on `session_id` under the queue's lock of the session once no undo or compaction
    /// holds its lead. Fails without running `work` if a requested wake fails or the queue stops.
    fn run_with_lead_free<'a>(
        &'a self,
        session_id: SessionId,
        wake: LeadWake,
        work: LeadWork<'a>,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>>;
}

/// The run queue's intake of a session's provider process that ended, on its own or for a move to
/// a new build, so a message it kept for a turn of its own went with it.
pub trait ProcessGoneListener: Send + Sync {
    /// `session_id`'s provider process has ended.
    fn process_gone(&self, session_id: SessionId);
}

/// The session's intake of a name the provider chose for its own conversation.
pub trait SessionTitleListener: Send + Sync {
    /// Records a provider's rename. A title replayed at startup can name an unnamed session.
    /// Fails if the session cannot be read or the rename cannot be recorded.
    fn session_title_changed(
        &self,
        session_id: SessionId,
        title: String,
        is_replayed: bool,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;
}

/// The session directory's intake of a resume a driver started on its own, after a crash or for a
/// move to a new build, so the daemon opens the binding the driver minted before the resume runs
/// and records it, or the failure, once the resume answered.
pub trait SessionRelaunchListener: Send + Sync {
    /// Opens the cursor and services for the lead's conversation on the reconnecting provider,
    /// which can differ from its committed provider during a switch. A missing leg opens nothing,
    /// and an opening error stops the resume.
    fn open_relaunch_binding(
        &self,
        session_id: SessionId,
        provider: ProviderId,
        binding_id: RuntimeBindingId,
    ) -> BoxFuture<'_, Result<ResumeFunctionLegs, Box<dyn Error + Send + Sync>>>;

    /// Answers the function legs of `binding_id`, the process a relaunch of `session_id` starts
    /// while the session keeps its binding, so the daemon opens no cursor and records no binding:
    /// legs of their own, never the ended process's; a session with no binding yet gets none.
    /// Fails as the daemon's reads fail, and the driver then does not resume.
    fn open_relaunch_legs(
        &self,
        session_id: SessionId,
        provider: ProviderId,
        binding_id: RuntimeBindingId,
    ) -> BoxFuture<'_, Result<ResumeFunctionLegs, Box<dyn Error + Send + Sync>>>;

    /// Records what `session_id`'s relaunch did: a `Resumed` one's binding row, under the cursor
    /// `open_relaunch_binding` opened, which it does not open again; a `Failed` or `Deferred` one
    /// forgets that cursor. Fails when its binding could not be recorded, which the driver reports
    /// as a failed relaunch.
    fn session_relaunched(
        &self,
        session_id: SessionId,
        provider: ProviderId,
        result: DriverResumeResult,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;
}

/// A request its driver left unpriced, and the ids of its usage rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldRequest {
    /// What a price list prices the request by.
    pub key: UnpricedUsageKey,
    /// The ids of the request's usage rows not yet marked held; empty when every row was written
    /// held.
    pub row_ids: Vec<FreeFormText<EVENT_FIELD_MAX_LEN>>,
}

/// A request no session owns that a driver read from its provider's own records: the account's
/// spend outside any session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionlessRequest {
    /// The provider that ran it.
    pub provider: ProviderId,
    /// The account it ran on.
    pub provider_account_id: ProviderAccountId,
    /// The generation held at dispatch, when the request identifies one.
    pub credential_generation: Option<CredentialGeneration>,
    /// When the request was dispatched or, without a dispatch receipt, observed.
    pub occurred_at: WireInstant,
    /// What it spent, at its model and tier.
    pub spend: WindowTurnSpend,
    /// The provider turn containing this request.
    pub billing_turn: Option<UsageBillingTurn>,
    /// The original pricing rule, also retained on a request without a billing turn.
    pub billing_uses_plan: Option<bool>,
    /// The total as the provider counted it, for matching a cumulative charge.
    pub total_tokens: Option<SafeInt<0>>,
    /// Its sighting, which a session's later sighting of the same request is passed over by, and
    /// which passes it over where a session's sighting priced it first; `None` for none.
    pub sighting: Option<UsageSighting>,
}

/// What became of one request handed over as no session's spend: its row written and its key
/// queued for the repricing, passed over since another sighting priced it first, or dropped
/// with its account, which is being removed or is no longer registered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionlessOutcome {
    /// Its row was written, queued for list pricing only where no turn price is expected.
    Written,
    /// Another sighting priced it first: its sighting marked that record, or its source's own id
    /// was recorded already.
    PassedOver,
    /// Its account is being removed or is no longer registered, so nothing was written.
    AccountGone,
}

/// The repricing's intake of a request its driver left unpriced.
pub trait RequestHeldListener: Send + Sync {
    /// Takes `held` into the repricing, marking its listed rows held before it answers; fails as
    /// the mark's write fails.
    fn request_held(
        &self,
        held: HeldRequest,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;

    /// Writes the requests no session owns together, then queues each that needs list pricing.
    /// A repeated sighting marks the original record. A removed account writes nothing.
    /// Returns outcomes in order, or an error if the entire write fails.
    fn sessionless_requests_held(
        &self,
        requests: Vec<SessionlessRequest>,
    ) -> BoxFuture<'_, Result<Vec<SessionlessOutcome>, Box<dyn Error + Send + Sync>>>;

    /// Records the provider's whole-turn cost once on its original row outside any session.
    fn record_sessionless_cost(
        &self,
        row_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
        cost: UsdMicros,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;
}

/// One place the daemon runs sessions in, as its start found it.
#[derive(Clone)]
pub struct SessionPlace {
    /// The place; `None` is the computer's own system.
    pub place: Option<Place>,
    /// The place's login environment, refreshed after a successful install.
    pub login_shell: sidekicks_platforms::LoginEnvironment,
    /// The person's user id in that place, read on macOS, Linux and a WSL distribution; `None` on
    /// native Windows, whose inbox is a pipe that needs none.
    pub user_id: Option<u32>,
}

/// The ports every driver reads, one registration per handle the daemon builds after the drivers,
/// each registered once by the daemon's start; a driver that finds one absent refuses or waits as
/// its own call says.
#[derive(Clone)]
pub struct DriverPorts {
    /// Executes saved hook handlers the provider does not run on its own.
    pub agent_hooks: crate::port::agent_hook::AgentHookPort,
    /// The project packs the provider loads before a session or a skill pick.
    pub session_packs: crate::driver::session_pack::SessionPacks,
    /// Where each session's provider process runs, resolved at every spawn; a driver that spawns
    /// before it is registered refuses the spawn.
    pub spawn_contexts: Arc<PortRegistration<Arc<dyn SessionSpawnContextResolver>>>,
    /// The reads of the accounts a provider runs on, their folders and credential generations; a
    /// driver that reads an account before it is registered fails that read.
    pub provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    /// The account registry, which a driver's account legs read an account's row from and keep
    /// what a read observed in; a leg that reads it before it is registered fails its act.
    pub provider_account_registry: Arc<PortRegistration<Arc<ProviderAccountRegistry>>>,
    /// The run engine.
    pub run_engine: Arc<PortRegistration<Arc<dyn RunHost>>>,
    /// The run engine's dispatch of what a provider delivers.
    pub inbound_dispatch: Arc<PortRegistration<Arc<dyn InboundDispatch>>>,
    /// The run queue's opening of the binding a turn the daemon starts on a session runs on.
    pub daemon_turn_bindings: Arc<PortRegistration<Arc<dyn DaemonTurnBindingResolver>>>,
    /// The daemon's reads of the repository a working folder belongs to.
    pub repositories: Arc<PortRegistration<Arc<dyn RepositoryReader>>>,
    /// The run queue's intake of a taken message.
    pub message_taken: Arc<PortRegistration<Arc<dyn MessageTakenListener>>>,
    /// The run queue's intake of a handed message the provider refused.
    pub message_refused: Arc<PortRegistration<Arc<dyn MessageRefusedListener>>>,
    /// The run queue's intake of a handed message the provider let go unsent.
    pub message_given_back: Arc<PortRegistration<Arc<dyn MessageGivenBackListener>>>,
    /// The run queue's intake of a held lead's continue its provider did not carry.
    pub continue_given_back: Arc<PortRegistration<Arc<dyn ContinueGivenBackListener>>>,
    /// The run queue's run of a driver's own write outside every hold on a session's lead; while
    /// it is unregistered the write goes at once.
    pub lead_free_runs: Arc<PortRegistration<Arc<dyn LeadFreeRunner>>>,
    /// The session's intake of provider names. The session changes own the drivers.
    pub session_titles: Arc<PortRegistration<Weak<dyn SessionTitleListener>>>,
    /// The session directory's intake of a relaunch.
    pub session_relaunched: Arc<PortRegistration<Arc<dyn SessionRelaunchListener>>>,
    /// The run queue's intake of an ended process.
    pub process_gone: Arc<PortRegistration<Arc<dyn ProcessGoneListener>>>,
    /// The usage record. Until it is registered a session's readings meter from a zero base and
    /// each metered change and quota window is dropped, as the command output and the readings
    /// ports drop theirs while the other ports refuse: the provider's stream never waits on it.
    pub usage: Arc<PortRegistration<Arc<dyn UsageSink>>>,
    /// The held price list each driver prices its requests from and marks its models in use on.
    /// Until it is registered a request stays unpriced, and each `mark_in_use` and
    /// `report_missing` call is dropped.
    pub price_list: Arc<PortRegistration<Arc<HeldPriceList>>>,
    /// Where a provider process exports its telemetry and the token it presents. A process started
    /// before it is registered starts with the person's telemetry settings withheld and no
    /// exporter set.
    pub telemetry_target: Arc<PortRegistration<Arc<TelemetryTarget>>>,
    /// The repricing's intake of a request a driver left unpriced. Until it is registered, a held
    /// request waits for the next start's pass.
    pub request_held: Arc<PortRegistration<Arc<dyn RequestHeldListener>>>,
    /// The running commands of every session, which each driver reports its agent's commands to
    /// and follows each command's channel into; a command reported before it is registered is
    /// dropped.
    pub command_output: Arc<PortRegistration<Arc<RunningCommandSets>>>,
    /// The capture around each command an agent runs through the wrapper's line form; while it is
    /// unregistered a wrapper is answered `Go` at once and its command is captured by nobody, as
    /// the readings ports drop theirs.
    pub command_capture: Arc<PortRegistration<Arc<dyn CommandCapture>>>,
    /// The copy kept before each edit an agent's file tool makes; while it is unregistered an
    /// edit is answered at once and nothing is copied, as the command capture port drops its
    /// windows.
    pub edit_checkpoint: Arc<PortRegistration<Arc<dyn EditCheckpoint>>>,
    /// The turn readings each run's working line reads; a reading made before it is registered is
    /// dropped.
    pub turn_readings: Arc<PortRegistration<Arc<dyn TurnReadingPublisher>>>,
    /// The context reading each session's ring and `Context` section read; a reading made before
    /// it is registered is dropped.
    pub context_readings: Arc<PortRegistration<Arc<dyn ContextReadingPublisher>>>,
    /// What became of each message between sessions, as a provider tells it; a reading made before
    /// it is registered is dropped.
    pub session_message_readings: Arc<PortRegistration<Arc<dyn SessionMessageReadingPublisher>>>,
    /// The idle sleep's wake of a sleeping session for a message its inbox received; a driver that
    /// finds it unregistered refuses the message.
    pub session_wakes: Arc<PortRegistration<Arc<dyn SessionWaker>>>,
    /// The idle sleep's store of a session's kept schedules, which a driver calls as the timed
    /// fires it keeps change; a driver that finds it unregistered leaves them to the next check.
    pub session_schedule_stores: Arc<PortRegistration<Arc<dyn SessionScheduleStore>>>,
    /// The stored resume and kept schedules of a sleeping session a driver holds nothing for in
    /// memory; a driver that finds it unregistered fails the wake.
    pub session_resumes: Arc<PortRegistration<Arc<dyn SessionResumeReader>>>,
    /// The database writer the calibration stores its limits through.
    pub database_writer: Arc<PortRegistration<Arc<DatabaseWriter>>>,
    /// The approval pipeline's intake of permission asks.
    pub permission_asks: Arc<PortRegistration<Arc<dyn PermissionAskPort>>>,
    /// The questions card's intake.
    pub questions: Arc<PortRegistration<Arc<dyn QuestionPort>>>,
    /// The tool servers' prompts for the `/` list; until it is registered, the list holds none.
    pub server_prompts: Arc<PortRegistration<Arc<dyn ServerPromptPort>>>,
    /// The plan record's intake.
    pub plans: Arc<PortRegistration<Arc<dyn PlanPort>>>,
    /// The approval pipeline's intake of reviewer blocks, and its release of held presses.
    pub reviewer_denials: Arc<PortRegistration<Arc<dyn ReviewerDenialPort>>>,
    /// The record of the advisor Claude Code resolved for a session no one picked one for.
    pub session_advisors: Arc<PortRegistration<Arc<dyn SessionAdvisorStore>>>,
    /// The rules in force on each session.
    pub session_rules: Arc<PortRegistration<Arc<dyn SessionRulePort>>>,
    /// The places the daemon runs sessions in, which each session's inbox address is composed for.
    pub session_places: Arc<PortRegistration<Arc<[SessionPlace]>>>,
    /// Fired after a provider installation reading changes in any place.
    pub installation_changes: tokio::sync::watch::Sender<()>,
    /// The daemon's tool servers, reached in process.
    pub in_process_tool_servers: Arc<PortRegistration<Arc<dyn InProcessToolServers>>>,
    /// The daemon's tool servers, reached at an address.
    pub tool_server_route: Arc<PortRegistration<Arc<dyn ToolServerRoute>>>,
    /// The daemon's private project declarations, for providers without that scope.
    pub private_mcp_servers: Arc<PortRegistration<Arc<dyn PrivateMcpServers>>>,
    /// The one callback-tool dispatcher, which each spawn's callback tools are bound through.
    pub callback_tool_host: Arc<PortRegistration<Arc<CallbackToolHost>>>,
    /// The daemon calls for which the provider receives a task handle.
    pub background_tasks: Arc<BackgroundCalls>,
    /// The agents stream's wakeup for a live binding report, dropped before registration.
    pub binding_reports: BindingReports,
    /// The daemon's follow of a level or mode a provider reported running.
    pub session_level_followers: Arc<PortRegistration<Arc<dyn SessionLevelFollower>>>,
    /// The pause and continue of runs.
    pub run_pauses: Arc<PortRegistration<Arc<dyn RunPauses>>>,
    /// The messages waiting for paused runs, as the run queue holds them.
    pub continued_messages: Arc<PortRegistration<Arc<dyn ContinuedMessages>>>,
    /// The record of each session a driver moved onto another account with no switch waiting on
    /// the move; a move made before it is registered is logged and goes unrecorded.
    pub session_account_moves: Arc<PortRegistration<Arc<dyn SessionAccountMoveRecorder>>>,
    /// The daemon's one lock on account homes, which a driver's renewal in an account's home holds
    /// so no other act runs there meanwhile; a renewal asked for before it is registered is
    /// refused.
    pub account_home_lock: Arc<PortRegistration<Arc<AccountHomeLock>>>,
    /// The status lines under running tool calls; a status published before it is registered is
    /// dropped.
    pub tool_call_statuses: Arc<PortRegistration<Arc<dyn ToolCallStatusPublisher>>>,
    /// The session logs' held tool calls, which a resumed session follows or settles, a closed
    /// session settles, and the start after a restart settles for each resting session before any
    /// resumes; a session resumed before it is registered rebuilds none, and a session closed, or
    /// settled at the start, before it is registered settles none.
    pub held_tool_calls: Arc<PortRegistration<Arc<dyn HeldToolCallReads>>>,
    /// The session's agent tree, which a pre-tool hook looks up the helper a tool call names in.
    pub agent_tree_lookup: Arc<PortRegistration<Arc<dyn AgentTreeLookup>>>,
    /// The daemon's session directory, which a send hook looks another session up in.
    pub session_directory_lookup: Arc<PortRegistration<Arc<dyn SessionDirectoryLookup>>>,
    /// The daemon's copy of bun, which a step that runs under bun asks its path from; a step that
    /// asks before it is registered refuses.
    pub bun_program: Arc<PortRegistration<Arc<dyn BunProgram>>>,
    /// The raw-message bucket, which each driver's reader hands every message the provider sends;
    /// a message read before it is registered is not recorded.
    pub raw_provider_messages: Arc<PortRegistration<Arc<dyn RawProviderMessages>>>,
    /// The tool-trace bucket, which each driver hands every tool call it delivers with its result;
    /// a call delivered before it is registered is not recorded.
    pub tool_traces: Arc<PortRegistration<Arc<dyn ToolTraces>>>,
    /// A chat's versions' intake of each write its agent's own file tool makes, which each driver
    /// opens a call on and settles. Until it is registered a chat's versions come from its
    /// workspace's watch alone, and a driver's open and settle are dropped.
    pub file_tool_writes: Arc<PortRegistration<Arc<dyn FileToolWritePort>>>,
}

impl Default for DriverPorts {
    fn default() -> Self {
        Self::new()
    }
}

impl DriverPorts {
    /// Keeps the session's approval, tool and delivery ports, isolating reports and controls that
    /// describe only its lead. Callback registrations belong to one live conversation.
    pub fn for_agent(&self) -> Arc<Self> {
        let callback_tool_host = Arc::new(PortRegistration::new("callback tool host"));
        if let Some(host) = self.callback_tool_host.port() {
            callback_tool_host
                .register(Arc::new(host.for_agent()))
                .expect("a new registration");
        }
        Arc::new(Self {
            callback_tool_host,
            binding_reports: Arc::new(PortRegistration::new("binding reports")),
            session_level_followers: Arc::new(PortRegistration::new("session level followers")),
            session_advisors: Arc::new(PortRegistration::new("session advisors")),
            context_readings: Arc::new(PortRegistration::new("context readings")),
            turn_readings: Arc::new(PortRegistration::new("turn readings")),
            process_gone: Arc::new(PortRegistration::new("process gone")),
            session_relaunched: Arc::new(PortRegistration::new("session relaunched")),
            ..self.clone()
        })
    }

    /// Every port unregistered, for the daemon's start to register.
    pub fn new() -> Self {
        Self {
            agent_hooks: Arc::new(PortRegistration::new("saved agent hooks")),
            session_packs: Arc::new(PortRegistration::new("session packs")),
            spawn_contexts: Arc::new(PortRegistration::new("spawn contexts")),
            provider_accounts: Arc::new(PortRegistration::new("provider accounts")),
            provider_account_registry: Arc::new(PortRegistration::new("provider account registry")),
            run_engine: Arc::new(PortRegistration::new("run engine")),
            inbound_dispatch: Arc::new(PortRegistration::new("inbound dispatch")),
            daemon_turn_bindings: Arc::new(PortRegistration::new("daemon turn bindings")),
            repositories: Arc::new(PortRegistration::new("repositories")),
            message_taken: Arc::new(PortRegistration::new("message taken")),
            message_refused: Arc::new(PortRegistration::new("message refused")),
            message_given_back: Arc::new(PortRegistration::new("message given back")),
            continue_given_back: Arc::new(PortRegistration::new("continue given back")),
            lead_free_runs: Arc::new(PortRegistration::new("lead free runs")),
            session_titles: Arc::new(PortRegistration::new("session titles")),
            session_relaunched: Arc::new(PortRegistration::new("session relaunched")),
            process_gone: Arc::new(PortRegistration::new("process gone")),
            usage: Arc::new(PortRegistration::new("usage")),
            price_list: Arc::new(PortRegistration::new("price list")),
            telemetry_target: Arc::new(PortRegistration::new("telemetry target")),
            request_held: Arc::new(PortRegistration::new("request held")),
            command_output: Arc::new(PortRegistration::new("command output")),
            command_capture: Arc::new(PortRegistration::new("command capture")),
            edit_checkpoint: Arc::new(PortRegistration::new("edit checkpoint")),
            turn_readings: Arc::new(PortRegistration::new("turn readings")),
            context_readings: Arc::new(PortRegistration::new("context readings")),
            session_message_readings: Arc::new(PortRegistration::new("session message readings")),
            session_wakes: Arc::new(PortRegistration::new("session wakes")),
            session_schedule_stores: Arc::new(PortRegistration::new("session schedule stores")),
            session_resumes: Arc::new(PortRegistration::new("session resumes")),
            database_writer: Arc::new(PortRegistration::new("database writer")),
            permission_asks: Arc::new(PortRegistration::new("permission asks")),
            questions: Arc::new(PortRegistration::new("questions")),
            server_prompts: Arc::new(PortRegistration::new("server prompts")),
            plans: Arc::new(PortRegistration::new("plans")),
            reviewer_denials: Arc::new(PortRegistration::new("reviewer denials")),
            session_advisors: Arc::new(PortRegistration::new("session advisors")),
            session_rules: Arc::new(PortRegistration::new("session rules")),
            session_places: Arc::new(PortRegistration::new("session places")),
            installation_changes: tokio::sync::watch::channel(()).0,
            in_process_tool_servers: Arc::new(PortRegistration::new("in-process tool servers")),
            private_mcp_servers: Arc::new(PortRegistration::new("private MCP servers")),
            tool_server_route: Arc::new(PortRegistration::new("tool server route")),
            callback_tool_host: Arc::new(PortRegistration::new("callback tool host")),
            background_tasks: Arc::default(),
            binding_reports: Arc::new(PortRegistration::new("binding reports")),
            session_level_followers: Arc::new(PortRegistration::new("session level followers")),
            run_pauses: Arc::new(PortRegistration::new("run pauses")),
            continued_messages: Arc::new(PortRegistration::new("continued messages")),
            session_account_moves: Arc::new(PortRegistration::new("session account moves")),
            account_home_lock: Arc::new(PortRegistration::new("account home lock")),
            tool_call_statuses: Arc::new(PortRegistration::new("tool call statuses")),
            held_tool_calls: Arc::new(PortRegistration::new("held tool calls")),
            agent_tree_lookup: Arc::new(PortRegistration::new("agent tree lookup")),
            session_directory_lookup: Arc::new(PortRegistration::new("session directory lookup")),
            bun_program: Arc::new(PortRegistration::new("bun program")),
            raw_provider_messages: Arc::new(PortRegistration::new("raw provider messages")),
            tool_traces: Arc::new(PortRegistration::new("tool traces")),
            file_tool_writes: Arc::new(PortRegistration::new("file tool writes")),
        }
    }
}

/// The session names no folder its runs work in yet, as before its workspace is set up.
#[derive(Debug, thiserror::Error)]
#[error("session {session_id} names no folder to work in yet")]
pub struct NoRunFolder {
    /// The session.
    pub session_id: SessionId,
}

/// The folder `session_id`'s runs work in, read through the registered spawn contexts; `None`
/// where the session names none yet. Fails as [`DriverError::Internal`] while the port is
/// unregistered and as the resolution fails.
pub async fn resolve_run_folder(
    spawn_contexts: &PortRegistration<Arc<dyn SessionSpawnContextResolver>>,
    session_id: SessionId,
) -> Result<Option<PathBuf>, DriverError> {
    spawn_contexts
        .require_port()
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .resolve_run_folder(session_id)
        .await
        .map_err(DriverError::Internal)
}

/// The folder `session_id`'s runs work in, for a read that cannot go on without one. Fails as
/// [`resolve_run_folder`] does, and as [`DriverError::Internal`] holding [`NoRunFolder`] where the
/// session names none yet.
pub async fn require_run_folder(
    spawn_contexts: &PortRegistration<Arc<dyn SessionSpawnContextResolver>>,
    session_id: SessionId,
) -> Result<PathBuf, DriverError> {
    resolve_run_folder(spawn_contexts, session_id)
        .await?
        .ok_or_else(|| DriverError::Internal(Box::new(NoRunFolder { session_id })))
}

/// Pin the base without sending a repository-controlled name to the provider. HEAD must
/// include commits made before the review's turn runs. Fails if the base cannot be verified.
pub async fn resolve_review_range(
    spawn_contexts: &PortRegistration<Arc<dyn SessionSpawnContextResolver>>,
    session_id: SessionId,
    run_id: RunId,
) -> Result<String, DriverError> {
    let base = spawn_contexts
        .require_port()
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .resolve_review_base(session_id, run_id)
        .await
        .map_err(|source| {
            setup_refusal(
                "Couldn’t find a base for this branch. Check that the base branch and its shared \
                 history are available in this checkout, then try again.",
                RefusalCode::GitActionUnavailable,
                source,
            )
        })?;
    Ok(format!("{}...HEAD", base.as_str()))
}
