//! A session's started process checked and adopted: its stream, goal file, routing, tool servers
//! and task wired up around the process the build starts, the process checked against what was
//! asked of it, and either installed as the session's live process or ended with its registry
//! undone.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};

use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::params_and_results::SpawnedVersionBindingCarriers;
use sidekicks_provider::driver::session_control::ResolvedModel;
use sidekicks_provider::port::tool_server_route::ToolServerConversation;
use sidekicks_provider::tool_call_arguments::ToolCallArgumentStore;
use tokio::sync::{SetOnce, watch};

use super::callback_binding::ClaudeCallbackBinding;
use super::checks::ClaudeStartSettings;
use super::context::record_claude_resolved_advisor;
use super::errors::ClaudeEstablishmentError;
use super::{ClaudeSessionEstablishment, ClaudeSessionStart};
use crate::delivery::file_tool_writes::ClaudeFileToolWrites;
use crate::delivery::mcp_tasks::restore::ClaudeKeptCallsSource;
use crate::delivery::stream::ClaudeSessionStream;
use crate::goals::file::{ClaudeGoalFile, ClaudeGoalFork, ClaudeProcessGoal};
use crate::inbox::distribution::ProcessSocket;
use crate::inbox::listener::ClaudeSessionInboxes;
use crate::session::arrivals::task::ClaudeSessionTask;
use crate::session::arrivals::{
    ClaudeArrivalReceiver, ClaudeSessionListener, claude_session_arrivals,
    drain_claude_session_arrivals,
};
use crate::session::ignored_settings::ClaudeSettingsWatch;
use crate::session::naming::ClaudeSessionTitles;
use crate::session::permission_mode::{ClaudePermissionModeRecord, follow_claude_reported_levels};
use crate::session::permissions::{hold_claude_permission_sends, read_claude_session_rules};
use crate::session::process::ClaudeTurnHolds;
use crate::session::state::{ClaudeLiveSettings, ClaudeSessionRoutingBand, LiveClaudeSession};
use crate::session::transport::control::ClaudePermissionMode;
use crate::spawn::arguments::ClaudeConversationStart;
use crate::spawn::launch::bring_up::{
    ClaudeBringUpRequest, ClaudeRunVisibility, ClaudeSessionSpawn, claude_spawn_permission_mode,
    open_claude_tool_servers,
};
use crate::spawn::launch::installed_build::ClaudeStartedSession;
use crate::spawn::settings::ClaudeSessionAdvisor;
use crate::spawn::settings::launch_held::ClaudeLaunchHeld;

