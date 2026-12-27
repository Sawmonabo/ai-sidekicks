//! Provider operations over the driver’s process and session services.

use std::path::PathBuf;
use std::sync::Arc;

use futures::future::{BoxFuture, ready};
use futures::{FutureExt, TryFutureExt};
use serde_json::{Map, Value};
use sidekicks_contracts::machine::settings::ProviderRowValues;
use sidekicks_contracts::mcp::server::config::McpServerConfigInput;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpWritableBindingRef};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::declaration::ProviderSessionOption;
use sidekicks_contracts::provider::driver::capabilities::{ProviderMode, ProviderModel};
use sidekicks_contracts::provider::driver::commands::ProviderCommandBindingGroup;
use sidekicks_contracts::provider::driver::compaction::CompactionAnswer;
use sidekicks_contracts::run::queue::QueuedSkillPick;
use sidekicks_contracts::session::controls::methods::SessionCommandAnswer;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::{SessionHookListResponse, SessionMemoryReadResponse};
use sidekicks_contracts::wire::text::{FreeFormText, NonEmptyText};
use sidekicks_provider::cloud::ProviderCloudTasks;
use sidekicks_provider::command::channel::stop::StoppedCommandParties;
use sidekicks_provider::command::helper_background::HelperBackgroundParams;
use sidekicks_provider::command::running_set::takes_no_input;
use sidekicks_provider::driver::agent_tools::{AgentToolCaller, AgentToolRoute};
use sidekicks_provider::driver::attachments::PictureRefusal;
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
    SessionProcessState, StandaloneTerminalSession, StartRunParams,
};
use sidekicks_provider::driver::contract::plan_verdict::{AnswerPlanParams, PlanVerdictAnswer};
use sidekicks_provider::driver::contract::sign_in::{
    McpServerAddressRead, McpServerAddressReading, McpSignInEntryReading, McpSignInSelection,
    ProviderSignInTakeover, ProviderSignInTakeoverRequest,
};
use sidekicks_provider::driver::contract::{ProviderDriver, ServiceWake, SessionLaunch};
use sidekicks_provider::driver::daemon_stop::DaemonStopIntent;
use sidekicks_provider::driver::error_causes::ProviderAxisInvalid;
use sidekicks_provider::driver::idle_sleep::{IdleSleepHolds, SessionSleepState};
use sidekicks_provider::driver::mcp_server::project_servers::ProjectMcpServers;
use sidekicks_provider::driver::mcp_server::read::{
    McpLegRequest, McpLiveLeg, McpServersReadRequest, ProviderMcpServersReading,
};
use sidekicks_provider::driver::mcp_server::resources::{
    McpResourceReadSource, McpResourceSource, McpServerLaunch, McpServerReach,
};
use sidekicks_provider::driver::mcp_server::write::{
    McpServerEntry, McpServerObserved, McpServerWrite, McpServerWriteOutcome, McpServerWriteRefusal,
};
use sidekicks_provider::driver::message_handing::{
    HandMoment, MessageHanding, NextTurnHandMoment, PlanHandMoment,
};
use sidekicks_provider::driver::record_reading::{ReadRecordParams, RecordReading, WrittenItems};
use sidekicks_provider::driver::rewind::{
    RewindConversationParams, RewindConversationResult, RewindTargetAsk, RewindTargetPresence,
};
use sidekicks_provider::driver::run_control::{
    AnswerProviderChoiceParams, AnswerProviderChoiceResult, ApplyInterventionParams,
    ApplyInterventionResponse, DenialOverrideOutcome, FasterModelRetryOutcome,
    FasterModelRetryParams, FindTakenMessagesParams, HelperStopOutcome, HelperStopParams,
    InterruptRunRequest, OverrideDenialParams, PauseRunParams, PickedSkill, ResumeRunOutcome,
    ResumeRunParams, TakenMessages, WithdrawQueuedMessageParams, WithdrawQueuedMessageResult,
};
use sidekicks_provider::driver::session_control::{
    AnswerSessionCommandParams, AskSideQuestionParams, CloseSessionParams, CreateSessionParams,
    DriverGoalResult, DriverHandoverBriefResult, DriverResumeResult, EndKeptTurnsParams,
    ExportHandoverBriefParams, ForkSessionParams, ForkedSession, KeptTurnsEnding,
    MoveSessionToForkParams, MoveSessionToForkResult, NameSessionParams, ProviderBuildTarget,
    ProviderCommandsListener, ProviderSessionHandle, PurgeSessionParams, RefreshRulesParams,
    ResumeSessionParams, ResumedBinding, ResumedRequests, ResumedRunHalt, RevokeRuleParams,
    SessionGoalParams, SettleHeldToolCallsParams, StartingLevel, StartingLevelParams,
    SubscribeProviderCommandsParams, UpdatePermissionLevelParams, UpdateSessionModeParams,
};
use sidekicks_provider::driver::session_inspector::{
    AppliedAutoMemory, InspectedSession, UpdateAutoMemoryParams,
};
use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageSent, SessionWaitWording,
};
use sidekicks_provider::port::running_command_publisher::{
    RunningCommandStart, StopCommandParams, WriteCommandInputParams,
};
use sidekicks_provider::pricing::receiver::TelemetryExportReader;
use sidekicks_provider::pricing::rule::RequestPricer;

