//! A new session's own copy of a conversation, or a rewind that moves the existing session
//! onto a fork and stops its predecessor once the fork is adopted.

use std::error::Error;
use std::io;
use std::sync::Arc;

use jiff::Timestamp;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::{DriverError, bound_provider_words};
use sidekicks_provider::driver::error_causes::ProviderFailureWords;
use sidekicks_provider::driver::session_control::{
    ForkSessionParams, MoveSessionToForkParams, MoveSessionToForkResult, ProviderSessionHandle,
};
use sidekicks_provider::left_conversations::LeftConversation;
use sidekicks_provider::runtime_binding::resume::ResumeFunctionLegs;
use sidekicks_provider::runtime_binding::store::{RuntimeBindingRebind, mint_runtime_binding_id};
use sidekicks_std::error_description::describe_error;
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

use super::callback_binding::ClaudeCallbackBinding;
use super::errors::ClaudeEstablishmentError;
use super::{ClaudeModelCheck, ClaudeSessionEstablishment, ClaudeSessionStart};
use crate::agent_sdk::call::AgentSdkRunError;
use crate::agent_sdk::fork::{ForkSource, PreparedFork};
use crate::lifecycle::internal;
use crate::run::routes::ClaudeBoundRun;
use crate::run::start::claude_session_unavailable;
use crate::session::conversation_file::cut_rows::{FILE_GONE, MESSAGE_MISSING};
use crate::session::conversation_file::forks::resolve_claude_message;
use crate::session::conversation_file::{
    find_claude_conversation_file, read_claude_conversation_outline,
};
use crate::session::conversation_home::read_claude_conversation_home;
use crate::session::errors::ClaudeSessionUnavailableReason;
use crate::session::naming::stored_claude_conversation;
use crate::session::state::{ClaudeUsageEstablishment, LiveClaudeSession};
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::spawn::arguments::ClaudeConversationStart;

impl ClaudeSessionEstablishment {
    /// Copies the source through the selected message without resuming or stopping it. A failed
    /// read or SDK refusal leaves no new conversation.
    pub(crate) async fn fork_session(
        &self,
        params: ForkSessionParams,
    ) -> Result<ProviderSessionHandle, DriverError> {
        let source = params.source;
        let home = read_claude_conversation_home(&source.runtime_metadata).map_err(internal)?;
        let stored = stored_claude_conversation(
            &self.sources,
            source.session_id,
            source.provider_account_id,
            source.resume_handle,
            home.as_deref(),
        )
        .await?;
        let folder = stored
            .host_config_folder()
            .ok_or_else(|| DriverError::Internal(FILE_GONE.into()))?;
        let handle = stored.provider_session_id;
        let environment = stored.spawn_environment;
        let file = find_claude_conversation_file(&folder, &handle)
            .await
            .map_err(internal)?
            .ok_or_else(|| DriverError::Internal(FILE_GONE.into()))?;
        let prompt = match (&params.target_turn_id, params.is_user_message) {
            (Some(turn), false) => turn.as_str(),
            _ => &params.target_message_id,
        };
        let missing = || DriverError::Internal(MESSAGE_MISSING.into());
        let entry = resolve_claude_message(&folder, &handle, prompt)
            .await
            .map_err(internal)?
            .ok_or_else(missing)?;
        let entry_id = if params.is_user_message {
            entry.uuid
        } else {
            let outline = read_claude_conversation_outline(
                &self.sources.spawner,
                &self.sources.agent_sdk,
                &environment,
                stored.guest.as_deref(),
                &handle,
            )
            .await
            .map_err(fork_failure)?
            .ok_or_else(|| DriverError::Internal(FILE_GONE.into()))?;
            outline
                .prompt_uuids
                .iter()
                .position(|prompt| prompt == &entry.uuid)
                .and_then(|index| outline.turn_end_uuids.get(index))
                .cloned()
                .ok_or_else(missing)?
        };
        let ready =
            PreparedFork::prepare(&self.sources.agent_sdk, &self.sources.spawner, stored.guest)
                .await?;
        let source_bytes = tokio::fs::metadata(&file).await.map_err(internal)?.len();
        let project_folder = file
            .parent()
            .expect("a conversation file has a project folder")
            .to_owned();
        let id = ready
            .run(
                &self.sources.spawner,
                &environment,
                ForkSource {
                    project: project_folder,
                    conversation: handle,
                    entry: entry_id,
                    title: params.name.unwrap_or_default(),
                    bytes: source_bytes,
                },
            )
            .await
            .map_err(fork_failure)?;
        Ok(ProviderSessionHandle {
            resolved_model: None,
            provider_session_id: id.clone(),
            resume_handle: id,
            spawned_version: params.source_version,
            runtime_metadata: source.runtime_metadata,
        })
    }

