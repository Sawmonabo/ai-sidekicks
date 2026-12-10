//! Codex's driver over the shared provider crate, run on the one shared Codex app-server every
//! session reaches by its socket, with the app-server protocol types the build script generates
//! from the vendored schema bundle. Only the daemon builds it, from its table of providers.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use futures::FutureExt;
use futures::future::{BoxFuture, ready};
use secrecy::SecretString;
use serde_json::{Map, Value};
use sidekicks_contracts::machine::settings::ProviderRowValues;
use sidekicks_contracts::mcp::server::config::McpServerConfigInput;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpWritableBindingRef};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::declaration::{
    ObservedProviderOptions, ProviderRow, ProviderSessionOption,
};
use sidekicks_contracts::provider::driver::capabilities::{ProviderMode, ProviderModel};
use sidekicks_contracts::provider::driver::commands::ProviderCommandBindingGroup;
use sidekicks_contracts::provider::driver::compaction::CompactionAnswer;
use sidekicks_contracts::provider::driver::output_speed::ProviderOutputSpeedState;
use sidekicks_contracts::run::queue::QueuedSkillPick;
use sidekicks_contracts::session::controls::methods::TerminalProviderSession;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::command::channel::stop::StoppedCommandParties;
use sidekicks_provider::command::helper_background::HelperBackgroundParams;
use sidekicks_provider::driver::agent_tools::AgentToolCaller;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::account::{HelperModeAccountLegs, ProviderAccountLegs};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::hook_command::HookCommandAnswering;
use sidekicks_provider::driver::contract::known_names::{KnownNamesParams, ProviderKnownNames};
use sidekicks_provider::driver::contract::params_and_results::{
    ApplyRowValueParams, CompactContextParams, GetCapabilitiesResult, LeadBindingCheckParams,
    ListModelsParams, ListModesParams, ListProviderCommandsParams, ProviderCommandsSubscription,
    ProviderReportedLevel, RespondToRequestParams, SessionProcessState, StartRunParams,
};
use sidekicks_provider::driver::contract::plan_verdict::{
    AnswerPlanParams, PlanVerdictAnswer, answer_plan_holding_no_request,
};
use sidekicks_provider::driver::contract::sign_in::{
    McpServerAddressRead, McpServerAddressReading, McpSignInEntryReading, ProviderSignInTakeover,
    ProviderSignInTakeoverRequest,
};
use sidekicks_provider::driver::daemon_stop::{DaemonStopIntent, RecordedServicesStopError};
use sidekicks_provider::driver::error_causes::ProviderAxisInvalid;
use sidekicks_provider::driver::idle_sleep::{IdleSleepHolds, SessionSleepState};
use sidekicks_provider::driver::mcp_server::read::{
    McpServersReadRequest, ProviderMcpServersReading,
};
use sidekicks_provider::driver::mcp_server::resources::{McpResourceReadSource, McpResourceSource};
use sidekicks_provider::driver::mcp_server::session_switch::SessionMcpServers;
use sidekicks_provider::driver::mcp_server::write::{
    McpServerEntry, McpServerObserved, McpServerWrite, McpServerWriteOutcome, McpServerWriteRefusal,
};
use sidekicks_provider::driver::message_handing::{HandMoment, MessageHanding, NextTurnHandMoment};
use sidekicks_provider::driver::rewind::{
    RewindConversationParams, RewindConversationResult, RewindTargetAsk, RewindTargetPresence,
};
use sidekicks_provider::driver::run_control::{
    AnswerProviderChoiceParams, AnswerProviderChoiceResult, ApplyInterventionParams,
    ApplyInterventionResponse, FasterModelRetryOutcome, FasterModelRetryParams,
    FindTakenMessagesParams, HelperStopOutcome, HelperStopParams, InterruptRunRequest,
    OverrideDenialParams, PauseRunParams, PickedSkill, ReattachHelpersParams, ResumeRunOutcome,
    ResumeRunParams, TakenMessages, WithdrawQueuedMessageParams, WithdrawQueuedMessageResult,
};
use sidekicks_provider::driver::session_control::{
    AnswerSessionCommandParams, AskSideQuestionParams, ClearSessionGoalParams, CloseSessionParams,
    CreateSessionParams, DriverGoalResult, DriverHandoverBriefResult, DriverResumeResult,
    EndKeptTurnsParams, ExportHandoverBriefParams, MoveSessionToForkParams,
    MoveSessionToForkResult, NameSessionParams, ProviderBuildChange, ProviderCommandsListener,
    ProviderSessionHandle, PurgeSessionParams, ResumeSessionParams, RevokeRuleParams,
    SessionCommandAnswer, SetSessionGoalParams, SettleHeldToolCallsParams, StartingLevel,
    StartingLevelParams, SubscribeProviderCommandsParams, UpdatePermissionLevelParams,
    UpdateSessionModeParams,
};
use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageSent, SessionWaitWording, compose_waiting_on_text,
};
use sidekicks_provider::driver::task_list::{TaskListChange, ToolCallRecord};
use sidekicks_provider::driver::{DriverServices, HelperModeServices};
use sidekicks_provider::port::running_command_publisher::{
    RunningCommandParams, StopCommandParams, WriteCommandInputParams, command_act_unsupported,
};
use sidekicks_provider::port::session_inbox_address::SessionInboxAddresser;
use sidekicks_provider::pricing::receiver::TelemetryExportReader;
use sidekicks_provider::pricing::rule::RequestPricer;
use tokio_util::sync::CancellationToken;

