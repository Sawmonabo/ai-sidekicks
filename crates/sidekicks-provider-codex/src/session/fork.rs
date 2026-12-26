//! Forking a session's Codex conversation and moving the session onto the fork: the whole of it
//! onto a changed config, to just before a held turn for the faster-model retry, or after a
//! recorded boundary for a rewind. A fork is a new conversation carrying every setting the session
//! holds, started in the session's mode. The session's binding is pointed at the fork before the
//! conversation the session leaves is let go, so a daemon restart never resumes a conversation the
//! session moved off; that one is let go once no command of it runs.

use std::sync::Arc;

use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::callback_tools::host::CallbackToolHost;
use sidekicks_provider::compaction_wait::PendingCompactionRegistry;
use sidekicks_provider::driver::ports::SessionRelaunchListener;
use sidekicks_provider::driver::session_control::{
    MoveSessionToForkParams, MoveSessionToForkResult, PermissionCheck,
};
use sidekicks_provider::left_conversations::LeftConversation;
use sidekicks_provider::port::reviewer_denial::ReviewerDenialPort;
use sidekicks_provider::port::tool_server_route::{ToolServerOpening, ToolServerRoute};
use sidekicks_provider::runtime_binding::resume::ResumeFunctionLegs;
use sidekicks_provider::runtime_binding::store::{RuntimeBindingRebind, mint_runtime_binding_id};
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter;
use sidekicks_std::port_registration::PortRegistration;

use crate::app_server_protocol::THREAD_FORK_METHOD;
use crate::capabilities::read_codex_service_model_catalog;
use crate::compaction::forget_codex_compaction;
use crate::delivery::frames::CodexFrameDelivery;
use crate::delivery::frames::turns::codex_compaction_wait_key;
use crate::hooks::tools::CodexHookTools;
use crate::mcp::live_switch::report_codex_servers_switched_off;
use crate::notification_routing::CodexRoutedFrames;
use crate::output_speed::{
    compose_codex_service_tier, read_codex_declared_tier, resolve_codex_output_speed_level,
};
use crate::service::home::CodexConversationHome;
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::CodexService;
use crate::service::trust::ThreadHooks;
use crate::session::calls::CodexSessionTask;
use crate::session::context_reading::CodexSessionContextReadings;
use crate::session::controls::update_codex_session_mode;
use crate::session::conversation_release::CodexConversationRelease;
use crate::session::errors::{CodexError, classify_rewind_fork_failure};
use crate::session::establishment::adoption::registration::{Opening, Reservation};
use crate::session::establishment::mcp_read::{
    CodexCall, CodexServerRead, compose_codex_call_table, send_with_stale_name_resend,
};
use crate::session::history::read_codex_turns;
use crate::session::level_fallback::{CodexProfileFallback, read_codex_profile_fallback};
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::tool_servers::recovery::live_route;
use crate::thread::settings::tool_servers::{CodexDaemonToolServers, CodexToolHost};
use crate::thread::settings::{
    CodexServiceTierChange, CodexThreadSettings, compose_codex_thread_fork_params,
    set_codex_project_config,
};
use crate::thread::view::{assert_active_permission_profile, read_thread, read_thread_paths};
use crate::transport::connection::CodexAppServerConnection;
use crate::transport::diagnostics::CodexTransportDiagnostic;

pub(crate) mod config_change;

/// The port name a failed binding write is reported under.
const RUNTIME_BINDING_STORE_PORT: &str = "runtime binding store";

/// The fallbacks a rewind's fork takes instead of moving the session.
const REWIND_NOT_FORKED: &str = "rewind-not-forked";
const REWIND_TARGET_ALREADY_REGISTERED: &str = "rewind-target-thread-already-registered";
const REWIND_DEFERRED_TURN_IN_PROGRESS: &str = "rewind-deferred-turn-in-progress";
const REWIND_TARGET_NOT_A_RECORDED_BOUNDARY: &str = "rewind-target-not-a-recorded-boundary";