    /// Forks `predecessor`'s conversation at the turn `params` names and moves the session onto
    /// the fork, pointing its binding there; the predecessor runs on until the fork is adopted,
    /// then is stopped. A fork Claude Code refuses, or one that cannot be adopted, answers
    /// `Degraded` with the predecessor still the session's. Fails with `NoLiveSession` if the
    /// predecessor is no longer live or an internal error if the adoption task fails.
    pub(crate) async fn fork(
        self: &Arc<Self>,
        params: MoveSessionToForkParams,
        predecessor: Arc<LiveClaudeSession>,
    ) -> Result<MoveSessionToForkResult, DriverError> {
        let session_id = params.session_id;
        let claim = self.slots.claim_rewind(&predecessor).ok_or_else(|| {
            claude_session_unavailable(
                ClaudeSessionUnavailableReason::NoLiveSession,
                session_id,
                None,
            )
        })?;
        let (resume_at_message_uuid, dropped_turn_prompt_uuid) =
            match self.read_fork_point(&predecessor, params.position).await {
                Ok(point) => point,
                Err(reason) => return Ok(degraded("rewind-refused", &reason)),
            };
        // The session's bound and `Auto memory` switch as they stand at the fork's bring-up, as
        // every spawn reads them.
        let context = match self.sources.resolve_live_spawn_context(&predecessor).await {
            Ok(context) => context,
            Err(error) => return Ok(degraded("rewind-adoption-failed", &describe_error(&error))),
        };
        let settings = lock(&predecessor.settings).clone();
        // A fork uses the predecessor's current settings, including changes made after its start.
        let mut legs = ClaudeSpawnBoundLegs {
            project_id: context
                .project_id
                .filter(|_| predecessor.spawn_bound_legs.owns_project(&context)),
            project_notes: None,
            auto_compact_percent: settings.compaction.setting,
            execution_posture: settings.execution_posture.clone(),
            model: settings.running_model.clone(),
            effort: settings.effort,
            advisor: settings.advisor.clone(),
            language: context.dictation_language,
            output_style: settings.output_style.clone(),
            ..predecessor.spawn_bound_legs.clone()
        }
        .at_auto_memory(
            context.auto_memory,
            predecessor.spawn_bound_legs.path_rules(),
        );
        let forked_provider_session_id = mint_uuid_v7().to_string();
        let conversation = ClaudeConversationStart::Fork {
            resume_handle: predecessor.provider_session_id.clone(),
            forked_provider_session_id: forked_provider_session_id.clone(),
            resume_at_message_uuid,
            dropped_turn_prompt_uuid,
        };
        if let Err(error) = self.prepare_memory(&mut legs, &conversation).await {
            return Ok(degraded("rewind-adoption-failed", &describe_error(&error)));
        }
        if legs.command_channel.is_some()
            && let Some(guest) = legs.guest.as_deref()
        {
            legs.command_channel = match self
                .sources
                .command_channels
                .open_guest_fork(session_id, &self.sources.spawner, guest)
                .await
            {
                Ok(channel) => Some(channel),
                Err(error) => {
                    return Ok(degraded("rewind-adoption-failed", &describe_error(&error)));
                }
            };
        }
        // The fork reports its tool servers on a leg of its own, under a binding minted for it,
        // never on the predecessor's, which ends with the predecessor.
        let fork_legs = match self.open_fork_legs(session_id).await {
            Ok(fork_legs) => fork_legs,
            Err(error) => {
                return Ok(degraded(
                    "rewind-adoption-failed",
                    &describe_error(error.as_ref()),
                ));
            }
        };
        legs.on_mcp_server_status = fork_legs.on_mcp_server_status;
        let start = ClaudeSessionStart {
            claim,
            agent_id: predecessor.agent_id,
            provider_session_id: forked_provider_session_id,
            conversation,
            saved_title: None,
            legs,
            callback_tools: ClaudeCallbackBinding::Shared(Arc::clone(
                &predecessor.callback_tool_binding,
            )),
            provider_account_id: predecessor.admitted_provider_account_id(),
            session_mode: settings.session_mode,
            output_speed: settings.applied_output_speed.clone(),
            // Metered on from the predecessor's thread, the only one its usage was reported under.
            establishment: ClaudeUsageEstablishment::Resume {
                prior_emitted_thread_id: predecessor.provider_session_id.clone(),
            },
            spawn_binding: predecessor.spawn_binding.clone(),
            model_check: ClaudeModelCheck::Inherited(predecessor.command_choices.clone()),
            ultracode: settings.ultracode_requested,
            step_bound: context.step_bound,
            resumed_binding_id: None,
            restart_fence: None,
            requested_spawn: predecessor.requested_spawn.clone(),
            continued_turn: None,
            began_at: Timestamp::now(),
        };
        // Keep preparation with the caller. Once a candidate starts,
        // its owner must either end it or complete the move and stop the predecessor.
        let withdrawn = CancellationToken::new();
        let _withdraw = withdrawn.clone().drop_guard();
        tokio::spawn(Arc::clone(self).adopt_fork(params, predecessor, start, withdrawn))
            .await
            .map_err(internal)
    }