use crate::delivery::turn_readings::read_codex_task_list_change;
use crate::lifecycle::CodexDriver;
use crate::mcp::compose_codex_mcp_entry;
use crate::mcp::sign_in::{
    read_codex_owner_client_secret, read_codex_server_addresses, read_codex_sign_in_entry,
    sign_in_with_codex_client,
};
use crate::messages::compose_codex_end_your_turn_text;
use crate::permission_level::list_codex_modes;
use crate::service::supervisor::start::kept_records::stop::{KeptServicesStop, stop_kept_services};

mod account;
mod account_home_logs;
mod app_server_protocol;
mod attachments;
mod auth_status;
mod calibration;
mod capabilities;
mod capability_probe;
mod commands;
mod compaction;
mod config_read;
mod delivery;
mod descriptor;
mod event_normalizer;
mod exec_relay;
mod exec_turn;
mod goals;
mod hand_over;
mod hooks;
mod input_limit;
mod intervention;
mod lifecycle;
mod mcp;
mod messages;
mod model_windows;
mod native_program;
mod notification_routing;
mod output_speed;
mod permission_level;
mod pricing;
mod privacy;
mod rate_limits;
mod release_notes;
mod rules;
mod run;
mod self_update;
mod server_requests;
mod service;
mod session;
mod shells;
mod telemetry;
mod terminal_session;
mod thread;
mod token_usage;
mod tools;
mod transport;
mod turn_evidence;
mod usage_limit_signal;
mod version;
mod web_search;
mod written_names;

#[cfg(any(test, feature = "test-support"))]
pub use service::supervisor::test_service::{
    CodexServiceScript, CodexServiceStandIn, CodexServicesBeside, RESUMED_TURN_NAME,
    StandInConnection, serve_as_codex_service_stand_in, stand_in_codex_service,
    write_codex_service_script,
};

pub use self::calibration::store::CODEX_CALIBRATION_STATEMENT_CAPACITY;
pub use self::descriptor::DESCRIPTOR;

/// Codex takes a message the run queue hands a running turn as a steer between its steps, has no
/// verb that takes one back, keeps nothing past its run, marks no message as priority, and holds
/// no message for after the turn, so the queue keeps a next turn's message until the turn ends.
const CODEX_MESSAGE_HANDING: MessageHanding = MessageHanding {
    hands_at: HandMoment::AtToolBoundary,
    can_withdraw: false,
    kept_by_process: false,
    reads_priority_message: false,
    hands_next_turn_at: NextTurnHandMoment::AtTurnEnd,
};

