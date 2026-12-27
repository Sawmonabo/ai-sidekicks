//! Provider operations over the driver’s process and session services.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt;
use futures::future::{BoxFuture, ready};
use secrecy::SecretString;
use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::config::McpServerConfigInput;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpWritableBindingRef};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::declaration::ProviderSessionOption;
use sidekicks_contracts::provider::driver::capabilities::{ProviderMode, ProviderModel};
use sidekicks_contracts::provider::driver::commands::ProviderCommandBindingGroup;
use sidekicks_contracts::provider::driver::compaction::CompactionAnswer;
use sidekicks_contracts::run::queue::QueuedSkillPick;
use sidekicks_contracts::session::controls::methods::{
    SessionCommandAnswer, SessionUsageAnswerRequest,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::{SessionHookListResponse, SessionMemoryReadResponse};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::cloud::ProviderCloudTasks;
use sidekicks_provider::command::channel::stop::StoppedCommandParties;
use sidekicks_provider::command::helper_background::HelperBackgroundParams;
use sidekicks_provider::driver::agent_tools::{AgentToolCaller, AgentToolRoute};
use sidekicks_provider::driver::context_window::CompactionSetting;
use sidekicks_provider::driver::contract::account::ProviderAccountLegs;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::generation::{
    GenerationLimits, GenerationReply, GenerationRequest, GenerationTarget,
};
use sidekicks_provider::driver::contract::known_names::{KnownNamesParams, ProviderKnownNames};
use sidekicks_provider::driver::contract::params_and_results::{
    CompactContextParams, GetCapabilitiesResult, LeadBindingCheckParams, LeadReadParams,
    LeadReading, ListModelsParams, ListModesParams, ListProviderCommandsParams, ObservedBinding,
    ProviderCommandsSubscription, ProviderReportedLevel, RespondToRequestParams,
    SessionProcessState, SharedTerminalSession, StartRunParams,
};
use sidekicks_provider::driver::contract::plan_verdict::{
    AnswerPlanParams, PlanVerdictAnswer, answer_plan_holding_no_request,
};
use sidekicks_provider::driver::contract::sign_in::{
    McpNativeSignIn, McpServerAddressRead, McpServerAddressReading, McpSignInEntryReading,
    ProviderSignInTakeover, ProviderSignInTakeoverRequest,
};
use sidekicks_provider::driver::contract::{ProviderDriver, ServiceWake, SessionLaunch};
use sidekicks_provider::driver::daemon_stop::DaemonStopIntent;
use sidekicks_provider::driver::error_causes::ProviderAxisInvalid;
use sidekicks_provider::driver::idle_sleep::{IdleSleepHolds, SessionSleepState};
use sidekicks_provider::driver::mcp_server::read::{
    McpLegRequest, McpLiveLeg, McpServersReadRequest, ProviderMcpServersReading,
};
use sidekicks_provider::driver::mcp_server::resources::{
    McpResourceReadSource, McpResourceSource, McpServerLaunch, McpServerReach,
};
use sidekicks_provider::driver::mcp_server::session_switch::SessionMcpServers;
use sidekicks_provider::driver::mcp_server::write::{
    McpNativeToolSettings, McpSecretMembers, McpServerEntry, McpServerObserved, McpServerWrite,
    McpServerWriteOutcome, McpServerWriteRefusal,
};
use sidekicks_provider::driver::message_handing::MessageHanding;
use sidekicks_provider::driver::record_reading::{ReadRecordParams, RecordReading, WrittenItems};
use sidekicks_provider::driver::rewind::{
    RewindConversationParams, RewindConversationResult, RewindTargetAsk, RewindTargetPresence,
};
use sidekicks_provider::driver::run_control::{
    AnswerProviderChoiceParams, AnswerProviderChoiceResult, ApplyInterventionParams,
    ApplyInterventionResponse, DenialOverrideOutcome, FasterModelRetryOutcome,
    FasterModelRetryParams, FindTakenMessagesParams, HelperStopOutcome, HelperStopParams,
    InterruptRunRequest, OverrideDenialParams, PauseRunParams, PickedSkill, ReattachHelpersParams,
    ResumeRunOutcome, ResumeRunParams, TakenMessages, WithdrawQueuedMessageParams,
    WithdrawQueuedMessageResult,
};
use sidekicks_provider::driver::session_control::{
    AnswerSessionCommandParams, AskSideQuestionParams, CloseSessionParams, CreateSessionParams,
    DriverGoalResult, DriverHandoverBriefResult, DriverResumeResult, EndKeptTurnsParams,
    ExportHandoverBriefParams, ForkSessionParams, ForkedSession, KeptTurnsEnding,
    MoveSessionToForkParams, MoveSessionToForkResult, NameSessionParams, ProviderBuildChange,
    ProviderCommandsListener, ProviderSessionHandle, PurgeSessionParams, RefreshRulesParams,
    ResumeSessionParams, RevokeRuleParams, RuleFileChange, SessionGoalAction, SessionGoalParams,
    SettleHeldToolCallsParams, StartingLevel, StartingLevelParams, SubscribeProviderCommandsParams,
    UpdatePermissionLevelParams, UpdateSessionModeParams,
};
use sidekicks_provider::driver::session_inspector::{
    AppliedAutoMemory, InspectedSession, UpdateAutoMemoryParams,
};
use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageSent, SessionWaitWording, compose_waiting_on_text,
};
use sidekicks_provider::port::running_command_publisher::{
    RunningCommandStart, StopCommandParams, WriteCommandInputParams, command_act_unsupported,
};
use sidekicks_provider::port::session_inbox_address::SessionInboxProvider;
use sidekicks_provider::pricing::receiver::TelemetryExportReader;
use sidekicks_provider::pricing::rule::RequestPricer;
use sidekicks_provider::service_log::RunningServiceLog;