use crate::attachments::CLAUDE_PICTURE_REFUSAL;
use crate::inbox::deliver::deliver_claude_session_message;
use crate::inbox::held_wait::compose_claude_wait_text;
use crate::lifecycle::ClaudeDriver;
use crate::mcp::config::compose_claude_mcp_entry;
use crate::mcp::{read_claude_mcp_servers, reread_claude_live_mcp_statuses};
use crate::session::establishment::context::{CLAUDE_ADVISOR_ROW_ID, read_claude_row_choice};
use crate::session::ultracode::claude_session_options;
use crate::spawn::settings::private_file::{
    compose_claude_private_files_folder, remove_left_claude_private_files,
};

use crate::{DESCRIPTOR, pricing};

/// Claude Code reads priority messages at the next step and keeps `later` messages for the
/// next turn, ahead of any job that came due meanwhile.
const CLAUDE_MESSAGE_HANDING: MessageHanding = MessageHanding {
    hands_at: HandMoment::AtOnce,
    hands_plan_at: PlanHandMoment::AtTurnEnd,
    can_withdraw: true,
    kept_by_process: true,
    reads_priority_message: true,
    hands_next_turn_at: NextTurnHandMoment::DuringTurn,
};

/// What a retry on a faster model answers on Claude Code, which holds no turn for a safety check.
const NO_HELD_TURN_REASON: &str = "Claude Code holds no turn for a safety check.";