/// The session options the Codex driver declares: none.
const CODEX_SESSION_OPTIONS: &[ProviderSessionOption] = &[];

/// Builds the Codex driver over the shared services; it stores handles and does no I/O.
pub fn build(services: &DriverServices) -> Arc<dyn ProviderDriver> {
    Arc::new(CodexDriver::new(services))
}

/// Ends, with no daemon running, every lasting Codex service a record under `data_folder` still
/// names, the terminal service's, each account home's and the switching home's, a draining one
/// too, and removes each record. Fails with every failure met, every other record still settled.
pub fn stop_recorded_services(
    data_folder: &Path,
) -> BoxFuture<'static, Result<(), RecordedServicesStopError>> {
    let data_folder = data_folder.to_owned();
    async move {
        // No daemon runs, so no live service holds a record.
        let failures = stop_kept_services(data_folder, KeptServicesStop::Erase, &[]).await;
        if failures.is_empty() {
            return Ok(());
        }
        Err(RecordedServicesStopError {
            failures: failures.into_iter().map(DriverError::from).collect(),
        })
    }
    .boxed()
}

/// Whether the data folder holds a lasting service record. Fails when it cannot be listed.
pub fn has_recorded_services(data_folder: &Path) -> io::Result<bool> {
    service::record::one_recorded_file_per_folder(data_folder).map(|files| !files.is_empty())
}

/// Builds Codex's helper-mode account legs over `services`; they hold handles and do no I/O.
pub fn helper_mode_account_legs(services: &HelperModeServices) -> Arc<dyn HelperModeAccountLegs> {
    Arc::new(account::helper_mode::CodexHelperModeLegs::new(services))
}

impl HookCommandAnswering for CodexDriver {
    fn answer_hook_command(
        &self,
        event: String,
        input: Map<String, Value>,
        token: CancellationToken,
    ) -> BoxFuture<'_, String> {
        async move {
            let services = self.registry.services();
            (self.hook_tools)
                .answer_command(&services, &event, input, &token)
                .await
        }
        .boxed()
    }
}