    // A dropped caller can withdraw the move up to the binding write. The writer still
    // commits a queued change even if its waiter disappears, so this task owns the rest.
    async fn adopt_fork(
        self: Arc<Self>,
        params: MoveSessionToForkParams,
        predecessor: Arc<LiveClaudeSession>,
        start: ClaudeSessionStart,
        withdrawn: CancellationToken,
    ) -> MoveSessionToForkResult {
        let session_id = params.session_id;
        let forked_provider_session_id = start.provider_session_id.clone();
        let rebind = |resume_handle: &str, left: Vec<LeftConversation>| RuntimeBindingRebind {
            live_route: Default::default(),
            binding_id: params.binding_id.clone(),
            resume_handle: resume_handle.to_owned(),
            left_conversations: left,
        };
        // The fork runs on the predecessor's environment, so both conversations share one home.
        let conversation_home = predecessor.spawn_bound_legs.conversation_home_record();
        let mut superseded_lead = None;
        let adopted = self
            .bring_up_and(start, async |live| {
                // Only the guest handoff needs a round trip. Finish it before moving history
                // or releasing any of the predecessor's routes, even for a missing launch pin.
                if live.spawn_bound_legs.guest.is_some()
                    && let Some(channel) = &live.spawn_bound_legs.command_channel
                {
                    let key = live.channel.guest_key().ok_or_else(|| {
                        ClaudeEstablishmentError::CommandChannel(io::ErrorKind::NotConnected.into())
                    })?;
                    tokio::select! {
                        () = withdrawn.cancelled() => Err(io::ErrorKind::Interrupted.into()),
                        bound = channel.bind_guest(key) => bound,
                    }
                    .map_err(ClaudeEstablishmentError::CommandChannel)?;
                }
                let change = rebind(
                    &forked_provider_session_id,
                    vec![LeftConversation {
                        session_id,
                        provider_account_id: predecessor.admitted_provider_account_id(),
                        conversation_id: predecessor.provider_session_id.clone(),
                        runtime_metadata: conversation_home.clone(),
                    }],
                );
                if withdrawn.is_cancelled() {
                    return Err(ClaudeEstablishmentError::Rebind(
                        io::Error::from(io::ErrorKind::Interrupted).into(),
                    ));
                }
                // Durable before the predecessor goes, so a restart of the daemon resumes the fork.
                self.rebind(change).await?;
                superseded_lead = self.release_superseded_turn(&predecessor).await;
                Ok(())
            })
            .await;
        match adopted {
            Ok(_) => {
                self.stop_superseded(&predecessor, superseded_lead).await;
                MoveSessionToForkResult::Applied {
                    session_position: params.position,
                }
            }
            // A close took the slot after the binding moved: it goes back to the conversation the
            // session keeps, so a later resume opens that one.
            Err(ClaudeEstablishmentError::Closed) => {
                let back = self
                    .rebind(rebind(
                        &predecessor.provider_session_id,
                        vec![LeftConversation {
                            session_id,
                            provider_account_id: predecessor.admitted_provider_account_id(),
                            conversation_id: forked_provider_session_id.clone(),
                            runtime_metadata: conversation_home,
                        }],
                    ))
                    .await;
                let reason = match back {
                    Ok(()) => ClaudeEstablishmentError::Closed.to_string(),
                    Err(error) => format!("{}; {error}", ClaudeEstablishmentError::Closed),
                };
                degraded("rewind-adoption-failed", &reason)
            }
            Err(error) => degraded("rewind-adoption-failed", &error.to_string()),
        }
    }

    // What the predecessor a fork replaces holds of the session's turn, let go once the fork's
    // binding moved and before the fork is installed, so nothing the fork takes from its install
    // on goes with it: a compaction the predecessor was in lands its row and the session reads as
    // no longer compacting, every hold on the turn, a command's included, goes with the helpers'
    // routes and the written messages, and a compaction the predecessor was asked for answers that
    // its binding is lost. Answers the run that led the turn, whose binding stays for a close that
    // takes the session meanwhile, until it ends failed once the fork is adopted.
    async fn release_superseded_turn(
        &self,
        predecessor: &Arc<LiveClaudeSession>,
    ) -> Option<ClaudeBoundRun> {
        let session_id = predecessor.session_id;
        // Marked first, so no turn the predecessor starts after the release takes the turn again.
        self.slots.mark_predecessor_released(predecessor);
        // Settled while its run still leads, and before the fork can report a compaction of its
        // own: the stream is the predecessor's until the fork's adoption puts in its own.
        if let Some(stream) = self.streams.get(session_id) {
            self.task_services
                .delivery
                .settle_compaction_at_exit(&stream)
                .await;
        }
        let lead = self.routes.lead_run_on(session_id);
        self.routes.retire_run_routes(session_id);
        self.routes.retire_child_routes(session_id);
        self.task_services
            .settlement
            .pending_compactions
            .release_binding(&session_id.to_string());
        lock(&self.prompts).forget_session(session_id);
        lead
    }