/// What a fork reads and acts through beside the session's own task.
pub(crate) struct CodexForkDependencies {
    /// The frame delivery, which the frames that waited for a fork go to.
    pub(crate) delivery: Arc<CodexFrameDelivery>,
    /// Where each conversation the session leaves is held until no command of it runs.
    pub(crate) release: Arc<CodexConversationRelease>,
    /// The runtime bindings, each pointed at the conversation its session moved onto.
    pub(crate) bindings: Arc<dyn RuntimeBindingWriter>,
    /// The services, whose one on the person's own Codex folder reads the entries of the
    /// session's servers a fork's own read does not load.
    pub(crate) services: Arc<CodexServiceRegistry>,
    /// The route to the daemon's tool servers, once its owner registered it.
    pub(crate) tool_server_route: Arc<PortRegistration<Arc<dyn ToolServerRoute>>>,
    /// The callback-tool host each fork installs its own registry on, beside the route.
    pub(crate) callback_tool_host: Arc<PortRegistration<Arc<CallbackToolHost>>>,
    /// Answers the calls each fork's hook rows make on its hooks entry.
    pub(crate) hook_tools: Arc<CodexHookTools>,
    /// The reviewer's denials, whose held presses on a binding the fork retires are released.
    pub(crate) reviewer_denials: Arc<PortRegistration<Arc<dyn ReviewerDenialPort>>>,
    /// The compaction waits, whose wait on a conversation the session leaves ends.
    pub(crate) pending_compactions: PendingCompactionRegistry,
    /// The session directory, which answers the legs of the binding a fork moves the session to.
    pub(crate) session_relaunched: Arc<PortRegistration<Arc<dyn SessionRelaunchListener>>>,
}