impl ClaudeSessionEstablishment {
    pub(super) async fn install_brought_up<BeforeInstall>(
        &self,
        start: ClaudeSessionStart,
        before_install: BeforeInstall,
    ) -> Result<(SpawnedVersionBindingCarriers, Option<ResolvedModel>), ClaudeEstablishmentError>
    where
        BeforeInstall: AsyncFnOnce(&Arc<LiveClaudeSession>) -> Result<(), ClaudeEstablishmentError>,
    {
        let ClaudeSessionStart {
            claim,
            agent_id,
            provider_session_id,
            conversation,
            saved_title,
            mut legs,
            callback_tools,
            provider_account_id,
            session_mode,
            output_speed,
            establishment,
            spawn_binding,
            model_check,
            ultracode,
            step_bound,
            resumed_binding_id,
            restart_fence,
            requested_spawn,
            continued_turn,
            began_at,
        } = start;
        let session_id = legs.session_id;
        let sources = &self.sources;
        // A fork copies its predecessor's legs. Decide again here for every new process,
        // including a resume, without keeping any of the plan's words in the process state.
        let has_hand_off_plan = match (sources.agent.as_ref(), sources.ports.plans.port()) {
            (None, Some(plans)) => match plans
                .read_hand_off_plan(session_id, crate::DESCRIPTOR.provider_id())
                .await
            {
                Ok(plan) => plan.is_some(),
                Err(error) => {
                    callback_tools.roll_back();
                    return Err(ClaudeEstablishmentError::HandOffPlan(error));
                }
            },
            _ => false,
        };
        let session_rules =
            match read_claude_session_rules(&sources.ports.session_rules, session_id).await {
                Ok(rules) => rules,
                Err(error) => {
                    callback_tools.roll_back();
                    return Err(ClaudeEstablishmentError::SessionRules(error));
                }
            };
        // An interrupted turn can continue before initialize answers. Start Reviewed at
        // Ask until this process confirms auto mode for its account and model.
        let requested_mode = if session_mode == SessionMode::Plan {
            Some(ClaudePermissionMode::Plan)
        } else if legs
            .execution_posture
            .as_ref()
            .is_some_and(|posture| posture.permission_level() == PermissionLevel::Reviewed)
        {
            Some(ClaudePermissionMode::AcceptEdits)
        } else {
            None
        };
        let mut permission_mode = ClaudePermissionModeRecord::new(claude_spawn_permission_mode(
            requested_mode,
            legs.execution_posture.as_ref(),
        ));
        permission_mode
            .bind_login(&sources.ports.provider_accounts, &legs.payer.id)
            .await;
        let permission_mode = Arc::new(permission_mode);
        // Subscribed before any frame is read, so a report at start-up is followed once adopted.
        let level_reports = permission_mode.report_changes();
        let (arrivals, mut receiver) = claude_session_arrivals(session_id);
        receiver.restart_fence = restart_fence;
        let titles = ClaudeSessionTitles::for_start(&conversation, saved_title);
        let config_folder = legs.host_config_folder();
        let kept_calls =
            ClaudeKeptCallsSource::new(config_folder.clone(), provider_session_id.clone());
        // Followed from before the process starts, so every goal outcome it writes is read; a fork
        // passes over the records it copies from its predecessor.
        let fork = if let ClaudeConversationStart::Fork {
            resume_handle,
            resume_at_message_uuid,
            ..
        } = &conversation
        {
            Some(ClaudeGoalFork {
                resume_handle,
                resume_at_message_uuid,
            })
        } else {
            None
        };
        let settings = sources
            .read_settings_sources(
                legs.host_config_folder()
                    .expect("every Claude Code home names its config folder"),
                &legs.working_directory,
                legs.guest.as_deref(),
            )
            .await
            .map_err(ClaudeEstablishmentError::RepositoryUnreadable)?;
        let (goal_file, restored_goal) =
            ClaudeGoalFile::open(&provider_session_id, fork, &settings.sources()).await;
        // A process with no file yet restores none, and a fork keeps what its predecessor held,
        // unless the settings turn hooks off.
        if let Some(restored_goal) = restored_goal {
            self.task_services
                .goal_endings
                .seed(session_id, restored_goal.condition);
        }
        let goal = ClaudeProcessGoal {
            agent_id,
            file: Mutex::new(goal_file),
        };
        let stream = Arc::new(ClaudeSessionStream::new(
            &legs,
            provider_account_id.clone(),
            step_bound,
            goal,
            arrivals.clone(),
            Arc::clone(&self.routes),
            Arc::clone(&self.prompts),
            Arc::clone(&permission_mode),
            kept_calls,
            ToolCallArgumentStore::new(&sources.data_folder, session_id),
            ClaudeFileToolWrites::start(Arc::clone(&sources.ports.file_tool_writes)),
        ));
        if let Some(binding_id) = &resumed_binding_id {
            self.task_services
                .restarts
                .watch_account_move(&stream, binding_id);
        }
        // Reserve before any frame is read. Cancellation at any await before
        // installation drops exactly this reservation, even without an error return.
        let hold = if let Some(turn) = &continued_turn {
            match self.routes.hold_continue(session_id, &turn.run, None) {
                Ok(hold) => Some(hold),
                Err(_) => {
                    callback_tools.roll_back();
                    return Err(crate::run::start::claude_session_unavailable(
                        crate::session::errors::ClaudeSessionUnavailableReason::SessionTurnInFlight,
                        session_id,
                        Some(turn.run.run_id),
                    )
                    .into());
                }
            }
        } else {
            None
        };
        let (resume_environment, continuation) = continued_turn.map_or_default(|mut turn| {
            // The resumed process continues the turn itself, with no message to wait on.
            let mut before =
                stream.continue_turn(&turn.run, turn.turn_number, turn.provider_turn_id.take());
            stream.confirm_continued_turn(&mut before);
            (
                std::mem::take(&mut turn.environment),
                stream.expect_resume_prompt(turn),
            )
        });
        if let ClaudeConversationStart::Resume { resume_handle, .. } = &conversation {
            stream.expect_resumed_conversation(resume_handle.clone());
        }
        // The calls the resumed conversation held, rebuilt before its process can end one: its
        // kept files are the resumed conversation's, a fork's predecessor's for a fork.
        if let ClaudeConversationStart::Resume { resume_handle, .. }
        | ClaudeConversationStart::Fork { resume_handle, .. } = &conversation
            && let Err(error) = self
                .task_services
                .delivery
                .rebuild_held_calls(
                    &stream,
                    &sources.ports.held_tool_calls,
                    &ClaudeKeptCallsSource::new(config_folder, resume_handle.clone()),
                )
                .await
        {
            callback_tools.roll_back();
            return Err(ClaudeEstablishmentError::HeldToolCalls(error));
        }
        let mut band = ClaudeSessionRoutingBand::new();
        self.routing
            .bind_session_thread(&mut band, session_id, &provider_session_id, &establishment)
            .await;
        let commands = Arc::clone(&band.commands);
        let band = Arc::new(Mutex::new(band));
        let listener = Arc::new(ClaudeSessionListener::new(
            provider_session_id.clone(),
            Arc::clone(&band),
            Arc::clone(&self.routing),
            Arc::clone(&stream),
            arrivals,
        ));
        // Opened before the process starts, since its `initialize` names the servers.
        let tool_conversation = if sources.agent.is_some() {
            ToolServerConversation::mint()
        } else {
            ToolServerConversation::of_session(session_id)
        };
        let tool_servers = match open_claude_tool_servers(
            sources.ports.in_process_tool_servers.port(),
            &legs,
            tool_conversation,
            callback_tools.dispatcher(),
        ) {
            Ok(tool_servers) => tool_servers,
            Err(error) => {
                callback_tools.roll_back();
                return Err(ClaudeEstablishmentError::ToolServerSecret(error));
            }
        };
        if let ClaudeConversationStart::Resume { resume_handle, .. } = &conversation
            && let Err(error) = sources.check_writer(&legs, resume_handle, None).await
        {
            callback_tools.roll_back();
            return Err(ClaudeEstablishmentError::Writer(error));
        }
        let messaging_socket = self
            .task_services
            .inboxes
            .mint_process_socket(
                session_id,
                legs.guest
                    .as_ref()
                    .map(|guest| (&sources.spawner, &guest.place)),
            )
            .await;
        let is_new_conversation = matches!(&conversation, ClaudeConversationStart::New { .. });
        let is_fork = matches!(&conversation, ClaudeConversationStart::Fork { .. });
        let started = self
            .starts
            .start_session(ClaudeBringUpRequest {
                has_hand_off_plan,
                confirm_model_for: matches!(model_check, super::ClaudeModelCheck::Requested(_))
                    .then_some(agent_id),
                spawn: ClaudeSessionSpawn {
                    agent_pack: if crate::agent_list::bridge_listing(&legs).offered.len()
                        == sidekicks_provider::driver::native_helpers::BRIDGE_TOOLS.len()
                    {
                        &requested_spawn.agent_pack
                    } else {
                        &[]
                    },
                    legs: &legs,
                    session_rules: &session_rules,
                    step_bound: step_bound
                        .map(|bound| u32::try_from(bound.get()).unwrap_or(u32::MAX)),
                    in_process_servers: tool_servers.as_ref(),
                    path_rules: legs.path_rules(),
                    config_sources: Some(sources.as_ref()),
                },
                provider_session_id: provider_session_id.clone(),
                account: stream.account(),
                conversation,
                listener,
                turn_holds: Some(ClaudeTurnHolds {
                    resume_environment,
                    continuation,
                    routes: Arc::clone(&self.routes),
                    session_id,
                    exports: Arc::clone(&self.task_services.exports),
                }),
                permission_mode: requested_mode,
                messaging_socket: messaging_socket.as_deref(),
                visibility: ClaudeRunVisibility::Seen,
            })
            .await;
        let mut started = match started {
            Ok(started) => started,
            Err(error) => {
                callback_tools.roll_back();
                if let Some(socket) = &messaging_socket {
                    ClaudeSessionInboxes::remove_process_socket(session_id, socket).await;
                }
                return Err(error.into());
            }
        };
        // A failed fork leaves the predecessor running. Its registry entry and the holds
        // attached to that process must survive until installation accepts a replacement.
        let publish_process = || sources.processes.record(session_id, started.identity);
        if !is_fork {
            publish_process();
        }
        self.figures.for_build(
            legs.guest.as_deref(),
            Some(&started.spawned_version.cli_version),
        );
        let checked = self
            .check_started(
                &started,
                &mut legs,
                &permission_mode,
                output_speed.as_deref(),
                (model_check, ultracode),
            )
            .await;
        let ClaudeStartSettings {
            resolved_model,
            command_choices,
            applied_output_speed,
            ultracode_reading,
            compaction,
        } = match checked {
            Ok(applied) => applied,
            Err(error) => {
                self.end_unadopted(
                    &started,
                    session_id,
                    callback_tools,
                    messaging_socket.as_ref(),
                )
                .await;
                return Err(error);
            }
        };
        if let Err(error) = record_claude_resolved_advisor(
            sources.ports.session_advisors.port(),
            session_id,
            &legs.advisor,
            &started.settings_readback.resolved_advisor,
        )
        .await
        {
            self.end_unadopted(
                &started,
                session_id,
                callback_tools,
                messaging_socket.as_ref(),
            )
            .await;
            return Err(ClaudeEstablishmentError::AdvisorRecord(error));
        }
        commands.initialize(started.initialize.commands.take());
        let live = Arc::new(LiveClaudeSession {
            commands,
            interrupt_hooks: crate::hooks::interrupt::ClaudeInterruptHooks::new(Arc::clone(
                &sources.ports.agent_hooks,
            )),
            titles: tokio::sync::Mutex::new(titles),
            session_id,
            tool_conversation,
            agent_id,
            provider_session_id: provider_session_id.clone(),
            overlapped_terminal: Default::default(),
            channel: Arc::clone(&started.channel),
            document_environment: started.document_environment.clone(),
            spawn_binding,
            initialize: started.initialize.clone(),
            command_choices,
            account: stream.account(),
            is_new_conversation,
            compaction_changes: tokio::sync::Mutex::new(()),
            settings: Mutex::new(ClaudeLiveSettings {
                compaction,
                execution_posture: legs.execution_posture.clone(),
                session_mode,
                // An advisor no one picked is the one Claude Code resolved, which the session then
                // keeps, so a later change to the person's own setting never reaches it.
                advisor: match &legs.advisor {
                    ClaudeSessionAdvisor::Unpicked => {
                        started.settings_readback.resolved_advisor.clone()
                    }
                    picked @ (ClaudeSessionAdvisor::Off | ClaudeSessionAdvisor::Model(_)) => {
                        picked.clone()
                    }
                },
                output_style: legs.output_style.clone(),
                running_model: legs.model.clone(),
                attached_advisor: started.settings_readback.attached_advisor.clone(),
                applied_output_speed,
                ultracode_requested: ultracode,
                ultracode: ultracode_reading.or(started.settings_readback.ultracode),
                effort: legs.effort.clone(),
                applied_effort: started.settings_readback.applied_effort.clone(),
                pending_settings: None,
            }),
            permission_mode,
            process_identity: started.identity,
            callback_tool_binding: callback_tools.into_shared(),
            added_folder_reports: Arc::clone(&self.task_services.added_folder_reports),
            inspector_reads: Arc::clone(&self.inspector_reads),
            tool_servers,
            process_exit: OnceLock::new(),
            task_ended: SetOnce::new(),
            served_bindings: Mutex::default(),
            messaging_socket,
            mcp_server_readings: Mutex::new(
                crate::session::mcp_server_readings::ClaudeMcpServerReadings::new(
                    started.local_server_names.clone(),
                    started.settings_readback.mcp_restrictions.clone(),
                    Arc::clone(&self.account_servers.loads),
                ),
            ),
            is_self_started_turn_interrupted: AtomicBool::new(false),
            spawned_version: started.spawned_version.clone(),
            resumed_binding_id,
            requested_spawn,
            launch_held: ClaudeLaunchHeld::new(started.launch_held_rules.clone()),
            spawn_bound_legs: legs.without_interrupted_turn(),
        });
        if let Err(error) = before_install(&live).await {
            self.end_unadopted_live(&started, &live).await;
            return Err(error);
        }
        // Guest forks already bound their private channel before moving the conversation.
        let guest_channel = live
            .spawn_bound_legs
            .command_channel
            .as_ref()
            .filter(|_| live.spawn_bound_legs.guest.is_some());
        if !is_fork
            && let Some(channel) = guest_channel
            && let Some(key) = live.channel.guest_key()
            && let Err(error) = channel.follow_guest(key).await
        {
            self.end_unadopted_live(&started, &live).await;
            return Err(ClaudeEstablishmentError::CommandChannel(error));
        }
        // Taken before the session goes live and kept through the start's report, so a
        // permissions send made once it is live reports its newer reading after this one.
        let turn = hold_claude_permission_sends(session_id).await;
        let install = || claim.install(Arc::clone(&live), publish_process);
        let installed = if is_fork && let Some(channel) = guest_channel {
            sources
                .command_channels
                .install_guest_fork(channel, install)
        } else {
            install()
        };
        if let Err(live) = installed {
            self.end_unadopted_live(&started, &live).await;
            return Err(ClaudeEstablishmentError::Closed);
        }
        if let Some(mut hold) = hold {
            hold.installed();
        }
        self.task_services
            .idle_sleep
            .note_awake(session_id, &live.channel, began_at);
        self.inspector_reads
            .keep_spawn(&live, &self.sources, started.settings_readback.memory);
        self.task_services.ignored_settings.follow(
            ClaudeSettingsWatch::new(
                session_id,
                live.agent_id,
                Arc::clone(&live.channel),
                settings,
                started.executable,
            ),
            started.settings_readback.settings_report,
        );
        self.adopt(
            &live,
            stream,
            band,
            receiver,
            level_reports,
            has_hand_off_plan,
        );
        (live.added_folder_reports)
            .report(session_id, &started.settings_readback.added_folders)
            .await;
        drop(turn);
        self.account_servers
            .read_at_session_start(&live.admitted_provider_account_id());
        // Only this process can say which external servers passed its policy. Install the
        // signed-in routes before its first turn, with its inbound reader already running.
        live.read_mcp_status().await;
        Ok((started.spawned_version, resolved_model))
    }

