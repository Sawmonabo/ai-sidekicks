//! Drivers accept trusted daemon parameters and check provider output at the boundary. Authority
//! to run stays local even when the provider uses a remote service.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use futures::future::BoxFuture;
use secrecy::SecretString;
use serde_json::{Map, Value};
use sidekicks_contracts::machine::settings::ProviderRowValues;
use sidekicks_contracts::mcp::server::config::McpServerConfigInput;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpWritableBindingRef};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::declaration::{ProviderRow, ProviderSessionOption};
use sidekicks_contracts::provider::driver::capabilities::{ProviderMode, ProviderModel};
use sidekicks_contracts::provider::driver::commands::ProviderCommandBindingGroup;
use sidekicks_contracts::provider::driver::compaction::CompactionAnswer;
use sidekicks_contracts::provider::driver::methods::ProviderLeadReadResponse;
use sidekicks_contracts::run::queue::QueuedSkillPick;
use sidekicks_contracts::session::controls::methods::SessionCommandAnswer;
use sidekicks_contracts::session::controls::methods::TerminalProviderSession;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use tokio::time::Instant;

use crate::command::channel::stop::StoppedCommandParties;
use crate::command::helper_background::HelperBackgroundParams;
use crate::driver::agent_tools::AgentToolCaller;
use crate::driver::attachments::PictureRefusal;
use crate::driver::context_window::CompactionSetting;
use crate::driver::contract::account::ProviderAccountLegs;
use crate::driver::contract::error::DriverError;
use crate::driver::contract::known_names::{KnownNamesParams, ProviderKnownNames};
use crate::driver::contract::params_and_results::{
    ApplyRowValueParams, CompactContextParams, GetCapabilitiesResult, LeadBindingCheckParams,
    LeadReadParams, ListModelsParams, ListModesParams, ListProviderCommandsParams, ObservedBinding,
    ProviderCommandsSubscription, ProviderReportedLevel, RespondToRequestParams,
    SessionProcessState, StandaloneTerminalSession, StartRunParams,
};
use crate::driver::contract::plan_verdict::{AnswerPlanParams, PlanVerdictAnswer};
use crate::driver::contract::sign_in::{
    McpServerAddressRead, McpServerAddressReading, McpSignInEntryReading, ProviderSignInTakeover,
    ProviderSignInTakeoverRequest,
};
use crate::driver::daemon_stop::DaemonStopIntent;
use crate::driver::idle_sleep::{IdleSleepHolds, SessionSleepState};
use crate::driver::mcp_server::project_servers::ProjectMcpServers;
use crate::driver::mcp_server::read::{McpServersReadRequest, ProviderMcpServersReading};
use crate::driver::mcp_server::resources::{
    McpResourceReadSource, McpResourceSource, McpServerLaunch, McpServerReach,
};
use crate::driver::mcp_server::session_switch::SessionMcpServers;
use crate::driver::mcp_server::write::{
    McpServerEntry, McpServerObserved, McpServerWrite, McpServerWriteOutcome, McpServerWriteRefusal,
};
use crate::driver::message_handing::MessageHanding;
use crate::driver::record_reading::{ReadRecordParams, RecordReading};
use crate::driver::rewind::{
    RewindConversationParams, RewindConversationResult, RewindTargetAsk, RewindTargetPresence,
};
use crate::driver::run_control::{
    AnswerProviderChoiceParams, AnswerProviderChoiceResult, ApplyInterventionParams,
    ApplyInterventionResponse, FasterModelRetryOutcome, FasterModelRetryParams,
    FindTakenMessagesParams, HelperStopOutcome, HelperStopParams, InterruptRunRequest,
    OverrideDenialParams, PauseRunParams, PickedSkill, ReattachHelpersParams, ResumeRunOutcome,
    ResumeRunParams, TakenMessages, WithdrawQueuedMessageParams, WithdrawQueuedMessageResult,
};
use crate::driver::session_control::{
    AnswerSessionCommandParams, AskSideQuestionParams, ClearSessionGoalParams, CloseSessionParams,
    CreateSessionParams, DriverGoalResult, DriverHandoverBriefResult, DriverResumeResult,
    EndKeptTurnsParams, ExportHandoverBriefParams, ForkSessionParams, KeptTurnsEnding,
    MoveSessionToForkParams, MoveSessionToForkResult, NameSessionParams, ProviderBuildChange,
    ProviderCommandsListener, ProviderSessionHandle, PurgeSessionParams, ResumeSessionParams,
    RevokeRuleParams, SetSessionGoalParams, SettleHeldToolCallsParams, StartingLevel,
    StartingLevelParams, SubscribeProviderCommandsParams, UpdatePermissionLevelParams,
    UpdateSessionModeParams,
};
use crate::driver::session_messages::{
    SessionMessageDelivery, SessionMessageSent, SessionWaitWording,
};
use crate::driver::task_list::{TaskListChange, ToolCallRecord};
use crate::port::running_command_publisher::{
    RunningCommandParams, StopCommandParams, WriteCommandInputParams,
};
use crate::port::session_inbox_address::SessionInboxAddresser;
use crate::pricing::receiver::TelemetryExportReader;
use crate::pricing::rule::RequestPricer;