use crate::lifecycle::CodexDriver;
use crate::mcp::compose_codex_mcp_entry;
use crate::mcp::sign_in::{
    read_codex_owner_client_secret, read_codex_server_addresses, read_codex_sign_in_entry,
    sign_in_with_codex_client,
};
use crate::messages::compose_codex_end_your_turn_text;
use crate::pricing;

/// The session options the Codex driver declares: none.
const CODEX_SESSION_OPTIONS: &[ProviderSessionOption] = &[];

impl SessionInboxProvider for CodexDriver {}

impl ProviderDriver for CodexDriver {
    fn generation_limits(
        &self,
        target: GenerationTarget,
    ) -> BoxFuture<'_, Result<GenerationLimits, DriverError>> {
        async move {
            let window = target.model.context_window.ok_or_else(|| {
                DriverError::Internal("Codex did not report the selected context window.".into())
            })?;
            Ok(GenerationLimits {
                window,
                message_characters: Some(1_048_576),
            })
        }
        .boxed()
    }

    fn generate_text(
        &self,
        request: GenerationRequest,
    ) -> BoxFuture<'_, Result<GenerationReply, DriverError>> {
        self.run_generation(request).boxed()
    }

    fn cloud_tasks(&self) -> Option<ProviderCloudTasks> {
        Some(ProviderCloudTasks::Tasks(self.account_legs.clone()))
    }

    fn read_session_memory(
        &self,
        session: InspectedSession,
    ) -> BoxFuture<'_, Result<SessionMemoryReadResponse, DriverError>> {
        async move { self.read_session_memory(&session).await }.boxed()
    }

    fn list_session_hooks(
        &self,
        session: InspectedSession,
    ) -> BoxFuture<'_, Result<SessionHookListResponse, DriverError>> {
        async move { self.list_session_hooks(&session).await }.boxed()
    }

    fn update_auto_memory(
        &self,
        params: UpdateAutoMemoryParams,
    ) -> BoxFuture<'_, Result<AppliedAutoMemory<'_>, DriverError>> {
        async move { self.update_auto_memory(&params).await }.boxed()
    }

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
    ) -> BoxFuture<'_, Result<KeptTurnsEnding, DriverError>> {
        self.end_kept_turns(params).map(Ok).boxed()
    }

    fn settle_session(&self, session_id: SessionId) -> BoxFuture<'_, Result<(), DriverError>> {
        self.settle_session(session_id).boxed()
    }

    fn start_run(&self, params: StartRunParams) -> BoxFuture<'_, Result<(), DriverError>> {
        self.start_run(params).boxed()
    }

    fn interrupt_run(&self, params: InterruptRunRequest) -> BoxFuture<'_, Result<(), DriverError>> {
        self.interrupt_run(params).boxed()
    }

    fn apply_intervention(
        &self,
        params: ApplyInterventionParams,
    ) -> BoxFuture<'_, Result<ApplyInterventionResponse, DriverError>> {
        async move {
            let parts = self.run_parts(params.target_run_id())?;
            parts.run_control.apply_intervention(params).await
        }
        .boxed()
    }

    fn fork_session(
        &self,
        params: ForkSessionParams,
    ) -> BoxFuture<'_, Result<ForkedSession, DriverError>> {
        async move { Ok(self.parts()?.establishment.fork_session(params).await?) }.boxed()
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

    // A stale listing can omit a recent turn, so only a confirmed cut proves it gone.
    // Search by the recorded turn id or the message id that a fork preserves.
    fn read_rewind_target(
        &self,
        params: RewindConversationParams,
    ) -> BoxFuture<'_, Result<RewindTargetPresence, DriverError>> {
        async move { Ok(self.parts()?.rewind.read_target(&params).await?) }.boxed()
    }

    // The read-only check lets a retried undo detect a completed cut before stopping work.
    fn rewind_target_ask(&self) -> RewindTargetAsk {
        RewindTargetAsk::BeforeCut
    }

    // Codex already updated the record when it applied or confirmed the cut.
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
    ) -> BoxFuture<'_, Result<DenialOverrideOutcome, DriverError>> {
        async move {
            let parts = self.run_parts(params.run_id)?;
            if let Some(target) = parts.controls.override_denial(params).await?
                && let Err(error) = parts.peer_delivery.continue_after_approval(target).await
            {
                return Ok(DenialOverrideOutcome::ContinuationFailed(error.into()));
            }
            Ok(DenialOverrideOutcome::Delivered)
        }
        .boxed()
    }

    fn pause_run(&self, params: PauseRunParams) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            let parts = self.run_parts(params.run_id)?;
            parts.run_control.pause_run(params).await
        }
        .boxed()
    }

    fn resume_run(
        &self,
        params: ResumeRunParams,
    ) -> BoxFuture<'_, Result<ResumeRunOutcome, DriverError>> {
        async move {
            let parts = self.run_parts(params.run_id)?;
            parts.run_control.resume_run(params).await
        }
        .boxed()
    }

    fn read_record_after(
        &self,
        params: ReadRecordParams,
    ) -> BoxFuture<'_, Result<RecordReading, DriverError>> {
        self.read_record_after(params).boxed()
    }

    fn release_resumed_deliveries(
        &self,
        session_id: SessionId,
        written_items: WrittenItems,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.release_resumed_deliveries(session_id, written_items)
            .boxed()
    }

    fn find_taken_messages(
        &self,
        params: FindTakenMessagesParams,
    ) -> BoxFuture<'_, Result<TakenMessages, DriverError>> {
        self.find_taken_messages(params).boxed()
    }

    fn withdraw_queued_message(
        &self,
        params: WithdrawQueuedMessageParams,
    ) -> BoxFuture<'_, Result<WithdrawQueuedMessageResult, DriverError>> {
        ready(
            self.run_parts(params.run_id)
                .map(|parts| parts.run_control.withdraw_message(&params)),
        )
        .boxed()
    }

    fn message_handing(&self) -> MessageHanding {
        crate::run::steer::CODEX_MESSAGE_HANDING
    }

    fn check_session_start(
        &self,
        launch: SessionLaunch,
    ) -> BoxFuture<'_, Result<Option<ServiceWake>, DriverError>> {
        self.check_session_start(launch).boxed()
    }

    fn starts_process(&self, launch: SessionLaunch) -> BoxFuture<'_, bool> {
        self.starts_process(launch).boxed()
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
        async move { Ok(self.run_parts(params.run_id)?.retries.retry(params).await?) }.boxed()
    }

    fn read_lead(&self, params: LeadReadParams) -> BoxFuture<'_, Result<LeadReading, DriverError>> {
        self.read_lead(params).boxed()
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

    fn revoke_rule(&self, params: RevokeRuleParams) -> BoxFuture<'_, Result<bool, DriverError>> {
        // Codex keeps tool-server answers for the session only. Its project files keep commands.
        async move {
            if params.file_change == RuleFileChange::Revoke {
                self.revoke_rule(params).await?;
            }
            Ok(false)
        }
        .boxed()
    }

    fn refresh_rules(&self, _params: RefreshRulesParams) -> BoxFuture<'_, Result<(), DriverError>> {
        // A running Codex thread has no execpolicy reload. Its next permission request
        // and pre-tool hook read the daemon's records. New threads load the file.
        ready(Ok(())).boxed()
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

    fn run_session_goal(
        &self,
        params: SessionGoalParams,
    ) -> BoxFuture<'_, Result<DriverGoalResult, DriverError>> {
        async move {
            if let SessionGoalAction::PauseSelected {
                agent_id,
                selected,
                start,
            } = &params.action
            {
                return self
                    .pause_selected(params.target, *agent_id, selected, start.as_ref())
                    .await;
            }
            let parts = self
                .agents
                .goal_conversation(params.target, self.parts()?)?;
            Ok(parts.goals.run(params).await?)
        }
        .boxed()
    }

    fn close_session(&self, params: CloseSessionParams) -> BoxFuture<'_, Result<(), DriverError>> {
        self.close_session(params).boxed()
    }

    fn settle_held_tool_calls(
        &self,
        params: SettleHeldToolCallsParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.settle_held_tool_calls(params).boxed()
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
        is_automatic: bool,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.tell_session_name(session_id, name, is_automatic)
            .boxed()
    }

    fn list_models(
        &self,
        params: ListModelsParams,
    ) -> BoxFuture<'_, Result<Vec<ProviderModel>, DriverError>> {
        self.list_models(params).boxed()
    }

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
        params: ListModesParams,
    ) -> BoxFuture<'_, Result<Vec<ProviderMode>, DriverError>> {
        self.list_modes(params).boxed()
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

    fn mcp_live_leg(&self, leg: McpLegRequest) -> Option<McpLiveLeg> {
        self.read_server_leg(leg)
    }

    fn reconnect_mcp_server(
        &self,
        leg: McpLegRequest,
        observed: Option<McpLiveLeg>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.reconnect_server(leg, observed).boxed()
    }

    fn native_mcp_sign_in(
        self: Arc<Self>,
        binding: &McpServerBindingRef,
    ) -> Option<Arc<dyn McpNativeSignIn>> {
        (!matches!(binding, McpServerBindingRef::Connector { .. })).then_some(self)
    }

    fn native_mcp_tool_settings(&self) -> Option<&'static dyn McpNativeToolSettings> {
        Some(&crate::mcp::config::tools::CodexToolSettings)
    }

    fn mcp_secret_members(&self) -> McpSecretMembers {
        crate::mcp::config::server_entry::SECRET_MEMBERS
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
        _binding: &McpWritableBindingRef,
        config: &McpServerConfigInput,
        before: &McpServerObserved,
    ) -> Result<McpServerEntry, McpServerWriteRefusal> {
        compose_codex_mcp_entry(config, &before.entry)
    }

    fn write_mcp_server(
        &self,
        write: McpServerWrite,
        before: McpServerObserved,
    ) -> BoxFuture<'_, McpServerWriteOutcome> {
        async move { self.write_mcp_server(&write, &before).await }.boxed()
    }

    fn read_mcp_server_reach(
        &self,
        launch: McpServerLaunch,
    ) -> BoxFuture<'_, Result<McpServerReach, DriverError>> {
        self.reach_tool_server(launch).boxed()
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
        params: RunningCommandStart,
    ) -> BoxFuture<'_, Result<bool, DriverError>> {
        std::future::ready(Err(command_act_unsupported(&params.command_id).into())).boxed()
    }

    fn move_helper_to_background(
        &self,
        params: HelperBackgroundParams,
    ) -> BoxFuture<'_, Result<bool, DriverError>> {
        async move {
            let parts = self.run_parts(params.run_id)?;
            parts.run_control.move_helper_to_background(params).await
        }
        .boxed()
    }

    fn write_command_input(
        &self,
        params: WriteCommandInputParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.write_command_input(params).boxed()
    }

    // Sleeping a session cannot free the service its account shares.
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
        async move {
            let parts = self.run_parts(params.run_id)?;
            Ok(parts.run_control.stop_child_run(&params).await?)
        }
        .boxed()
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

    fn observed_binding_for(&self, session_id: &SessionId, model: &str) -> ObservedBinding {
        self.sessions.views.observed_binding(*session_id, model)
    }

    // Codex reports a level only where it fell back from the profile the session's level asked for.
    fn reported_level(&self, session_id: &SessionId) -> Option<ProviderReportedLevel> {
        self.sessions.views.reported_level(*session_id)
    }

    fn session_options(&self) -> BoxFuture<'_, Result<Vec<ProviderSessionOption>, DriverError>> {
        ready(Ok(CODEX_SESSION_OPTIONS.to_vec())).boxed()
    }

    fn session_process_state(&self, session_id: &SessionId) -> SessionProcessState {
        self.session_process_state(*session_id)
    }

    fn update_auto_compact(
        &self,
        session_id: SessionId,
        setting: Option<CompactionSetting>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.update_auto_compact(session_id, setting).boxed()
    }

    fn update_session_mode(
        &self,
        params: UpdateSessionModeParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.update_session_mode(params).boxed()
    }

    fn answer_session_command(
        &self,
        params: AnswerSessionCommandParams,
    ) -> BoxFuture<'_, Result<SessionCommandAnswer, DriverError>> {
        self.answer_session_command(params).boxed()
    }

    fn answer_usage_notice(
        &self,
        request: SessionUsageAnswerRequest,
    ) -> Option<BoxFuture<'_, Result<bool, DriverError>>> {
        Some(self.settle_usage_notice(request).boxed())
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
        self.sessions.provider_commands.subscribe(
            params.session_id,
            params.provider_account_id,
            listener,
        )
    }

    fn shutdown(
        &self,
        intent: DaemonStopIntent,
        deadline: tokio::time::Instant,
    ) -> BoxFuture<'_, ()> {
        self.shutdown(intent, deadline).boxed()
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
            SessionWaitWording::Called { names } => Some(compose_codex_end_your_turn_text(&names)),
            SessionWaitWording::Ended { .. } => None,
            SessionWaitWording::Pending { awaited, now } => {
                Some(compose_waiting_on_text(&awaited, now))
            }
        }
    }

    fn account_legs(&self) -> Arc<dyn ProviderAccountLegs> {
        Arc::clone(&self.account_legs) as _
    }

    fn forget_account(
        &self,
        provider_account_id: &ProviderAccountId,
        owner: Option<sidekicks_contracts::provider::id::ProviderId>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.model_windows.forget_account(provider_account_id);
        self.account_legs
            .release_account(provider_account_id, owner)
    }

    fn running_service_log_files(&self) -> io::Result<Vec<RunningServiceLog>> {
        self.registry.running_service_log_files()
    }

    fn list_terminal_sessions(
        &self,
    ) -> BoxFuture<'_, Result<Vec<SharedTerminalSession>, DriverError>> {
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
        vec![crate::service::record::service_record_folder(
            self.registry.data_folder(),
        )]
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
        route: AgentToolRoute,
        call_meta: Map<String, Value>,
    ) -> BoxFuture<'_, Option<AgentToolCaller>> {
        ready(self.calling_run(session_id, route.listener, call_meta)).boxed()
    }
}