impl ProviderDriver for CodexDriver {
    fn create_session(
        &self,
        params: CreateSessionParams,
    ) -> BoxFuture<'_, Result<ProviderSessionHandle, DriverError>> {
        self.create_session(params).boxed()
    }

    fn resume_session(
        &self,
        params: ResumeSessionParams,
    ) -> BoxFuture<'_, Result<DriverResumeResult, DriverError>> {
        self.resume_session(params).boxed()
    }

    fn end_kept_turns(
        &self,
        params: EndKeptTurnsParams,
    ) -> BoxFuture<
        '_,
        Result<sidekicks_provider::driver::session_control::KeptTurnsEnding, DriverError>,
    > {
        self.end_kept_turns(params).map(Ok).boxed()
    }

    fn settle_session(&self, session_id: SessionId) -> BoxFuture<'_, Result<(), DriverError>> {
        self.settle_session(session_id).boxed()
    }

    fn start_run(&self, params: StartRunParams) -> BoxFuture<'_, Result<(), DriverError>> {
        async move { Ok(self.parts()?.run_start.start_run(params).await?) }.boxed()
    }

    fn interrupt_run(&self, params: InterruptRunRequest) -> BoxFuture<'_, Result<(), DriverError>> {
        self.interrupt_run(params).boxed()
    }

    fn apply_intervention(
        &self,
        params: ApplyInterventionParams,
    ) -> BoxFuture<'_, Result<ApplyInterventionResponse, DriverError>> {
        async move { self.parts()?.interventions.apply_intervention(params).await }.boxed()
    }

    fn move_session_to_fork(
        &self,
        params: MoveSessionToForkParams,
    ) -> BoxFuture<'_, Result<MoveSessionToForkResult, DriverError>> {
        self.move_session_to_fork(params).boxed()
    }

    fn rewind_conversation(
        &self,
        params: RewindConversationParams,
    ) -> BoxFuture<'_, Result<RewindConversationResult, DriverError>> {
        async move { Ok(self.parts()?.rewind.rewind(&params).await?) }.boxed()
    }

    // With its own record empty, the driver reads the conversation's turns. It answers `CutAway`
    // only from its own record of a cut Codex applied or of a refused cut that showed the cut
    // made, both sent with Codex's listing first brought up to its own record. Where Codex lists
    // turns and none listed since the message's send, or running at it, is the turn its record or
    // `params.target_turn_id` names or holds the message's id or `params.target_turn_opener_id`,
    // which a fork's copy keeps, the listing can lag that record, so it answers `UnconfirmedCut`
    // when it knows a turn of the message and `Held` when it knows none, as it does where Codex
    // lists no turn or, on a legacy thread, shows only each turn's first message. Asked before
    // its cut.
    fn read_rewind_target(
        &self,
        params: RewindConversationParams,
    ) -> BoxFuture<'_, Result<RewindTargetPresence, DriverError>> {
        async move { Ok(self.parts()?.rewind.read_target(&params).await?) }.boxed()
    }

    // The ask reads the driver's record and Codex's listing and cuts nothing, so a retried undo
    // learns before anything stops whether its cut was made or went past its point.
    fn rewind_target_ask(&self) -> RewindTargetAsk {
        RewindTargetAsk::BeforeCut
    }

    // The driver reads a message cut away only from its own record, which the cut Codex applied,
    // or the refused cut that showed it made, already brought to the cut, so nothing is left.
    fn adopt_conversation_rewind(
        &self,
        _params: RewindConversationParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async { Ok(()) }.boxed()
    }

    fn respond_to_request(
        &self,
        params: RespondToRequestParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.respond_to_request(params).boxed()
    }

    fn answer_plan(
        &self,
        params: AnswerPlanParams,
    ) -> BoxFuture<'_, Result<PlanVerdictAnswer, DriverError>> {
        // Codex holds no request for a plan.
        answer_plan_holding_no_request(self, params).boxed()
    }

    fn override_denial(
        &self,
        params: OverrideDenialParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move { Ok(self.parts()?.controls.override_denial(params).await?) }.boxed()
    }

    fn pause_run(&self, params: PauseRunParams) -> BoxFuture<'_, Result<(), DriverError>> {
        async move { Ok(self.parts()?.run_control.pause_run(params).await?) }.boxed()
    }

    fn resume_run(
        &self,
        params: ResumeRunParams,
    ) -> BoxFuture<'_, Result<ResumeRunOutcome, DriverError>> {
        async move { self.parts()?.run_control.resume_run(params).await }.boxed()
    }

    fn find_taken_messages(
        &self,
        params: FindTakenMessagesParams,
    ) -> BoxFuture<'_, Result<TakenMessages, DriverError>> {
        self.find_taken_messages(params).boxed()
    }

    // Codex has no verb that takes a steer back once it is sent.
    fn withdraw_queued_message(
        &self,
        _params: WithdrawQueuedMessageParams,
    ) -> BoxFuture<'_, Result<WithdrawQueuedMessageResult, DriverError>> {
        ready(Ok(WithdrawQueuedMessageResult::AlreadyDelivered {})).boxed()
    }

    fn message_handing(&self) -> MessageHanding {
        CODEX_MESSAGE_HANDING
    }

    fn starts_process(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, bool> {
        self.starts_process(session_id, provider_account_id).boxed()
    }

    fn resolve_skill_picks(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        picks: Vec<QueuedSkillPick>,
    ) -> BoxFuture<'_, Result<Vec<PickedSkill>, DriverError>> {
        self.resolve_skill_picks(session_id, provider_account_id, picks)
            .boxed()
    }

    // Codex holds no run on a refusal or a usage-credits choice.
    fn answer_provider_choice(
        &self,
        _params: AnswerProviderChoiceParams,
    ) -> BoxFuture<'_, Result<AnswerProviderChoiceResult, DriverError>> {
        ready(Ok(AnswerProviderChoiceResult::NotPending {})).boxed()
    }

    fn retry_turn_on_faster_model(
        &self,
        params: FasterModelRetryParams,
    ) -> BoxFuture<'_, Result<FasterModelRetryOutcome, DriverError>> {
        async move { Ok(self.parts()?.retries.retry(params).await?) }.boxed()
    }

    fn read_starting_level(
        &self,
        params: StartingLevelParams,
    ) -> BoxFuture<'_, Result<StartingLevel, DriverError>> {
        self.read_starting_level(params).boxed()
    }

    fn update_permission_level(
        &self,
        params: UpdatePermissionLevelParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.update_permission_level(params).boxed()
    }

    fn revoke_rule(&self, params: RevokeRuleParams) -> BoxFuture<'_, Result<(), DriverError>> {
        self.revoke_rule(params).boxed()
    }

    fn restart_session(
        &self,
        params: ResumeSessionParams,
    ) -> BoxFuture<'_, Result<DriverResumeResult, DriverError>> {
        self.restart_session(params).boxed()
    }

    fn move_to_provider_build(
        &self,
        change: ProviderBuildChange,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.move_to_provider_build(&change);
        ready(Ok(())).boxed()
    }

    fn purge_session(&self, params: PurgeSessionParams) -> BoxFuture<'_, Result<(), DriverError>> {
        self.purge_session(params).boxed()
    }

    fn set_session_goal(
        &self,
        params: SetSessionGoalParams,
    ) -> BoxFuture<'_, Result<DriverGoalResult, DriverError>> {
        async move { Ok(self.parts()?.goals.set(params).await?) }.boxed()
    }

    fn clear_session_goal(
        &self,
        params: ClearSessionGoalParams,
    ) -> BoxFuture<'_, Result<DriverGoalResult, DriverError>> {
        async move { Ok(self.parts()?.goals.clear(params).await?) }.boxed()
    }

    fn close_session(&self, params: CloseSessionParams) -> BoxFuture<'_, Result<(), DriverError>> {
        self.close_session(params).boxed()
    }

    fn settle_held_tool_calls(
        &self,
        _params: SettleHeldToolCallsParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        // Codex holds no call in the background; its long calls ride the daemon's route.
        async { Ok(()) }.boxed()
    }

    fn name_session(
        &self,
        params: NameSessionParams,
    ) -> BoxFuture<'_, Result<Option<String>, DriverError>> {
        self.name_session(params).boxed()
    }

    fn tell_session_name(
        &self,
        session_id: SessionId,
        name: String,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.tell_session_name(session_id, name).boxed()
    }

    fn list_models(
        &self,
        params: ListModelsParams,
    ) -> BoxFuture<'_, Result<Vec<ProviderModel>, DriverError>> {
        self.list_models(params).boxed()
    }

    // Codex takes any model id, and the effort levels sit in the catalog its service lists, so the
    // start checks the effort; Codex declares no session option, so any option is refused.
    fn check_lead_binding(&self, params: LeadBindingCheckParams) -> Result<(), DriverError> {
        ProviderAxisInvalid::check_options(
            params.agent_id,
            params.options.as_ref(),
            CODEX_SESSION_OPTIONS,
        )
        .map_err(DriverError::from)
    }

    fn list_modes(
        &self,
        _params: ListModesParams,
    ) -> BoxFuture<'_, Result<Vec<ProviderMode>, DriverError>> {
        ready(Ok(list_codex_modes())).boxed()
    }

    fn get_capabilities(&self) -> BoxFuture<'_, Result<GetCapabilitiesResult, DriverError>> {
        self.get_capabilities().boxed()
    }

    fn read_mcp_servers(
        &self,
        request: McpServersReadRequest,
    ) -> BoxFuture<'_, Result<ProviderMcpServersReading, DriverError>> {
        self.read_mcp_servers(request).boxed()
    }

    fn observe_mcp_server(
        &self,
        binding: McpServerBindingRef,
    ) -> BoxFuture<'_, Result<McpServerObserved, DriverError>> {
        async move {
            self.observe_mcp_server(&binding)
                .await
                .map_err(DriverError::from)
        }
        .boxed()
    }

    fn compose_mcp_server(
        &self,
        binding: &McpWritableBindingRef,
        config: &McpServerConfigInput,
        before: &McpServerObserved,
    ) -> Result<McpServerEntry, McpServerWriteRefusal> {
        compose_codex_mcp_entry(binding, config, &before.entry)
    }

    fn write_mcp_server(
        &self,
        write: McpServerWrite,
        before: McpServerObserved,
    ) -> BoxFuture<'_, McpServerWriteOutcome> {
        async move { self.write_mcp_server(&write, &before).await }.boxed()
    }

    fn list_mcp_resources(
        &self,
        session_id: SessionId,
        server_name: McpServerName,
    ) -> BoxFuture<'_, Result<McpResourceSource, DriverError>> {
        self.list_mcp_resources(session_id, server_name).boxed()
    }

    fn read_mcp_resource(
        &self,
        session_id: SessionId,
        server_name: McpServerName,
        uri: String,
    ) -> BoxFuture<'_, Result<McpResourceReadSource, DriverError>> {
        self.read_mcp_resource(session_id, server_name, uri).boxed()
    }

    fn compact_context(
        &self,
        params: CompactContextParams,
    ) -> BoxFuture<'_, Result<CompactionAnswer, DriverError>> {
        self.compact_context(params).boxed()
    }

    fn when_turn_changes(&self, session_id: SessionId) -> BoxFuture<'static, ()> {
        self.when_turn_changes(session_id)
    }

    fn list_provider_commands(
        &self,
        params: ListProviderCommandsParams,
    ) -> BoxFuture<'_, Result<ProviderCommandBindingGroup, DriverError>> {
        self.list_provider_commands(params).boxed()
    }

    fn list_known_names(
        &self,
        params: KnownNamesParams,
    ) -> BoxFuture<'_, Result<ProviderKnownNames, DriverError>> {
        self.list_known_names(params).boxed()
    }

    fn stop_command(
        &self,
        params: StopCommandParams,
    ) -> BoxFuture<'_, Result<StoppedCommandParties, DriverError>> {
        self.stop_command(params).boxed()
    }

    fn move_command_to_background(
        &self,
        params: RunningCommandParams,
    ) -> BoxFuture<'_, Result<bool, DriverError>> {
        std::future::ready(Err(command_act_unsupported(&params.command_id).into())).boxed()
    }

    fn move_helper_to_background(
        &self,
        params: HelperBackgroundParams,
    ) -> BoxFuture<'_, Result<bool, DriverError>> {
        async move {
            self.parts()?
                .run_control
                .move_helper_to_background(params)
                .await
        }
        .boxed()
    }

    fn write_command_input(
        &self,
        params: WriteCommandInputParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.write_command_input(params).boxed()
    }

    // A Codex session is never slept: its service is shared by every session on the account and
    // holds no process of the session's own, so a sleep would free nothing. It reports no hold and
    // answers every sleep and wake as awake.
    fn idle_sleep_holds(
        &self,
        _session_id: SessionId,
    ) -> BoxFuture<'_, Result<IdleSleepHolds, DriverError>> {
        ready(Ok(IdleSleepHolds::default())).boxed()
    }

    fn sleep_session(
        &self,
        _session_id: SessionId,
    ) -> BoxFuture<'_, Result<SessionSleepState, DriverError>> {
        ready(Ok(SessionSleepState::Awake)).boxed()
    }

    fn wake_session(
        &self,
        _session_id: SessionId,
    ) -> BoxFuture<'_, Result<SessionSleepState, DriverError>> {
        ready(Ok(SessionSleepState::Awake)).boxed()
    }

    fn task_list_change(&self, call: &ToolCallRecord<'_>) -> Option<TaskListChange> {
        read_codex_task_list_change(call)
    }

    fn stop_helper_at_token_limit(
        &self,
        params: HelperStopParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.stop_helper_at_token_limit(params).boxed()
    }

    fn stop_child_run(
        &self,
        params: HelperStopParams,
    ) -> BoxFuture<'_, Result<HelperStopOutcome, DriverError>> {
        async move { Ok(self.parts()?.run_control.stop_child_run(&params).await?) }.boxed()
    }

    fn reattach_helpers(
        &self,
        params: ReattachHelpersParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            let parts = self.parts()?;
            Ok(parts
                .run_control
                .reattach_helpers(&params, &parts.ports.usage)
                .await?)
        }
        .boxed()
    }

    fn observed_output_speed_for(
        &self,
        session_id: &SessionId,
    ) -> Option<ProviderOutputSpeedState> {
        self.views.declared_output_speed(*session_id)
    }

    // Codex reports a level only where it fell back from the profile the session's level asked for.
    fn reported_level(&self, session_id: &SessionId) -> Option<ProviderReportedLevel> {
        self.views.reported_level(*session_id)
    }

    fn read_rows(
        &self,
        app_values: ProviderRowValues,
    ) -> BoxFuture<'_, Result<Vec<ProviderRow>, DriverError>> {
        ready(Ok(self.read_rows(&app_values))).boxed()
    }

    fn row_defaults(&self) -> ProviderRowValues {
        CodexDriver::row_defaults()
    }

    fn apply_row_value(
        &self,
        params: ApplyRowValueParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.apply_row_value(params).boxed()
    }

    fn session_options(&self) -> BoxFuture<'_, Result<Vec<ProviderSessionOption>, DriverError>> {
        ready(Ok(CODEX_SESSION_OPTIONS.to_vec())).boxed()
    }

    // With no option declared, there is none to observe.
    fn observed_options_for(&self, _session_id: &SessionId) -> Option<ObservedProviderOptions> {
        None
    }

    fn session_process_state(&self, session_id: &SessionId) -> SessionProcessState {
        self.session_process_state(*session_id)
    }

    fn update_session_mode(
        &self,
        params: UpdateSessionModeParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.update_session_mode(params).boxed()
    }

    // No Codex command changes more than the session it is typed in.
    fn answer_session_command(
        &self,
        _params: AnswerSessionCommandParams,
    ) -> BoxFuture<'_, Result<SessionCommandAnswer, DriverError>> {
        ready(Ok(SessionCommandAnswer::NotAnswered {})).boxed()
    }

    fn ask_side_question(
        &self,
        params: AskSideQuestionParams,
    ) -> BoxFuture<'_, Result<Option<FreeFormText<{ usize::MAX }>>, DriverError>> {
        self.ask_side_question(params).boxed()
    }

    fn export_handover_brief(
        &self,
        params: ExportHandoverBriefParams,
    ) -> BoxFuture<'_, Result<DriverHandoverBriefResult, DriverError>> {
        self.export_handover_brief(params).boxed()
    }

    fn subscribe_provider_commands(
        &self,
        params: SubscribeProviderCommandsParams,
        listener: ProviderCommandsListener,
    ) -> ProviderCommandsSubscription {
        self.provider_commands
            .subscribe(params.session_id, params.provider_account_id, listener)
    }

    fn shutdown(
        &self,
        intent: DaemonStopIntent,
        deadline: tokio::time::Instant,
    ) -> BoxFuture<'_, ()> {
        self.shutdown(intent, deadline).boxed()
    }

    // A Codex session takes a message through the daemon's own steer and turn start, never
    // through an inbox of its own.
    fn session_inbox_addresser(&self) -> Option<Arc<dyn SessionInboxAddresser>> {
        None
    }

    fn deliver_session_message(
        &self,
        delivery: SessionMessageDelivery,
    ) -> BoxFuture<'_, Result<SessionMessageSent, DriverError>> {
        self.deliver_session_message(delivery).boxed()
    }

    // Codex answers a wait's call at once and wakes the caller with a message later, so it words
    // the line ending the caller's turn and the listing, never a held call's end.
    fn compose_session_wait_text(&self, wording: SessionWaitWording) -> Option<String> {
        match wording {
            SessionWaitWording::Called { name } => Some(compose_codex_end_your_turn_text(&name)),
            SessionWaitWording::Ended { .. } => None,
            SessionWaitWording::Pending { awaited, now } => {
                Some(compose_waiting_on_text(&awaited, now))
            }
        }
    }

    fn account_legs(&self) -> Arc<dyn ProviderAccountLegs> {
        Arc::clone(&self.account_legs) as _
    }

    // The account legs' count of dead renewals, the service on the account's home and the model
    // catalogs read on its sign-in are all the driver keeps by account; the service stops on the
    // driver's tracked tasks.
    fn forget_account(&self, provider_account_id: &ProviderAccountId) {
        let _stopping = self.account_legs.forget_account(provider_account_id);
        self.model_windows.forget_account(provider_account_id);
    }

    fn expire_account_home_diagnostics(
        &self,
        home: &Path,
        cutoff: SystemTime,
    ) -> Result<u64, Box<dyn Error + Send + Sync>> {
        self.log_expiry
            .expire(home, cutoff, || self.registry.is_home_quiet(home))
    }

    fn running_service_log_files(&self) -> io::Result<Vec<PathBuf>> {
        self.registry.running_service_log_files()
    }

    fn list_terminal_sessions(
        &self,
    ) -> BoxFuture<'_, Result<Vec<TerminalProviderSession>, DriverError>> {
        async move { Ok(self.registry.list_terminal_sessions().await?) }.boxed()
    }

    fn sign_in_with_own_client(
        &self,
        request: ProviderSignInTakeoverRequest,
    ) -> BoxFuture<'_, Result<ProviderSignInTakeover, DriverError>> {
        sign_in_with_codex_client(&self.registry, &self.project_rules.home_folder, request).boxed()
    }

    fn remove_left_sign_in_folders(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            sidekicks_std::file::remove_tree_awaited(&self.registry.mcp_sign_in_folder())
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))
        }
        .boxed()
    }

    fn private_file_folders(&self) -> Vec<PathBuf> {
        vec![self.registry.service_record_folder()]
    }

    fn request_pricer(&self) -> Option<Arc<dyn RequestPricer>> {
        Some(Arc::new(pricing::CodexRequestPricer))
    }

    fn telemetry_export_reader(&self) -> Option<Arc<dyn TelemetryExportReader>> {
        Some(Arc::clone(&self.exports) as _)
    }

    fn session_mcp_servers(&self) -> Option<Arc<dyn SessionMcpServers>> {
        Some(Arc::clone(&self.session_servers) as _)
    }

    fn read_mcp_server_addresses(
        &self,
        requests: Vec<McpServerAddressRead>,
    ) -> BoxFuture<'_, Vec<Result<McpServerAddressReading, DriverError>>> {
        read_codex_server_addresses(&self.registry, &self.project_rules.home_folder, requests)
            .boxed()
    }

    fn read_mcp_owner_client_secret(
        &self,
        request: McpServerAddressRead,
    ) -> BoxFuture<'_, Result<Option<SecretString>, DriverError>> {
        read_codex_owner_client_secret(&self.registry, &self.project_rules.home_folder, request)
            .boxed()
    }

    fn read_mcp_sign_in_entry(
        &self,
        request: McpServerAddressRead,
        is_owner_client_secret_read: bool,
    ) -> BoxFuture<'_, Result<McpSignInEntryReading, DriverError>> {
        read_codex_sign_in_entry(
            &self.registry,
            &self.project_rules.home_folder,
            request,
            is_owner_client_secret_read,
        )
        .boxed()
    }

    fn calling_run(
        &self,
        session_id: SessionId,
        call_meta: Map<String, Value>,
    ) -> BoxFuture<'_, Option<AgentToolCaller>> {
        ready(self.calling_run(session_id, call_meta)).boxed()
    }
}