/// Where a fork keeps the conversation up to.
#[derive(Clone, Copy)]
pub(crate) enum CodexForkBoundary<'turn> {
    /// The whole conversation, including a checked destination on a permission move.
    Whole(Option<&'turn PermissionCheck>),
    /// Every turn before this one.
    BeforeTurn(&'turn str),
    /// Every turn up to this one.
    AfterTurn(&'turn str),
}

// A fork carries the same settings through the request, its checks and the binding move.
struct CodexForkReply {
    reply: Box<RawValue>,
    thread_id: String,
    settings: CodexThreadSettings,
    hooks: ThreadHooks,
}

impl CodexForkReply {
    fn install(
        self,
        record: &mut CodexSessionRecord,
        connection: &CodexAppServerConnection,
        fallback: Option<CodexProfileFallback>,
    ) -> CodexThreadSettings {
        // The move is committed. Keep the old subscription for running commands only.
        // A disconnect already retired all deliveries on the former socket.
        connection.withdraw_thread_requests(&record.thread_id);
        if let Some(hooks) = &self.settings.agent_hooks {
            hooks.bind_lead(&self.thread_id);
        }
        record.thread_id = self.thread_id;
        record.has_daemon_hook_rows = self.hooks.has_daemon;
        record.needs_hook_fork = false;
        let previous = record.install_thread_settings(self.settings);
        record.note_running_profile(fallback);
        record.declared_output_speed = read_codex_declared_tier(record.session_id, &self.reply);
        record.thread_paths = read_thread_paths(&self.reply);
        record.turn_id_by_client_message_id.clear();
        record.cut_client_message_ids.clear();
        previous
    }
}

/// A loaded conversation kept its old profile. A recovery turn can start on this checked fork
/// once its resume returns the new handle for the binding the session directory is opening.
pub(super) struct CodexRecoveryFork {
    forked: CodexForkReply,
    fallback: Option<CodexProfileFallback>,
    turn_ids: Vec<String>,
}

impl CodexRecoveryFork {
    /// Checks the settings already staged for this resume, leaving the old thread alone on error.
    pub(super) async fn prepare(
        record: &CodexSessionRecord,
        settings: &CodexThreadSettings,
        services: &CodexServiceRegistry,
        tool_servers: Option<&CodexDaemonToolServers>,
        service: &CodexService,
        connection: &CodexAppServerConnection,
        reservation: &mut Reservation,
    ) -> Result<Self, CodexError> {
        let _claim = service.begin_thread_claim();
        let forked = request_codex_fork(
            record,
            settings.clone(),
            services,
            tool_servers,
            service,
            connection,
            CodexForkBoundary::Whole(None),
        )
        .await?;
        if forked.thread_id == record.thread_id
            || service.session_of_thread(&forked.thread_id).is_some()
        {
            return Err(CodexError::Transport {
                detail: "The Codex fork did not start a new conversation.".to_owned(),
                cause: None,
            });
        }
        reservation.reserve_fork(forked.thread_id.clone())?;
        let (turn_ids, fallback) =
            read_codex_fork(record, service, connection, &forked, true).await?;
        Ok(Self {
            forked,
            fallback,
            turn_ids,
        })
    }

    /// The conversation id for the directory's relaunch write.
    pub(super) fn thread_id(&self) -> &str {
        &self.forked.thread_id
    }

    /// Moves onto the prepared fork and retains the original while its commands still run.
    pub(super) async fn install(
        self,
        record: &mut CodexSessionRecord,
        connection: &CodexAppServerConnection,
    ) -> String {
        let previous = record.thread_id.clone();
        let settings = self.forked.install(record, connection, self.fallback);
        record.service.move_agent_root(&previous, &record.thread_id);
        record.turn_boundaries = self.turn_ids;
        record.is_config_fork_owed = false;
        record
            .service
            .dependencies()
            .release
            .let_go(
                &record.service,
                previous.clone(),
                &record.inbound,
                record.provider_account_id.clone(),
                settings,
            )
            .await;
        previous
    }
}

/// Forks the session's conversation, whole or to just before `before_turn_id`, on the settings
/// its record holds now, and moves the session onto the fork under `binding_id`; the caller holds
/// the session's slot. A config change the record owed is carried by the fork. Answers the frames
/// that waited for the fork, delivered. Fails as the fork's request, its checks or the binding's
/// write fail, with `CodexError::Transport` for a reply that names no new conversation; the
/// session stays on its conversation and still owes what it owed.
pub(crate) async fn establish_codex_fork(
    task: &mut CodexSessionTask<'_>,
    dependencies: &CodexForkDependencies,
    before_turn_id: Option<&str>,
    binding_id: Option<RuntimeBindingId>,
) -> Result<CodexRoutedFrames, CodexError> {
    let was_config_fork_owed = task.record.is_config_fork_owed;
    task.record.is_config_fork_owed = false;
    let level = task.record.thread_settings.level;
    let forked =
        fork_onto_settings(task, dependencies, before_turn_id, binding_id, level, None).await;
    if forked.is_err() {
        task.record.is_config_fork_owed |= was_config_fork_owed;
    }
    forked
}

/// Forks the session's conversation after the turn at `params.position` and moves the session,
/// and the run's binding the params name, onto the fork; the caller holds the session's slot.
/// Degrades with nothing moved while a turn is live, for a position the session recorded no turn
/// at, and for a fork Codex did not start anew. Answers the frames that waited for the fork with
/// the result. Fails as the fork's request does, a build without the boundary member as
/// `CodexError::RewindBoundaryUnsupported`, and as its checks or the binding's write fail, the
/// session unchanged.
pub(crate) async fn move_codex_session_to_fork(
    task: &mut CodexSessionTask<'_>,
    dependencies: &CodexForkDependencies,
    params: &MoveSessionToForkParams,
) -> Result<(MoveSessionToForkResult, CodexRoutedFrames), CodexError> {
    let no_frames = CodexRoutedFrames::default;
    if !task.record.active_turns.is_empty() {
        return Ok((degraded(REWIND_DEFERRED_TURN_IN_PROGRESS), no_frames()));
    }
    // Position 0 must not become an absent boundary, which forks the whole conversation.
    let position = usize::try_from(params.position.get()).unwrap_or(usize::MAX);
    let Some(boundary_turn_id) = position
        .checked_sub(1)
        .and_then(|index| task.record.turn_boundaries.get(index))
        .cloned()
    else {
        return Ok((degraded(REWIND_TARGET_NOT_A_RECORDED_BOUNDARY), no_frames()));
    };
    let service = Arc::clone(&task.record.service);
    let connection = service.connection()?;
    let _claim = service.begin_thread_claim();
    let mut tool_servers = open_fork_tool_servers(task.record, dependencies).await?;
    let moved = async {
        let call = CodexCall::new(&service, &task.record.provider_account_id, &connection)?;
        let forked = request_codex_fork(
            task.record,
            task.record
                .fresh_thread_settings(&dependencies.services, call, None)
                .await?,
            &dependencies.services,
            tool_servers.as_ref(),
            &service,
            &connection,
            CodexForkBoundary::AfterTurn(&boundary_turn_id),
        )
        .await
        .map_err(classify_rewind_fork_failure)?;
        if forked.thread_id == task.record.thread_id {
            return Ok(Err(degraded(REWIND_NOT_FORKED)));
        }
        if task.routing.is_metered_thread(&forked.thread_id)
            || service.session_of_thread(&forked.thread_id).is_some()
        {
            return Ok(Err(degraded(REWIND_TARGET_ALREADY_REGISTERED)));
        }
        let (turn_ids, routed) = move_record_to_fork(
            task,
            dependencies,
            &connection,
            forked,
            Some(params.binding_id.clone()),
            &mut tool_servers,
        )
        .await?;
        Ok::<_, CodexError>(Ok((turn_ids, routed)))
    }
    .await;
    roll_back_unused_tool_servers(tool_servers);
    let (turn_ids, routed) = match moved? {
        Ok(moved) => moved,
        Err(degraded) => return Ok((degraded, no_frames())),
    };
    if turn_ids.len() != position {
        CodexTransportDiagnostic::ForkTurnLedgerUnconfirmed {
            expected_turn_count: position,
            confirmed_turn_count: turn_ids.len(),
        }
        .report();
    }
    // Codex's own account of the forked history wins over the session's count.
    if turn_ids.is_empty() {
        task.record.turn_boundaries.truncate(position);
    } else {
        task.record.turn_boundaries = turn_ids;
    }
    task.record.pending_context_cut = Some(task.record.turn_boundaries.len());
    Ok((
        MoveSessionToForkResult::Applied {
            session_position: params.position,
        },
        routed,
    ))
}

/// Points the binding of the session's first run at the conversation the session is on, keeping
/// on it what is known of the session's context reading and its conversation's home where either
/// is there, which every later binding of the session carries on, and recording with it each
/// conversation a fork left before the session had a binding, each row keeping the same data.
/// Fails as a binding's write does, those conversations still owed to the next write.
pub(crate) async fn bind_codex_first_run(
    record: &mut CodexSessionRecord,
    context_readings: &CodexSessionContextReadings,
    bindings: &dyn RuntimeBindingWriter,
    binding_id: &RuntimeBindingId,
) -> Result<(), CodexError> {
    context_readings
        .keep_on_first_binding(
            bindings,
            binding_id,
            CodexConversationHome::of_service(record.service.home()),
        )
        .await
        .map_err(|cause| CodexError::PortFailed {
            port: RUNTIME_BINDING_STORE_PORT,
            cause,
        })?;
    if record.left_thread_ids_awaiting_binding.is_empty() {
        return Ok(());
    }
    rebind(
        bindings,
        RuntimeBindingRebind {
            live_route: live_route(
                record,
                &record.thread_id,
                record.daemon_tool_servers.as_ref(),
            ),
            binding_id: binding_id.clone(),
            resume_handle: record.thread_id.clone(),
            left_conversations: compose_left_conversations(
                record,
                &context_readings.recovery_data(record),
                &record.left_thread_ids_awaiting_binding,
            ),
        },
    )
    .await?;
    record.left_thread_ids_awaiting_binding.clear();
    Ok(())
}

// Read the permissions once per fork, including a retry after a tool server changes.
async fn request_codex_fork(
    record: &CodexSessionRecord,
    mut next: CodexThreadSettings,
    services: &CodexServiceRegistry,
    tool_servers: Option<&CodexDaemonToolServers>,
    service: &CodexService,
    connection: &CodexAppServerConnection,
    boundary: CodexForkBoundary<'_>,
) -> Result<CodexForkReply, CodexError> {
    let call = CodexCall::new(service, &record.provider_account_id, connection)?;
    // A recovery fork keeps the staged resume's route even if it installed no saved hooks.
    // Decide once before any retry of a new spawn.
    let retained = tool_servers.is_some_and(CodexDaemonToolServers::has_installed_servers);
    if !retained {
        {
            let _payer = call.hold()?;
            crate::agent_list::refresh_native_agents(record, service, &mut next).await?;
            call.check()?;
        }
        crate::hooks::agents::prepare(
            &mut next,
            service,
            record.session_id,
            &record.provider_account_id,
            tool_servers,
        )
        .await?;
    }
    let settings = &next;
    let output_speed = resolve_codex_output_speed_level(
        || read_codex_service_model_catalog(connection),
        &settings.model,
        record.output_speed_request.clone(),
    )
    .await
    .map_err(CodexError::Driver)?;
    let service_tier =
        compose_codex_service_tier(output_speed.as_deref()).map(CodexServiceTierChange);
    let thread_id = record.thread_id.as_str();
    let (reply, hooks) = send_with_stale_name_resend(
        connection,
        &settings.working_directory,
        CodexServerRead::Session,
        move |mut loaded| {
            let service_tier = service_tier.clone();
            async move {
                let (table, hooks) = compose_codex_call_table(
                    services,
                    call,
                    settings,
                    tool_servers,
                    &mut loaded,
                    retained,
                )
                .await?;
                let mut fork = compose_codex_thread_fork_params(
                    settings,
                    table,
                    loaded.is_legacy_memories_key_set(),
                    thread_id.to_owned(),
                );
                fork.exclude_turns = Some(true);
                set_codex_project_config(
                    &mut fork.config,
                    &settings.working_directory,
                    true,
                    &loaded,
                    settings.level,
                )
                .await;
                hooks.apply(&mut fork.config);
                fork.service_tier = service_tier;
                match boundary {
                    CodexForkBoundary::Whole(check) => {
                        if let Some(check) = check {
                            check
                                .verify(&record.provider_account_id, &settings.model)
                                .await
                                .map_err(CodexError::Driver)?;
                        }
                    }
                    CodexForkBoundary::BeforeTurn(turn_id) => {
                        fork.before_turn_id = Some(turn_id.to_owned());
                    }
                    CodexForkBoundary::AfterTurn(turn_id) => {
                        fork.last_turn_id = Some(turn_id.to_owned());
                    }
                }
                let _payer = call.hold()?;
                connection
                    .request(THREAD_FORK_METHOD, &fork)
                    .await
                    .map(|reply| (reply, hooks))
            }
        },
    )
    .await?;
    let thread_id = read_thread(&reply, THREAD_FORK_METHOD)?.id;
    next.applied_effort = next.restored_effort(&reply);
    Ok(CodexForkReply {
        reply,
        thread_id,
        settings: next,
        hooks,
    })
}

async fn read_codex_fork(
    record: &CodexSessionRecord,
    service: &CodexService,
    connection: &CodexAppServerConnection,
    forked: &CodexForkReply,
    require_profile: bool,
) -> Result<(Vec<String>, Option<CodexProfileFallback>), CodexError> {
    let settings = &forked.settings;
    forked
        .hooks
        .confirm(connection, &forked.thread_id, &forked.reply)
        .await?;
    let call = CodexCall::new(service, &record.provider_account_id, connection)?;
    let _payer = call.hold()?;
    if require_profile {
        let asked = crate::permission_level::compose_codex_profile_name(
            settings.level,
            &settings.profile_folders,
        );
        assert_active_permission_profile(&forked.reply, &asked, THREAD_FORK_METHOD)?;
    }
    let profile_fallback = read_codex_profile_fallback(connection, &forked.reply, settings).await?;
    // A fork starts in the session's mode before the session moves onto it.
    update_codex_session_mode(
        connection,
        &forked.thread_id,
        record.session_mode,
        &settings.model,
        settings.mode_effort(None),
        profile_fallback
            .as_ref()
            .and_then(|fallback| fallback.level)
            .unwrap_or(settings.level),
    )
    .await?;
    let turns = read_codex_turns(connection, &forked.thread_id).await?;
    call.check()?;
    Ok((
        turns.into_iter().map(|listed| listed.id).collect(),
        profile_fallback,
    ))
}

/// Moves the session onto fresh settings. A failed fork keeps the current binding and level.
pub(super) async fn fork_onto_settings(
    task: &mut CodexSessionTask<'_>,
    dependencies: &CodexForkDependencies,
    before_turn_id: Option<&str>,
    binding_id: Option<RuntimeBindingId>,
    level: PermissionLevel,
    destination: Option<&PermissionCheck>,
) -> Result<CodexRoutedFrames, CodexError> {
    let service = Arc::clone(&task.record.service);
    let connection = service.connection()?;
    // Frames of the fork that arrive before it is registered are held for it.
    let _claim = service.begin_thread_claim();
    let boundary = before_turn_id.map_or(
        CodexForkBoundary::Whole(destination),
        CodexForkBoundary::BeforeTurn,
    );
    let mut tool_servers = open_fork_tool_servers(task.record, dependencies).await?;
    let moved = async {
        let call = CodexCall::new(&service, &task.record.provider_account_id, &connection)?;
        let mut settings = task
            .record
            .fresh_thread_settings(&dependencies.services, call, destination)
            .await?;
        settings.level = level;
        let forked = request_codex_fork(
            task.record,
            settings,
            &dependencies.services,
            tool_servers.as_ref(),
            &service,
            &connection,
            boundary,
        )
        .await?;
        if forked.thread_id == task.record.thread_id
            || task.routing.is_metered_thread(&forked.thread_id)
            || service.session_of_thread(&forked.thread_id).is_some()
        {
            return Err(CodexError::Transport {
                detail: "The Codex fork did not start a new conversation.".to_owned(),
                cause: None,
            });
        }
        let (turn_ids, routed) = move_record_to_fork(
            task,
            dependencies,
            &connection,
            forked,
            binding_id,
            &mut tool_servers,
        )
        .await?;
        task.record.turn_boundaries = turn_ids;
        if before_turn_id.is_some() {
            task.record.pending_context_cut = Some(task.record.turn_boundaries.len());
        }
        Ok::<_, CodexError>(routed)
    }
    .await;
    roll_back_unused_tool_servers(tool_servers);
    moved
}

// Moves the record onto its fork: the binding first, durable before anything lets go of the
// conversation the session leaves, then the record's own view of the fork, under
// `profile_fallback` where Codex fell back from the profile asked for, the routing band and
// the service bound to it, the left conversation's helpers released, and that conversation let go
// once no command of it runs. The message-to-turn map is dropped: the fork keeps the source's ids
// for the turns it copies and none past its point, and a retry sends its messages again on a new
// turn, so an undo rebuilds the map from the fork's history. A fork onto another binding ends the
// leg the record holds and takes legs of its own, opened before the binding's write under a
// binding minted for them, so they never share the pair of a leg that is still open. A failed
// opening or binding write lets the fork go, the record unchanged.
async fn move_record_to_fork(
    task: &mut CodexSessionTask<'_>,
    dependencies: &CodexForkDependencies,
    connection: &Arc<CodexAppServerConnection>,
    forked: CodexForkReply,
    binding_id: Option<RuntimeBindingId>,
    tool_servers: &mut Option<CodexDaemonToolServers>,
) -> Result<(Vec<String>, CodexRoutedFrames), CodexError> {
    let pre_fork_thread_id = task.record.thread_id.clone();
    let service = Arc::clone(&task.record.service);
    let reservation = Reservation::new(
        task.record,
        connection,
        &dependencies.hook_tools,
        Opening::Fork(&forked.thread_id),
    )?;
    let (turn_ids, profile_fallback) = read_codex_fork(
        task.record,
        &service,
        connection,
        &forked,
        task.record.leaves_full_access(forked.settings.level),
    )
    .await?;
    let is_rebound = binding_id != task.record.binding_id;
    let legs = if is_rebound && binding_id.is_some() {
        Some(open_fork_legs(task.record.session_id, dependencies).await?)
    } else {
        None
    };
    let _payer = service.hold_payer(&task.record.provider_account_id, connection)?;
    if let Some(servers) = tool_servers {
        servers.accept(false)?;
    }
    record_fork_in_binding(
        task.record,
        task.context_readings,
        tool_servers.as_ref(),
        dependencies,
        binding_id.as_ref(),
        &forked.thread_id,
    )
    .await?;
    let record = &mut *task.record;
    let retired = std::mem::replace(&mut record.binding_id, binding_id);
    // An `Allow once` held on the retired binding's blocks can be pressed again.
    if let (Some(retired), Some(denials)) = (retired, dependencies.reviewer_denials.port())
        && record.binding_id.as_ref() != Some(&retired)
    {
        denials.release_held_presses(&retired);
    }
    let forked_thread_id = forked.thread_id.clone();
    let previous_settings = forked.install(record, connection, profile_fallback);
    service.move_agent_root(&pre_fork_thread_id, &record.thread_id);
    reservation.commit();
    record.daemon_tool_servers = tool_servers.take();
    if is_rebound {
        record.end_mcp_server_status_leg();
        record.on_mcp_server_status = legs.and_then(|legs| legs.on_mcp_server_status);
        if let Some(proxy) = record.mcp_proxy() {
            proxy.set_status(record.on_mcp_server_status.clone());
            proxy.report_bindings();
        }
    } else {
        // The fork stays on the leg, and its conversation sends no startup for a server it
        // does not run.
        if let Some(proxy) = record.mcp_proxy() {
            proxy.report_bindings();
        }
        report_codex_servers_switched_off(record);
    }
    let routed = task
        .routing
        .move_session_thread(
            &dependencies.delivery,
            task.record,
            forked_thread_id.clone(),
            &pre_fork_thread_id,
        )
        .await;
    dependencies
        .pending_compactions
        .release_binding(&codex_compaction_wait_key(task.record, &pre_fork_thread_id));
    forget_codex_compaction(&mut task.record.delivery);
    // The helpers of the conversation the session leaves go with it, those whose commands still
    // run excepted; a side question's copy is no helper and stays.
    let routing = &*task.routing;
    dependencies
        .release
        .release_session_threads(&service, &task.record.inbound, |thread_id| {
            if !routing.is_helper_thread(thread_id) {
                return false;
            }
            connection.withdraw_thread_requests(thread_id);
            true
        })
        .await;
    // Its resting helpers go with it too, which a later message no longer reaches.
    let resting: Vec<String> = task
        .record
        .delivery
        .resting_helper_by_thread_id
        .keys()
        .cloned()
        .collect();
    for helper_thread_id in resting {
        task.routing.let_go_helper(
            task.record,
            &dependencies.delivery.dependencies.stopped_helpers,
            &helper_thread_id,
        );
    }
    dependencies
        .release
        .let_go(
            &service,
            pre_fork_thread_id,
            &task.record.inbound,
            task.record.provider_account_id.clone(),
            previous_settings,
        )
        .await;
    Ok((turn_ids, routed))
}

// The daemon's tool servers opened for a fork of the record's session, which replaces the
// conversation's entries once Codex is sent them.
async fn open_fork_tool_servers(
    record: &CodexSessionRecord,
    dependencies: &CodexForkDependencies,
) -> Result<Option<CodexDaemonToolServers>, CodexError> {
    CodexDaemonToolServers::open(
        CodexToolHost {
            route: &dependencies.tool_server_route,
            host: &dependencies.callback_tool_host,
            hooks: &dependencies.hook_tools,
        },
        &record.service,
        record.session_id,
        record.lead_agent_id,
        record.callback_tools(),
        ToolServerOpening::New,
    )
    .await
}

// Rolls back the tool servers a fork opened and the record did not take, so the session's own
// installation answers again.
fn roll_back_unused_tool_servers(tool_servers: Option<CodexDaemonToolServers>) {
    if let Some(tool_servers) = tool_servers {
        tool_servers.rollback();
    }
}

// The legs the session directory answers for a fork of `session_id` under a binding minted for
// them. Fails as the directory is not registered or cannot answer them.
async fn open_fork_legs(
    session_id: SessionId,
    dependencies: &CodexForkDependencies,
) -> Result<ResumeFunctionLegs, CodexError> {
    let session_relaunched = &dependencies.session_relaunched;
    let opened = match session_relaunched.require_port() {
        Ok(listener) => {
            listener
                .open_relaunch_legs(
                    session_id,
                    crate::DESCRIPTOR.provider_id(),
                    mint_runtime_binding_id(),
                )
                .await
        }
        Err(unregistered) => Err(unregistered.into()),
    };
    opened.map_err(|cause| CodexError::PortFailed {
        port: session_relaunched.port_name(),
        cause,
    })
}

// Points the binding at the fork, recording the conversation the session leaves in the same write,
// so a daemon restart never resumes it. Before the session's first run there is no binding, so
// the first run's binding records it. A failed write lets the fork go.
async fn record_fork_in_binding(
    record: &mut CodexSessionRecord,
    context: &CodexSessionContextReadings,
    tool_servers: Option<&CodexDaemonToolServers>,
    dependencies: &CodexForkDependencies,
    binding_id: Option<&RuntimeBindingId>,
    forked_thread_id: &str,
) -> Result<(), CodexError> {
    let pre_fork_thread_id = record.thread_id.as_str();
    let Some(binding_id) = binding_id else {
        record
            .left_thread_ids_awaiting_binding
            .push(pre_fork_thread_id.to_owned());
        return Ok(());
    };
    let mut left_thread_ids = record.left_thread_ids_awaiting_binding.clone();
    left_thread_ids.push(pre_fork_thread_id.to_owned());
    rebind(
        dependencies.bindings.as_ref(),
        RuntimeBindingRebind {
            live_route: live_route(record, forked_thread_id, tool_servers),
            binding_id: binding_id.clone(),
            resume_handle: forked_thread_id.to_owned(),
            left_conversations: compose_left_conversations(
                record,
                &context.recovery_data(record),
                &left_thread_ids,
            ),
        },
    )
    .await?;
    record.left_thread_ids_awaiting_binding.clear();
    Ok(())
}

async fn rebind(
    bindings: &dyn RuntimeBindingWriter,
    rebind: RuntimeBindingRebind,
) -> Result<(), CodexError> {
    bindings
        .rebind(rebind)
        .await
        .map_err(|cause| CodexError::PortFailed {
            port: RUNTIME_BINDING_STORE_PORT,
            cause,
        })
}

// The conversations a session left, on the account its record runs on, each keeping
// `runtime_metadata` as its recovery data.
fn compose_left_conversations(
    record: &CodexSessionRecord,
    runtime_metadata: &Map<String, Value>,
    thread_ids: &[String],
) -> Vec<LeftConversation> {
    thread_ids
        .iter()
        .map(|conversation_id| LeftConversation {
            session_id: record.session_id,
            provider_account_id: record.provider_account_id.clone(),
            conversation_id: conversation_id.clone(),
            runtime_metadata: runtime_metadata.clone(),
        })
        .collect()
}

fn degraded(fallback_action: &str) -> MoveSessionToForkResult {
    MoveSessionToForkResult::Degraded {
        fallback_action: Some(
            FreeFormText::new(fallback_action.to_owned())
                .expect("each fallback action is non-blank and within the cap"),
        ),
    }
}

#[cfg(test)]
mod tests;