impl ProviderDriver for ClaudeDriver {
    fn generation_limits(
        &self,
        target: GenerationTarget,
    ) -> BoxFuture<'_, Result<GenerationLimits, DriverError>> {
        self.read_generation_limits(target).boxed()
    }

    fn generate_text(
        &self,
        request: GenerationRequest,
    ) -> BoxFuture<'_, Result<GenerationReply, DriverError>> {
        self.run_generation(request).boxed()
    }

    fn cloud_tasks(&self) -> Option<ProviderCloudTasks> {
        Some(ProviderCloudTasks::Sessions(self.sources.clone()))
    }

    fn request_pricer(&self) -> Option<Arc<dyn RequestPricer>> {
        Some(Arc::new(pricing::ClaudeRequestPricer))
    }

    fn project_mcp_servers(&self) -> Option<Arc<dyn ProjectMcpServers>> {
        Some(Arc::clone(&self.project_servers) as _)
    }

    fn telemetry_export_reader(&self) -> Option<Arc<dyn TelemetryExportReader>> {
        Some(Arc::clone(&self.exports) as _)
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
        async move { self.parts()?.establishment.create(params).await }.boxed()
    }

    fn resume_session(
        &self,
        params: ResumeSessionParams,
    ) -> BoxFuture<'_, Result<DriverResumeResult, DriverError>> {
        self.resume_session(params).boxed()
    }

    // Claude Code runs as the daemon's own child, so its turn ended with the daemon that ran it.
    fn end_kept_turns(
        &self,
        _params: EndKeptTurnsParams,
    ) -> BoxFuture<'_, Result<KeptTurnsEnding, DriverError>> {
        ready(Ok(KeptTurnsEnding::ended_now())).boxed()
    }

    fn settle_session(&self, session_id: SessionId) -> BoxFuture<'_, Result<(), DriverError>> {
        async move { self.parts()?.restarts.settle(session_id).await }.boxed()
    }

    fn start_run(&self, params: StartRunParams) -> BoxFuture<'_, Result<(), DriverError>> {
        self.start_run(params).boxed()
    }

    fn interrupt_run(&self, params: InterruptRunRequest) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            let parts = self.run_parts(params.run_id)?;
            parts.run_controls.interrupt_run(params.run_id).await
        }
        .boxed()
    }

    fn apply_intervention(
        &self,
        params: ApplyInterventionParams,
    ) -> BoxFuture<'_, Result<ApplyInterventionResponse, DriverError>> {
        async move {
            let parts = self.run_parts(params.target_run_id())?;
            parts.interventions.apply_intervention(params).await
        }
        .boxed()
    }

    fn fork_session(
        &self,
        params: ForkSessionParams,
    ) -> BoxFuture<'_, Result<ForkedSession, DriverError>> {
        async move { self.parts()?.establishment.fork_session(params).await }.boxed()
    }

    fn can_resume_agents_after_cut(&self) -> bool {
        false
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
        self.rewind_conversation(params).boxed()
    }

    fn read_rewind_target(
        &self,
        params: RewindConversationParams,
    ) -> BoxFuture<'_, Result<RewindTargetPresence, DriverError>> {
        self.read_rewind_target(params).boxed()
    }

    // A live refusal can follow a cut that was still being written during preflight.
    fn rewind_target_ask(&self) -> RewindTargetAsk {
        RewindTargetAsk::AfterRefusal
    }

    fn adopt_conversation_rewind(
        &self,
        params: RewindConversationParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.adopt_conversation_rewind(params).boxed()
    }

    fn respond_to_request(
        &self,
        params: RespondToRequestParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            let parts = self.run_parts(params.run_id)?;
            parts.run_controls.respond_to_request(params).await
        }
        .boxed()
    }

    fn answer_plan(
        &self,
        params: AnswerPlanParams,
    ) -> BoxFuture<'_, Result<PlanVerdictAnswer, DriverError>> {
        self.answer_plan(params).boxed()
    }

    fn override_denial(
        &self,
        params: OverrideDenialParams,
    ) -> BoxFuture<'_, Result<DenialOverrideOutcome, DriverError>> {
        async move {
            let parts = self.agents.approval_conversation(&params, self.parts()?)?;
            parts.run_controls.override_denial(&params).await?;
            Ok(DenialOverrideOutcome::Delivered)
        }
        .boxed()
    }

    fn pause_run(&self, params: PauseRunParams) -> BoxFuture<'_, Result<(), DriverError>> {
        ready(
            self.run_parts(params.run_id)
                .and_then(|parts| parts.run_controls.pause_run(&params)),
        )
        .boxed()
    }

    fn resume_run(
        &self,
        params: ResumeRunParams,
    ) -> BoxFuture<'_, Result<ResumeRunOutcome, DriverError>> {
        async move {
            let parts = self.run_parts(params.run_id)?;
            self.agents.check_resume(&params, &parts)?;
            parts.run_controls.resume_run(params).await
        }
        .boxed()
    }

    fn read_record_after(
        &self,
        params: ReadRecordParams,
    ) -> BoxFuture<'_, Result<RecordReading, DriverError>> {
        self.read_record_after(params).boxed()
    }

    fn halt_resumed_run(
        &self,
        halt: ResumedRunHalt,
    ) -> BoxFuture<'_, Result<ResumedRequests, DriverError>> {
        async move { self.parts()?.run_controls.halt_resumed_run(halt).await }.boxed()
    }

    fn release_resumed_deliveries(
        &self,
        _binding: ResumedBinding,
        _written_items: WrittenItems,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        // Claude Code does not replay the session file as live notifications.
        Box::pin(async { Ok(()) })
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
        async move {
            let parts = self.run_parts(params.run_id)?;
            parts.run_controls.withdraw_queued_message(&params).await
        }
        .boxed()
    }

    fn message_handing(&self) -> MessageHanding {
        CLAUDE_MESSAGE_HANDING
    }

    // Claude Code takes a pick as its text, so a resolve reads nothing from a process.
    fn skill_resolve_starts_process(&self) -> bool {
        false
    }

    fn picture_refusal(&self) -> Option<PictureRefusal> {
        Some(CLAUDE_PICTURE_REFUSAL)
    }

    fn session_advisor_pick(&self, app_values: &ProviderRowValues) -> Option<Option<String>> {
        read_claude_row_choice(app_values, CLAUDE_ADVISOR_ROW_ID)
    }

    fn check_session_start(
        &self,
        launch: SessionLaunch,
    ) -> BoxFuture<'_, Result<Option<ServiceWake>, DriverError>> {
        self.check_session_start(launch).boxed()
    }

    // Each Claude Code session runs a process of its own, so the account weighs nothing here.
    fn starts_process(&self, launch: SessionLaunch) -> BoxFuture<'_, bool> {
        ready(launch.is_fresh || self.starts_process(launch.session_id)).boxed()
    }

    // A pick opens the turn with the name and folder from `skill.list`.
    fn resolve_skill_picks(
        &self,
        _session_id: SessionId,
        _provider_account_id: ProviderAccountId,
        picks: Vec<QueuedSkillPick>,
    ) -> BoxFuture<'_, Result<Vec<PickedSkill>, DriverError>> {
        ready(Ok(picks.into_iter().map(picked_skill_of).collect())).boxed()
    }

    fn answer_provider_choice(
        &self,
        params: AnswerProviderChoiceParams,
    ) -> BoxFuture<'_, Result<AnswerProviderChoiceResult, DriverError>> {
        async move {
            let parts = self.run_parts(params.run_id)?;
            parts.run_controls.answer_provider_choice(&params).await
        }
        .boxed()
    }

    fn retry_turn_on_faster_model(
        &self,
        _params: FasterModelRetryParams,
    ) -> BoxFuture<'_, Result<FasterModelRetryOutcome, DriverError>> {
        ready(Ok(FasterModelRetryOutcome::Rejected {
            rejection_reason: NO_HELD_TURN_REASON.to_owned(),
        }))
        .boxed()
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
        self.revoke_rule(params).boxed()
    }

    fn refresh_rules(&self, params: RefreshRulesParams) -> BoxFuture<'_, Result<(), DriverError>> {
        self.refresh_rules(params).boxed()
    }

    fn restart_session(
        &self,
        params: ResumeSessionParams,
    ) -> BoxFuture<'_, Result<DriverResumeResult, DriverError>> {
        self.restart_session(params).boxed()
    }

    fn move_to_provider_build(&self, target: ProviderBuildTarget) {
        self.reconcile_build(&target);
    }

    fn purge_session(&self, params: PurgeSessionParams) -> BoxFuture<'_, Result<(), DriverError>> {
        self.purge_session(params).boxed()
    }

    fn run_session_goal(
        &self,
        params: SessionGoalParams,
    ) -> BoxFuture<'_, Result<DriverGoalResult, DriverError>> {
        self.send_goal(params).boxed()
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

    // Only a running process can check the model and effort together.
    fn check_lead_binding(&self, params: LeadBindingCheckParams) -> Result<(), DriverError> {
        ProviderAxisInvalid::check_options(
            params.agent_id,
            params.options.as_ref(),
            &claude_session_options(),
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
        async move {
            let managed_settings_folder = DESCRIPTOR.managed_settings_folder();
            read_claude_mcp_servers(self, managed_settings_folder.as_deref(), request).await
        }
        .boxed()
    }

    fn reread_live_mcp_statuses(&self) -> BoxFuture<'_, ()> {
        reread_claude_live_mcp_statuses(self).boxed()
    }

    fn mcp_secret_members(
        &self,
    ) -> sidekicks_provider::driver::mcp_server::write::McpSecretMembers {
        use crate::mcp::config::{ENV_MEMBER, HEADERS_MEMBER, URL_MEMBER};
        sidekicks_provider::driver::mcp_server::write::McpSecretMembers {
            env: ENV_MEMBER,
            inherited_env: None,
            headers: HEADERS_MEMBER,
            url: URL_MEMBER,
        }
    }

    fn reconnect_mcp_server(
        &self,
        leg: McpLegRequest,
        _observed: Option<McpLiveLeg>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.reconnect_server(leg.session, leg.registration, leg.binding)
            .boxed()
    }

    fn observe_mcp_server(
        &self,
        binding: McpServerBindingRef,
    ) -> BoxFuture<'_, Result<McpServerObserved, DriverError>> {
        async move { self.observe_mcp_server(&binding).await }.boxed()
    }

    fn compose_mcp_server(
        &self,
        _binding: &McpWritableBindingRef,
        config: &McpServerConfigInput,
        before: &McpServerObserved,
    ) -> Result<McpServerEntry, McpServerWriteRefusal> {
        compose_claude_mcp_entry(config, &before.entry)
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
        self.reach_session_server(session_id, server_name)
            .map_ok(|reach| match reach {
                Some(target) => McpResourceSource::Reach(Box::new(target)),
                None => McpResourceSource::SignedInByProvider,
            })
            .boxed()
    }

    fn read_mcp_resource(
        &self,
        session_id: SessionId,
        server_name: McpServerName,
        _uri: String,
    ) -> BoxFuture<'_, Result<McpResourceReadSource, DriverError>> {
        self.reach_session_server(session_id, server_name)
            .map_ok(|reach| match reach {
                Some(target) => McpResourceReadSource::Reach(Box::new(target)),
                None => McpResourceReadSource::SignedInByProvider,
            })
            .boxed()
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
        async move {
            self.command_parts(params.command.session_id, &params.command.binding_id)?
                .run_controls
                .stop_command(&params)
                .await
        }
        .boxed()
    }

    fn move_command_to_background(
        &self,
        params: RunningCommandStart,
    ) -> BoxFuture<'_, Result<bool, DriverError>> {
        async move {
            self.command_parts(params.session_id, &params.binding_id)?
                .run_controls
                .move_command_to_background(&params)
                .await
        }
        .boxed()
    }

    fn move_helper_to_background(
        &self,
        params: HelperBackgroundParams,
    ) -> BoxFuture<'_, Result<bool, DriverError>> {
        async move {
            let parts = self.run_parts(params.run_id)?;
            parts.run_controls.move_helper_to_background(&params).await
        }
        .boxed()
    }

    fn write_command_input(
        &self,
        params: WriteCommandInputParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        // Claude Code's commands take no input, so the person's input is refused.
        ready(Err(takes_no_input(&params.command.command_id).into())).boxed()
    }

    fn idle_sleep_holds(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<IdleSleepHolds, DriverError>> {
        ready(Ok(self.idle_sleep_holds(session_id))).boxed()
    }

    fn sleep_session(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<SessionSleepState, DriverError>> {
        self.sleep_session(session_id).boxed()
    }

    fn wake_session(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<SessionSleepState, DriverError>> {
        self.wake_session(session_id).boxed()
    }

    fn stop_helper_at_token_limit(
        &self,
        params: HelperStopParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        ready(
            self.run_parts(params.run_id)
                .and_then(|parts| parts.run_controls.stop_helper_at_token_limit(&params)),
        )
        .boxed()
    }

    fn stop_child_run(
        &self,
        params: HelperStopParams,
    ) -> BoxFuture<'_, Result<HelperStopOutcome, DriverError>> {
        async move { self.stop_child_run(&params).await }.boxed()
    }

    fn observed_binding_for(&self, session_id: &SessionId, model: &str) -> ObservedBinding {
        self.observed_binding_for(*session_id, model)
            .unwrap_or_default()
    }

    fn reported_level(&self, session_id: &SessionId) -> Option<ProviderReportedLevel> {
        self.reported_level(*session_id)
    }

    fn session_options(&self) -> BoxFuture<'_, Result<Vec<ProviderSessionOption>, DriverError>> {
        ready(Ok(claude_session_options())).boxed()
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
        self.subscribe_provider_commands(params, listener)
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
        async move {
            let parts = self.parts()?;
            let inboxes = &parts.establishment.task_services.inboxes;
            deliver_claude_session_message(inboxes, &parts.run_start, self, &delivery).await
        }
        .boxed()
    }

    fn compose_session_wait_text(&self, wording: SessionWaitWording) -> Option<String> {
        compose_claude_wait_text(wording)
    }

    fn account_legs(&self) -> Arc<dyn ProviderAccountLegs> {
        Arc::clone(&self.account_legs) as _
    }

    fn forget_account(
        &self,
        provider_account_id: &ProviderAccountId,
        owner: Option<sidekicks_contracts::provider::id::ProviderId>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.account_legs
            .release_account(provider_account_id, owner)
    }

    fn sign_in_with_own_client(
        &self,
        request: ProviderSignInTakeoverRequest,
    ) -> BoxFuture<'_, Result<ProviderSignInTakeover, DriverError>> {
        self.sign_in_with_own_client(request).boxed()
    }

    fn remove_left_sign_in_folders(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        self.remove_left_sign_in_folders().boxed()
    }

    fn private_file_folders(&self) -> Vec<PathBuf> {
        vec![compose_claude_private_files_folder(
            &self.sources.data_folder,
        )]
    }

    fn remove_left_settings_files(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        async {
            remove_left_claude_private_files(&self.sources.data_folder)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))
        }
        .boxed()
    }

    fn read_mcp_server_addresses(
        &self,
        requests: Vec<McpServerAddressRead>,
    ) -> BoxFuture<'_, Vec<Result<McpServerAddressReading, DriverError>>> {
        self.read_mcp_server_addresses(requests).boxed()
    }

    fn read_mcp_sign_in_entry(
        &self,
        request: McpServerAddressRead,
        selection: McpSignInSelection,
    ) -> BoxFuture<'_, Result<McpSignInEntryReading, DriverError>> {
        self.read_mcp_sign_in_entry(request, selection).boxed()
    }

    fn calling_run(
        &self,
        session_id: SessionId,
        route: AgentToolRoute,
        call_meta: Map<String, Value>,
    ) -> BoxFuture<'_, Option<AgentToolCaller>> {
        if route.listener.is_some() {
            return ready(None).boxed();
        }
        self.calling_run(session_id, route, call_meta).boxed()
    }

    fn when_terminal_sessions_change(&self) -> BoxFuture<'static, ()> {
        let mut guests = sidekicks_platforms::wsl::running_distributions(&self.sources.spawner);
        let mut installs = self.sources.ports.installation_changes.subscribe();
        Box::pin(async move {
            tokio::select! { _ = guests.changed() => {}, _ = installs.changed() => {} }
        })
    }

    fn list_standalone_terminal_sessions(
        &self,
    ) -> BoxFuture<'_, Result<Vec<StandaloneTerminalSession>, DriverError>> {
        self.list_standalone_terminal_sessions().boxed()
    }
}

/// A pick as Claude Code takes it: the name and folder `skill.list` gave, both checked non-empty.
fn picked_skill_of(pick: QueuedSkillPick) -> PickedSkill {
    let non_empty = |text: String| NonEmptyText::new(text).expect("a checked pick is never empty");
    PickedSkill {
        name: non_empty(pick.name.into_string()),
        path: non_empty(pick.folder_path.as_str().to_owned()),
    }
}