    // The predecessor once its fork is adopted: `lead`, the run whose turn it held, ends failed
    // and is forgotten, and it is stopped at once, so neither its running turn nor what it queued
    // writes into the conversation it leaves; the presses its bindings held are let go, a move
    // parked for the turn it held starts on the fork, as no turn's settlement follows that turn's
    // release, and the fork's context is read, since Claude Code answers that read with no turn
    // and the figure the session shows is the predecessor's until then.
    async fn stop_superseded(&self, predecessor: &LiveClaudeSession, lead: Option<ClaudeBoundRun>) {
        let session_id = predecessor.session_id;
        if let Some(lead) = lead {
            self.task_services
                .cuts
                .fail_superseded_run(predecessor, lead.run_id, lead.binding_id);
            self.routes.forget_run(lead.run_id);
        }
        // The process's task retains its guest watch through the exit's command settlement.
        predecessor.channel.terminate().await;
        predecessor.release_served_presses(&self.sources.ports.reviewer_denials);
        if let Some(fork) = self.slots.live_session(session_id) {
            self.task_services
                .restarts
                .start_moves_waiting_for_turn(&fork);
            self.task_services
                .context_readings
                .request_read(&fork, None);
        }
    }

    // The legs the session directory answers for a fork of `session_id` under a binding minted
    // for it. Fails as the directory is not registered or cannot answer them.
    async fn open_fork_legs(
        &self,
        session_id: SessionId,
    ) -> Result<ResumeFunctionLegs, Box<dyn Error + Send + Sync>> {
        let listener = self.sources.ports.session_relaunched.require_port()?;
        listener
            .open_relaunch_legs(
                session_id,
                crate::DESCRIPTOR.provider_id(),
                mint_runtime_binding_id(),
            )
            .await
    }

    // Points the session's binding at the conversation it moved onto.
    async fn rebind(&self, rebind: RuntimeBindingRebind) -> Result<(), ClaudeEstablishmentError> {
        self.sources
            .runtime_bindings
            .rebind(rebind)
            .await
            .map_err(ClaudeEstablishmentError::Rebind)
    }

    // The entry a fork at `position` keeps the conversation up to, and the prompt of the turn it
    // discards; the reason in words where the conversation has no such turns.
    async fn read_fork_point(
        &self,
        predecessor: &LiveClaudeSession,
        position: SafeInt<0>,
    ) -> Result<(String, String), String> {
        let handle = &predecessor.provider_session_id;
        let outline = self
            .sources
            .read_live_outline(predecessor)
            .await
            .map_err(|error| {
                format!(
                    "The conversation {handle} could not be read: {}",
                    describe_error(&error)
                )
            })?
            .ok_or_else(|| format!("The conversation {handle} has no file."))?;
        let kept = usize::try_from(position.get()).unwrap_or(usize::MAX);
        let resume_at = kept
            .checked_sub(1)
            .and_then(|index| outline.turn_end_uuids.get(index));
        let dropped = outline.prompt_uuids.get(kept);
        match (resume_at, dropped) {
            (Some(resume_at), Some(dropped)) => Ok((resume_at.clone(), dropped.clone())),
            _ => Err(format!(
                "Position {kept} names no turn of conversation {handle} with a later turn to \
                 discard."
            )),
        }
    }
}

fn fork_failure(error: impl Error + Send + Sync + 'static) -> DriverError {
    let mut cause = error.source();
    while let Some(source) = cause {
        if let Some(AgentSdkRunError::Refused { message }) = source.downcast_ref() {
            let words = message.clone();
            return DriverError::Internal(ProviderFailureWords::over(&words, error));
        }
        cause = source.source();
    }
    internal(error)
}

// A fork answered by its fallback, `kind` leading Claude Code's or the daemon's words where any
// are left once bounded.
fn degraded(kind: &str, reason: &str) -> MoveSessionToForkResult {
    let fallback_action = match bound_provider_words::<PROVIDER_FAILURE_DETAIL_MAX_LEN>(reason) {
        Some(detail) => format!("{kind}: {}", detail.as_str()),
        None => kind.to_owned(),
    };
    MoveSessionToForkResult::Degraded {
        fallback_action: FreeFormText::new(fallback_action).ok(),
    }
}