    // Register the routing band before the process's task starts handling frames.
    fn adopt(
        &self,
        live: &Arc<LiveClaudeSession>,
        stream: Arc<ClaudeSessionStream>,
        band: Arc<Mutex<ClaudeSessionRoutingBand>>,
        receiver: ClaudeArrivalReceiver,
        level_reports: watch::Receiver<Option<ClaudePermissionMode>>,
        has_hand_off_plan: bool,
    ) {
        let session_id = live.session_id;
        // A native fork's bring-up left the channel on its predecessor's process until now.
        if let Some(channel) = &live.spawn_bound_legs.command_channel
            && let Some(pinned) = live.channel.pinned_process()
        {
            channel.follow(pinned);
        }
        self.streams.insert(Arc::clone(&stream));
        // A resume reuses its predecessor's conversation id, which a held record would match.
        self.handshakes.forget_handshake(session_id);
        self.task_services
            .interventions
            .register_routing_band(session_id, band);
        self.handshakes.hold_fast_mode(
            session_id,
            &live.provider_session_id,
            &live.initialize.fast_mode,
        );
        self.task_services.controls.send_live_list(session_id);
        let account = stream.account();
        let mut task = ClaudeSessionTask::new(
            Arc::clone(&self.task_services),
            Arc::clone(live),
            stream,
            has_hand_off_plan,
        );
        tokio::spawn(async move {
            drain_claude_session_arrivals(receiver, &mut task, account).await;
        });
        // No task tracker: the follow ends once the process's record drops at its close, as the
        // arrivals drain ends with its queue.
        tokio::spawn(follow_claude_reported_levels(
            Arc::downgrade(&live.permission_mode),
            level_reports,
            session_id,
            Arc::clone(&self.sources.ports.session_level_followers),
        ));
    }

    // Ends a started process that was not adopted, before its live session existed.
    async fn end_unadopted(
        &self,
        started: &ClaudeStartedSession,
        session_id: SessionId,
        callback_tools: ClaudeCallbackBinding,
        messaging_socket: Option<&ProcessSocket>,
    ) {
        started.channel.terminate().await;
        self.sources
            .processes
            .remove_exited(session_id, started.identity);
        callback_tools.roll_back();
        if let Some(socket) = messaging_socket {
            ClaudeSessionInboxes::remove_process_socket(session_id, socket).await;
        }
    }

    // Ends a started process whose live session was built and never installed.
    async fn end_unadopted_live(&self, started: &ClaudeStartedSession, live: &LiveClaudeSession) {
        started.channel.terminate().await;
        self.sources
            .processes
            .remove_exited(live.session_id, started.identity);
        if let Some(socket) = &live.messaging_socket {
            ClaudeSessionInboxes::remove_process_socket(live.session_id, socket).await;
        }
    }
}