pub mod account;
pub mod error;
pub mod hook_command;
pub mod known_names;
pub mod params_and_results;
pub mod plan_verdict;
pub mod sign_in;

/// The operations every provider driver carries out for the daemon. Each refusal comes back as
/// [`DriverError::Refused`]; an operation gated on a capability flag the driver does not declare
/// is refused as `provider.capability.unsupported` before it reaches the driver.
#[cfg_attr(any(test, feature = "test-support"), mockall::automock)]
pub trait ProviderDriver:
    hook_command::HookCommandAnswering
    + super::command_sandbox::StepCommands
    + super::native_helpers::NativeHelpers
    + super::agent_run::AgentRunDriver
    + super::plugin::ProviderPluginAccess
    + super::import::ProviderConversationAccess
    + super::skill::SkillInventory
    + crate::voice::VoiceProvider
    + Send
    + Sync
{
    /// The provider's own cloud actions, absent when it offers none.
    fn cloud_tasks(&self) -> Option<crate::cloud::ProviderCloudTasks>;

    /// Opens a provider session and binds its spawn-time legs.
    fn create_session(
        &self,
        params: CreateSessionParams,
    ) -> BoxFuture<'_, Result<ProviderSessionHandle, DriverError>>;

    /// Resumes a session in a fresh process; a resume that fails answers the `Failed` arm, never
    /// a replacement session.
    fn resume_session(
        &self,
        params: ResumeSessionParams,
    ) -> BoxFuture<'_, Result<DriverResumeResult, DriverError>>;

    /// Ends kept turns the daemon will not resume. The returned handle settles when the
    /// driver's cleanup under `params.stop` finishes.
    fn end_kept_turns(
        &self,
        params: EndKeptTurnsParams,
    ) -> BoxFuture<'_, Result<KeptTurnsEnding, DriverError>>;

    /// Waits until the session's process no longer comes back on its own, so a run's binding is
    /// opened on the leg it settles on: answers once the process is live, and fails
    /// `provider.unavailable` once it reads down. Has no bound of its own; the caller bounds it.
    fn settle_session(&self, session_id: SessionId) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Starts one run's turn.
    fn start_run(&self, params: StartRunParams) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Interrupts one run.
    fn interrupt_run(&self, params: InterruptRunRequest) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Delivers a steer or carries out an interrupt on a live run; `degraded` answers a kind the
    /// driver cannot deliver at all. An interrupt that finds no turn in flight answers `Ok` with
    /// status `applied`, which the service records as applied and ends the run.
    fn apply_intervention(
        &self,
        params: ApplyInterventionParams,
    ) -> BoxFuture<'_, Result<ApplyInterventionResponse, DriverError>>;

    /// Copies through the selected message into an independent session at rest. A refusal
    /// leaves the source unchanged and no copy to close (gated on `sessionFork`).
    fn fork_session(
        &self,
        params: ForkSessionParams,
    ) -> BoxFuture<'_, Result<ProviderSessionHandle, DriverError>>;

    /// Whether agents stopped by a conversation cut can resume.
    fn can_resume_agents_after_cut(&self) -> bool {
        true
    }

    /// Moves the session onto a fork at a recorded position (gated on `sessionFork`).
    fn move_session_to_fork(
        &self,
        params: MoveSessionToForkParams,
    ) -> BoxFuture<'_, Result<MoveSessionToForkResult, DriverError>>;

    /// Cuts the bound conversation in place or restarts it on a fork after agreement.
    /// Stops a running turn and never touches workspace files (gated on `rollback`).
    fn rewind_conversation(
        &self,
        params: RewindConversationParams,
    ) -> BoxFuture<'_, Result<RewindConversationResult, DriverError>>;

    /// Checks the target before stopping work and again when the provider refuses a cut.
    /// The provider's record distinguishes an earlier cut from a missing source or a message
    /// that might require a restart. Fails if the record cannot be read.
    fn read_rewind_target(
        &self,
        params: RewindConversationParams,
    ) -> BoxFuture<'_, Result<RewindTargetPresence, DriverError>>;

    /// Whether the driver's cut needs a second read of the target after refusal.
    fn rewind_target_ask(&self) -> RewindTargetAsk;

    /// Updates the driver's record after `CutAway`, without asking the provider to cut
    /// again (gated on `rollback`). Fails if the record cannot be read.
    fn adopt_conversation_rewind(
        &self,
        params: RewindConversationParams,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Answers one interactive request the driver raised on a run.
    fn respond_to_request(
        &self,
        params: RespondToRequestParams,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Answers the person's verdict on a plan: a request the provider holds open for it is
    /// answered with the verdict, `NotHeld` once it was answered or withdrawn; a plan holding no
    /// request moves the session to Build for a build and answers its follow-up message. Fails as
    /// the answer's write or the mode move fails.
    fn answer_plan(
        &self,
        params: AnswerPlanParams,
    ) -> BoxFuture<'_, Result<PlanVerdictAnswer, DriverError>>;

    /// `Allow once` on a block the provider's own reviewer made, carried by the provider's own
    /// means: it reaches a running turn at once and starts a turn when none runs, and retries
    /// nothing itself. Called only for a block the driver reported as one a person may overrule.
    fn override_denial(
        &self,
        params: OverrideDenialParams,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Stops the lead run or a provider subagent's child run after the step in flight, by the
    /// provider's own hooks or a boundary interrupt where it has none; resolves once the provider
    /// has the request. The driver reports `paused` only once its hold took effect, never
    /// `running`, and a continue before then drops the pause.
    fn pause_run(&self, params: PauseRunParams) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Continues a paused or pausing run from where it stopped, with nothing repeated, delivering
    /// the waiting messages; resolves once the provider has the request. The outcome marks the
    /// hold lost where a call the pause held was withdrawn while it held, its hook connection gone.
    fn resume_run(
        &self,
        params: ResumeRunParams,
    ) -> BoxFuture<'_, Result<ResumeRunOutcome, DriverError>>;

    /// Reads the active provider record beyond the last matching message or tool call.
    fn read_record_after(
        &self,
        params: ReadRecordParams,
    ) -> BoxFuture<'_, Result<RecordReading, DriverError>>;

    /// Releases live notifications held for the resumed record, omitting starts already written.
    fn release_resumed_deliveries(
        &self,
        session_id: SessionId,
        written_item_ids: std::collections::BTreeSet<String>,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Finds handed messages in the provider's conversation once no live process holds them.
    /// An unreadable record fails the lookup. An unanswered request waits for the next settle.
    fn find_taken_messages(
        &self,
        params: FindTakenMessagesParams,
    ) -> BoxFuture<'_, Result<TakenMessages, DriverError>>;

    /// Takes back a steer the provider has not read yet (gated on `steer`); an edit is a withdraw
    /// and a new send.
    fn withdraw_queued_message(
        &self,
        params: WithdrawQueuedMessageParams,
    ) -> BoxFuture<'_, Result<WithdrawQueuedMessageResult, DriverError>>;

    /// How the provider takes the messages the run queue hands a running turn: a fixed fact of
    /// the driver, which the queue reads instead of naming the provider.
    fn message_handing(&self) -> MessageHanding;

    /// Whether resolving a message's skill picks starts a provider process where none runs the
    /// session, which the memory gate then weighs: a fixed fact of the driver. A driver that reads
    /// its picks from the provider's own list does.
    fn skill_resolve_starts_process(&self) -> bool {
        true
    }

    /// The provider's own refusal of a picture too large for it, which staging asks for each
    /// file: a fixed fact of the driver; `None` where it sets no limit.
    fn picture_refusal(&self) -> Option<PictureRefusal> {
        None
    }

    /// How many files one message takes, a fixed fact of the driver; `None` where it sets none.
    fn attachment_count_limit(&self) -> Option<u64> {
        None
    }

    /// Whether the provider takes a message's files at all, a fixed fact of the driver.
    fn takes_attachments(&self) -> bool {
        true
    }

    /// The reader of the telemetry the provider's processes export, which the daemon hands the
    /// receiver under the provider's id; `None` where the provider exports none.
    fn telemetry_export_reader(&self) -> Option<Arc<dyn TelemetryExportReader>> {
        None
    }

    /// The rule that prices this provider's requests, which its live pricing and the repricing of
    /// held requests both call; `None` where the driver prices none.
    fn request_pricer(&self) -> Option<Arc<dyn RequestPricer>> {
        None
    }

    /// The app's advisor pick, including an explicit off, or none to keep the provider's setting.
    #[expect(
        unused_variables,
        reason = "only a driver whose provider offers an advisor reads the app's values"
    )]
    fn session_advisor_pick(&self, app_values: &ProviderRowValues) -> Option<Option<String>> {
        None
    }

    /// Whether a run here starts a process against this account for the memory gate.
    fn starts_process(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, bool>;

    /// Resolves picks in order or refuses an unlisted pick with [`DriverError::SkillNotListed`].
    fn resolve_skill_picks(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        picks: Vec<QueuedSkillPick>,
    ) -> BoxFuture<'_, Result<Vec<PickedSkill>, DriverError>>;

    /// Answers a choice the provider holds the run on; a provider that never asks one answers
    /// `NotPending`.
    fn answer_provider_choice(
        &self,
        params: AnswerProviderChoiceParams,
    ) -> BoxFuture<'_, Result<AnswerProviderChoiceResult, DriverError>>;

    /// Stops the held turn and sends its message again on the named model, adding no row; a
    /// provider that never holds a turn for a safety check answers `Rejected`.
    fn retry_turn_on_faster_model(
        &self,
        params: FasterModelRetryParams,
    ) -> BoxFuture<'_, Result<FasterModelRetryOutcome, DriverError>>;

    /// The level and mode a new session starts at, as its provider's own settings for the folder
    /// set them, moved to the nearest more careful level it runs. Where the provider itself refuses
    /// those settings, the most careful level with the provider's words, where it gave any, as the
    /// answer's warning; fails when a settings file that may set them cannot be read.
    fn read_starting_level(
        &self,
        params: StartingLevelParams,
    ) -> BoxFuture<'_, Result<StartingLevel, DriverError>>;

    /// Moves the live session to another permission level from its next request, never by
    /// relaunch.
    fn update_permission_level(
        &self,
        params: UpdatePermissionLevelParams,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Takes a revoked rule out of force where its provider keeps it, before it resolves; a
    /// session that is not live reads its rules again when it opens.
    fn revoke_rule(&self, params: RevokeRuleParams) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Starts a session whose provider process ended and stayed down and resumes it as
    /// `resume_session` does; where one process serves several sessions, it restarts that process
    /// and resumes every conversation it held (gated on `resume`).
    fn restart_session(
        &self,
        params: ResumeSessionParams,
    ) -> BoxFuture<'_, Result<DriverResumeResult, DriverError>>;

    /// Moves every live session onto the provider build that replaced the running one, each when
    /// its running reply ends or at once while idle.
    fn move_to_provider_build(
        &self,
        change: ProviderBuildChange,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Deletes the provider's own copy of each conversation the session opened, from every account
    /// home it ran in; a conversation that fails to delete fails the call after the rest were
    /// tried.
    fn purge_session(&self, params: PurgeSessionParams) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Sets the session goal on the target agent's live binding (gated on `sessionGoals`); a
    /// provider that did not take it answers `Degraded`.
    fn set_session_goal(
        &self,
        params: SetSessionGoalParams,
    ) -> BoxFuture<'_, Result<DriverGoalResult, DriverError>>;

    /// Clears the session goal on one live binding (gated on `sessionGoals`); a provider that did
    /// not clear it answers `Degraded`.
    fn clear_session_goal(
        &self,
        params: ClearSessionGoalParams,
    ) -> BoxFuture<'_, Result<DriverGoalResult, DriverError>>;

    /// Closes one session.
    fn close_session(&self, params: CloseSessionParams) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Settles background calls on stop, recovery or undo. Undo needs a live process and
    /// records each close before it answers.
    fn settle_held_tool_calls(
        &self,
        params: SettleHeldToolCallsParams,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Names a session from its first exchange on the live leg or its account, recording spend
    /// against its binding. A cancellation, timeout or missing name answers `None`.
    fn name_session(
        &self,
        params: NameSessionParams,
    ) -> BoxFuture<'_, Result<Option<String>, DriverError>>;

    /// Renames a live or stored session on its account, failing if the provider refuses.
    /// A session that never ran has no name to change.
    fn tell_session_name(
        &self,
        session_id: SessionId,
        name: String,
        is_automatic: bool,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Resolves the lead for a draft without a turn. Fails when the provider cannot be read.
    fn read_lead(
        &self,
        params: LeadReadParams,
    ) -> BoxFuture<'_, Result<ProviderLeadReadResponse, DriverError>>;

    /// The provider's models for a session's model control, read against the account the params
    /// name, or the provider's current account where they name none.
    fn list_models(
        &self,
        params: ListModelsParams,
    ) -> BoxFuture<'_, Result<Vec<ProviderModel>, DriverError>>;

    /// Checks the lead's session options against the driver's declarations without starting a
    /// process. A refused option answers `agent.providerAxisInvalid`.
    fn check_lead_binding(&self, params: LeadBindingCheckParams) -> Result<(), DriverError>;

    /// The modes for this account and model, defaulting to the current account and system.
    fn list_modes(
        &self,
        params: ListModesParams,
    ) -> BoxFuture<'_, Result<Vec<ProviderMode>, DriverError>>;

    /// The driver's capability flags, tool declarations and provider version, read live.
    fn get_capabilities(&self) -> BoxFuture<'_, Result<GetCapabilitiesResult, DriverError>>;

    /// Reads declared and loaded tool servers for the requested roots, accounts and bindings.
    fn read_mcp_servers(
        &self,
        request: McpServersReadRequest,
    ) -> BoxFuture<'_, Result<ProviderMcpServersReading, DriverError>>;

    /// Requests fresh tool server status where sessions need a prompt to send it.
    fn reread_live_mcp_statuses(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    /// Reads a server's config and version for a later write. Refuses unreadable config.
    fn observe_mcp_server(
        &self,
        binding: McpServerBindingRef,
    ) -> BoxFuture<'_, Result<McpServerObserved, DriverError>>;

    /// The entry the provider's config holds for `binding` once `config` is written over
    /// `before`, every member the declaration does not model kept as it was. Refused before any
    /// write: `EntryInvalid` for a transport, member or value the provider does not take, and
    /// `Provider` over a switch by a provider whose config keeps none.
    fn compose_mcp_server(
        &self,
        binding: &McpWritableBindingRef,
        config: &McpServerConfigInput,
        before: &McpServerObserved,
    ) -> Result<McpServerEntry, McpServerWriteRefusal>;

    /// Writes `write` to the provider's own config against `before`, the binding as observed,
    /// answering `Unknown` where the write may or may not have landed. A provider whose config
    /// keeps no switch answers a `SetEnabled` `Refused(Provider)`, though the daemon keeps that
    /// switch itself and never sends one.
    fn write_mcp_server(
        &self,
        write: McpServerWrite,
        before: McpServerObserved,
    ) -> BoxFuture<'_, McpServerWriteOutcome>;

    /// Resolves one server's transport inside the driver after the call is approved.
    /// The raw values are for the session's MCP client alone.
    fn read_mcp_server_reach(
        &self,
        launch: McpServerLaunch,
    ) -> BoxFuture<'_, Result<McpServerReach, DriverError>>;

    /// Where the resources of `server_name`, one of `session_id`'s own servers, come from: the
    /// provider's own list, how the daemon reaches the server to list them, or the provider's own
    /// sign-in, which the daemon never reads. Refused `mcp.server.notRunning` for a name that is
    /// not the session's, and as the provider's read fails.
    fn list_mcp_resources(
        &self,
        session_id: SessionId,
        server_name: McpServerName,
    ) -> BoxFuture<'_, Result<McpResourceSource, DriverError>>;

    /// Where `uri`, a resource of `server_name`, is read: the provider's own read, the reach the
    /// list uses, or the provider's sign-in, never read. Refused as the list is.
    fn read_mcp_resource(
        &self,
        session_id: SessionId,
        server_name: McpServerName,
        uri: String,
    ) -> BoxFuture<'_, Result<McpResourceReadSource, DriverError>>;

    /// The switch of a session's own set of tool servers, where the driver starts each session
    /// with one; `None` where it does not.
    fn session_mcp_servers(&self) -> Option<Arc<dyn SessionMcpServers>> {
        None
    }

    /// The list and switch of the person's own tool servers, where the provider's sessions load
    /// them themselves and its switch of one is the project's; `None` where it is not.
    fn project_mcp_servers(&self) -> Option<Arc<dyn ProjectMcpServers>> {
        None
    }

    /// Compacts the session's conversation on the person's request (gated on
    /// `contextCompaction`), whether a run is live or the session is at rest. Fails with
    /// [`DriverError::SessionTurnInFlight`], sending nothing, while a turn of the session runs.
    /// The wait has no time limit of the driver's own: it ends `applied` on the provider's own
    /// compaction evidence, never on the request being accepted; `failed` with `notCompacted` or
    /// `nothingToCompact`, and the provider's words where it gave any, when the compaction's own
    /// turn or command ends without it; or `bindingLost` when the session's process ends. A later
    /// compaction normalizes as an unrequested one.
    fn compact_context(
        &self,
        params: CompactContextParams,
    ) -> BoxFuture<'_, Result<CompactionAnswer, DriverError>>;

    /// Answers once `session_id`'s turn, as the driver keeps it, changes after this call: a hold
    /// let go, a run's end, or the end of a command of the driver's own that held it. A driver that
    /// hands items for the next turn during a turn also answers at a hold taken, the session's
    /// first included, which a held compaction's hand waits on. Taken before a call the driver may
    /// refuse for a turn in flight, it wakes for a change during that call.
    fn when_turn_changes(&self, session_id: SessionId) -> BoxFuture<'static, ()>;

    /// The provider's own commands and skills for the bound session (gated on `providerCommands`):
    /// one group carrying the params' run and binding, every entry stamped with that binding. A
    /// live session's list is held with it; a driver that can read the list with no live process
    /// reads it afresh and holds nothing.
    fn list_provider_commands(
        &self,
        params: ListProviderCommandsParams,
    ) -> BoxFuture<'_, Result<ProviderCommandBindingGroup, DriverError>>;

    /// Every name the bound session knows on its provider, which a seed crossing to another
    /// provider is cleaned of (gated on `providerCommands`): the entries `list_provider_commands`
    /// would list, live or at rest, the agents the session offers, and the names its tool-server
    /// tools are delivered under, where the provider reports them. It holds nothing.
    fn list_known_names(
        &self,
        params: KnownNamesParams,
    ) -> BoxFuture<'_, Result<ProviderKnownNames, DriverError>>;

    /// Stops the agent's running command `params` names for its cause, telling the run that
    /// started it only for the person's stop, and answers once the provider acknowledged the stop,
    /// with the parties of the command's wrapper the stop reached, whose ends a caller may wait
    /// on; refused `provider.capability.unsupported` where the provider relays no stop.
    fn stop_command(
        &self,
        params: StopCommandParams,
    ) -> BoxFuture<'_, Result<StoppedCommandParties, DriverError>>;

    /// Moves the agent's running command to the background, answering whether the provider moved
    /// it, `false` when the agent no longer waited on it; refused `provider.capability.unsupported`
    /// where the provider moves none.
    fn move_command_to_background(
        &self,
        params: RunningCommandParams,
    ) -> BoxFuture<'_, Result<bool, DriverError>>;

    /// Moves a helper of the provider's own that a thread of the session waits on to the
    /// background, answering whether the provider moved it, `false` when no thread waited on it;
    /// refused `provider.capability.unsupported` where the provider moves no helper.
    fn move_helper_to_background(
        &self,
        params: HelperBackgroundParams,
    ) -> BoxFuture<'_, Result<bool, DriverError>>;

    /// Writes the person's input to the agent's running command, then ends its input where asked;
    /// refused `provider.capability.unsupported` where the provider takes none.
    fn write_command_input(
        &self,
        params: WriteCommandInputParams,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// The holds the provider keeps on `session_id` that keep its process up: the requests it
    /// holds open, a side question and its timed fires. A provider whose sessions never sleep
    /// answers none. Fails when the provider's state cannot be read.
    fn idle_sleep_holds(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<IdleSleepHolds, DriverError>>;

    /// Stops `session_id`'s idle process, keeping its conversation, account, settings and inbox
    /// for its wake, and answers where that left it once the process exited; a provider whose
    /// sessions never sleep leaves it awake. The idle sleep calls it under the session's lock,
    /// once it found no hold.
    fn sleep_session(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<SessionSleepState, DriverError>>;

    /// Resumes a sleeping `session_id` on the same conversation, account, folder, settings and
    /// permission level, reads its command list and tool servers again, and answers once it is
    /// up; a session that is awake answers at once. Fails with the driver's own start refusal
    /// when the resume fails, leaving it asleep.
    fn wake_session(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<SessionSleepState, DriverError>>;

    /// What `call`, one of the provider's tool calls, does to the agent's task list; `None` for a
    /// call that is not a task-list call, which the transcript shows as a row.
    #[expect(
        clippy::elidable_lifetime_names,
        reason = "the mock the trait derives needs the call's lifetime named"
    )]
    fn task_list_change<'call>(&self, call: &ToolCallRecord<'call>) -> Option<TaskListChange>;

    /// Stops a helper whose own run passed its token limit, alone, while its lead goes on: the
    /// provider refuses the helper's next tool use with [`HelperStopReason::TokenLimit`]'s
    /// sentence, or ends the helper's own turn where it cannot refuse one. Resolves once the
    /// provider has the request.
    ///
    /// [`HelperStopReason::TokenLimit`]: crate::driver::run_control::HelperStopReason::TokenLimit
    fn stop_helper_at_token_limit(
        &self,
        params: HelperStopParams,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Stops one helper alone from the console, while its lead goes on, and answers how the
    /// provider took it: stopped for good, its running turn interrupted, found interrupted, or
    /// already ended. The provider's own deadline bounds it; an error or a passed deadline is
    /// `Err`.
    fn stop_child_run(
        &self,
        params: HelperStopParams,
    ) -> BoxFuture<'_, Result<HelperStopOutcome, DriverError>>;

    /// Attaches what the provider still holds of `params.helpers` after a restart, in the order
    /// given, parents first; a helper it can no longer attach is left as the restart's settle
    /// recorded it. Fails only for a session the driver no longer runs.
    #[expect(
        unused_variables,
        reason = "only a driver whose helpers outlive its process reads the helpers"
    )]
    fn reattach_helpers(
        &self,
        params: ReattachHelpersParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        // A provider whose helpers end with its process holds none past a restart, so it answers
        // at once; a helper's continuation arrives as a new start the daemon reads off its tree.
        Box::pin(async { Ok(()) })
    }

    /// Reads the live session's applied effort, speed and options without a provider request.
    /// No live process means no observations.
    fn observed_binding_for(&self, session_id: &SessionId) -> ObservedBinding;

    /// The level and session mode the provider itself moved the session's live process to, read
    /// from its newest report; `None` with no live process, no report, or a report the daemon's
    /// own move caused. A read of state the driver holds, never a request.
    fn reported_level(&self, session_id: &SessionId) -> Option<ProviderReportedLevel>;

    /// The rows the driver declares on its provider's settings, each with its live value in every
    /// place, as `provider.list` serves them, `app_values` being the values the app stored for
    /// them; read again after each change.
    fn read_rows(
        &self,
        app_values: ProviderRowValues,
    ) -> BoxFuture<'_, Result<Vec<ProviderRow>, DriverError>>;

    /// The values the driver's Settings rows take where the app stored none, each in the shape a
    /// stored value takes; the daemon's start applies each through [`Self::apply_row_value`],
    /// a stored value in its place. Empty for a driver whose rows follow the provider's own values.
    fn row_defaults(&self) -> ProviderRowValues;

    /// Applies a value the daemon checked against the row's declaration and stored: a setting
    /// reaches sessions started later, and a per-place switch that runs something starts or stops
    /// it in that place.
    fn apply_row_value(
        &self,
        params: ApplyRowValueParams,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// The session options the driver declares for its installed build, each drawn where its
    /// placement says; the composer and `agent.config.update` check a value against them.
    fn session_options(&self) -> BoxFuture<'_, Result<Vec<ProviderSessionOption>, DriverError>>;

    /// Whether a provider process serves the session now, the driver brings one back itself, or
    /// none runs until the daemon opens or resumes it: a read of state the driver holds, never a
    /// request, which the daemon reads under the session's transition lock.
    fn session_process_state(&self, session_id: &SessionId) -> SessionProcessState;

    /// Applies the live session's compaction setting from its next turn. Fails on refusal.
    fn update_auto_compact(
        &self,
        session_id: SessionId,
        setting: Option<CompactionSetting>,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Moves the session between Build and Plan from its next turn.
    fn update_session_mode(
        &self,
        params: UpdateSessionModeParams,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Answers, before any run is made, a command whose provider command would change more than
    /// this session, applying it to the session alone; a driver with no such command answers
    /// `NotAnswered` for every text.
    fn answer_session_command(
        &self,
        params: AnswerSessionCommandParams,
    ) -> BoxFuture<'_, Result<SessionCommandAnswer, DriverError>>;

    /// Asks a side question on a throwaway copy of the conversation; resolves to the copy's answer
    /// once it is answered, or `None` once a close or the daemon's stop let the copy go first. Is
    /// refused `session.sideQuestion.refused` when the model refuses it, and fails as the
    /// question's turn fails.
    fn ask_side_question(
        &self,
        params: AskSideQuestionParams,
    ) -> BoxFuture<'_, Result<Option<FreeFormText<{ usize::MAX }>>, DriverError>>;

    /// Takes the session's summary for a hand-over brief on a throwaway copy of its conversation,
    /// the session's own conversation left as it was and starting no turn; the copy's one turn is
    /// metered on the session's binding. Answers the provider's own summary, or where it cannot be
    /// read the copy's answer to the fixed template, saying which; fails as the copy's turn fails.
    fn export_handover_brief(
        &self,
        params: ExportHandoverBriefParams,
    ) -> BoxFuture<'_, Result<DriverHandoverBriefResult, DriverError>>;

    /// Follows the session's command list (gated on `providerCommands`): `listener` gets the
    /// current list and each change until the returned subscription drops, the first list of a
    /// session with no live process from a read at rest once it answers.
    fn subscribe_provider_commands(
        &self,
        params: SubscribeProviderCommandsParams,
        listener: ProviderCommandsListener,
    ) -> ProviderCommandsSubscription;

    /// Stops every provider process this driver started; under `Restart` a service that outlives
    /// the daemon is only disconnected. The daemon calls it once while it stops; a service the
    /// person runs themselves is never stopped. Every wait inside ends by `deadline`, the one
    /// instant the whole stop shares.
    fn shutdown(&self, intent: DaemonStopIntent, deadline: Instant) -> BoxFuture<'_, ()>;

    /// The inbox addresses the daemon holds for every session, where this provider's sessions
    /// must answer them; `None` for a provider whose sessions answer no inbox.
    fn session_inbox_addresser(&self) -> Option<Arc<dyn SessionInboxAddresser>>;

    /// Delivers another session's message, a wait's wake-up or a reminder into the delivery's
    /// target, the way the provider takes one: answers `Sent` once it is with the provider or held
    /// by the daemon for the receiver's next chance, and `Refused` with the provider's words where
    /// the receiver's reach refused it. What becomes of it afterwards reaches the session message
    /// readings, keyed by its id. Fails when the target is no session the driver can reach, for a
    /// kind its provider is never sent, and as the provider's requests fail.
    fn deliver_session_message(
        &self,
        delivery: SessionMessageDelivery,
    ) -> BoxFuture<'_, Result<SessionMessageSent, DriverError>>;

    /// The words the wait tool answers with in `wording`'s case, worded by how the provider waits
    /// on another session; `None` for a case the provider's wait never meets, such as a held call's
    /// end on a provider that answers the call at once.
    fn compose_session_wait_text(&self, wording: SessionWaitWording) -> Option<String>;

    /// The provider's own acts on one account's home, one object built with the driver, which
    /// the account plane runs every provider's account acts through.
    fn account_legs(&self) -> Arc<dyn ProviderAccountLegs>;

    /// Drops what the driver keeps in memory for `provider_account_id`'s account, which has been
    /// removed; an account it keeps nothing for is left as it is.
    fn forget_account(&self, provider_account_id: &ProviderAccountId);

    /// Deletes what the provider keeps for its own diagnosis in account home `home` from before
    /// `cutoff`, beyond the descriptor's folders, which the expiry deletes itself, and answers the
    /// rows it deleted; blocking. Does nothing unless the provider keeps more; fails when that
    /// store cannot be read or written.
    #[expect(
        unused_variables,
        reason = "the default expires nothing; the generated mock reads both"
    )]
    fn expire_account_home_diagnostics(
        &self,
        home: &Path,
        cutoff: SystemTime,
    ) -> Result<u64, Box<dyn Error + Send + Sync>> {
        Ok(0)
    }

    /// The logs in the daemon's `logs/` folder that the provider's services running now write,
    /// which the diagnostic-log expiry never deletes; blocking. Empty for a provider that runs no
    /// service writing one. Fails when a log of a service that may run cannot be named.
    fn running_service_log_files(&self) -> io::Result<Vec<PathBuf>> {
        Ok(Vec::new())
    }

    /// The sessions a person typed in a terminal that run inside the provider's shared service;
    /// empty for a provider that keeps none, or while its switch is off. Fails when the service is
    /// on but the list cannot be read.
    fn list_terminal_sessions(
        &self,
    ) -> BoxFuture<'_, Result<Vec<TerminalProviderSession>, DriverError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Lists terminal sessions outside any shared service, excluding sessions the daemon hosts.
    /// Fails when the provider's record cannot be read.
    fn list_standalone_terminal_sessions(
        &self,
    ) -> BoxFuture<'_, Result<Vec<StandaloneTerminalSession>, DriverError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Signs in to an MCP server through the provider's own client, in a folder of the daemon's
    /// own deleted after, and answers the credentials the provider saved there. Fails with
    /// [`DriverError::NoPersonServerEntry`] for a binding with no entry of the person's at the
    /// request's server address, and when the flow fails or ends unfinished, or no saved sign-in
    /// reads back.
    fn sign_in_with_own_client(
        &self,
        request: ProviderSignInTakeoverRequest,
    ) -> BoxFuture<'_, Result<ProviderSignInTakeover, DriverError>>;

    /// Removes the folders of MCP sign-ins a stopped daemon left. Fails as a removal fails.
    fn remove_left_sign_in_folders(&self) -> BoxFuture<'_, Result<(), DriverError>>;

    /// The folders of the daemon's own where the provider's processes keep files no agent may read,
    /// such as a process's telemetry token, which every provider's sessions are denied; empty for
    /// a provider that keeps none.
    fn private_file_folders(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    /// Removes the settings files a stopped daemon's provider processes left. Fails as a removal
    /// fails.
    fn remove_left_settings_files(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        // A driver whose processes write no settings file leaves none.
        Box::pin(async { Ok(()) })
    }

    /// Resolves addresses as the provider does, in request order, keeping them only in memory.
    /// Fails for a connector, an unreadable entry or one without a remote server.
    fn read_mcp_server_addresses(
        &self,
        requests: Vec<McpServerAddressRead>,
    ) -> BoxFuture<'_, Vec<Result<McpServerAddressReading, DriverError>>>;

    /// Reads the owner secret, kept only in memory. Returns none for a secretless client
    /// and fails when a configured secret or its source cannot be read.
    fn read_mcp_owner_client_secret(
        &self,
        request: McpServerAddressRead,
    ) -> BoxFuture<'_, Result<Option<SecretString>, DriverError>>;

    /// Reads the address, any provider-specified redirect and, when requested, the owner client
    /// secret from the server's sign-in entry in one pass. Fails as the address or secret read
    /// does, including `NoPersonServerEntry`.
    fn read_mcp_sign_in_entry(
        &self,
        request: McpServerAddressRead,
        is_owner_client_secret_read: bool,
    ) -> BoxFuture<'_, Result<McpSignInEntryReading, DriverError>>;

    /// The run behind a call of the daemon's tools on `session_id`, read from the call's `_meta` as
    /// the provider sends it: the lead's running run, or the child run of the helper that made the
    /// call. `None` when the `_meta` names no run the session holds, which the tool server refuses.
    fn calling_run(
        &self,
        session_id: SessionId,
        call_meta: Map<String, Value>,
    ) -> BoxFuture<'_, Option<AgentToolCaller>>;
}
