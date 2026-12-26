//! Claude Code's review of the staged set alone, as a run apart from the session's process:
//! a one-turn process in a worktree holding only the staged changes, on the session's account and
//! model, its commands reaching a command channel of its own and landing as rows under its run.
//! Its report lands as the run's reply and the run completes; a refusal fails it refused, a stop
//! ends it interrupted unless the daemon writes that end itself, and the worktree and channel go
//! and the review finishes however the turn ends. Its process's spend is recorded on its run, and
//! the turn with its worktree and channel closes runs on a task the daemon's stop waits for.

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use sidekicks_contracts::event::declared_variants::{ProviderBlock, RunAgentOutputPayload};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::run::control::RunFailureCategory;
use sidekicks_contracts::run::failure_cause::RunFailureCause;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::events::SessionNotice;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionReviewTarget};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::{FreeFormText, TextError};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::error_causes::read_provider_failure_words;
use sidekicks_provider::driver::session_control::permission_level_not_offered;
use sidekicks_provider::port::usage_sink::MeteredUsageOwner;
use sidekicks_provider::run::delivery::{DeliveryBinding, InboundDelivery, LateAppendableRow};
use sidekicks_provider::run::posture::RunDelivery;
use sidekicks_provider::run::state_entry::{RunStateEntry, RunStateReport};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::mutex_lock::lock;
use sidekicks_workspace::git::worktree::staged_changes::{
    StagedChangesError, StagedChangesWorktree,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::review::{CLAUDE_REVIEW_SKILL_NAME, review_text};
use super::{ClaudeOneTurnReach, ClaudeSessionControls, one_turn_legs};
use crate::delivery::commands::ClaudeCommandChannel;
use crate::handshake_register::commands::ClaudeCommands;
use crate::pricing::ClaudeOneTurnCharge;
use crate::run::routes::{ClaudeBoundRun, ClaudeRunRoutes};
use crate::run::start::{ClaudeRunStart, ClaudeTurnAuthority, claude_session_unavailable};
use crate::session::errors::ClaudeSessionUnavailableReason;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::establishment::context::ClaudeSpawnContextError;
use crate::session::establishment::figures::ClaudeHeldFigures;
use crate::session::permission_mode::ClaudePermissionModeRecord;
use crate::session::permissions::{ClaudePermissionSendTurn, hold_claude_permission_sends};
use crate::session::state::LiveClaudeSession;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudePermissionMode, ClaudeSettingsReply,
};
use crate::session::transport::declarations::ClaudeInitializeDeclaration;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::session::transport::user_message::ClaudeContinueWrite;
use crate::spawn::launch::ClaudeLaunchError;
use crate::spawn::launch::bring_up::claude_spawn_permission_mode;

/// Only this review's initialized process may acknowledge its first message.
pub(crate) struct ClaudeStagedOpening {
    /// Only the staged process can declare or withdraw its own review skill.
    pub(crate) commands: Arc<ClaudeCommands>,
    /// This process's reports and confirmations, independent of the lead.
    pub(crate) permission: Arc<ClaudePermissionModeRecord>,
    live: Arc<LiveClaudeSession>,
    admission: std::sync::Weak<()>,
    run_start: ClaudeRunStart,
    figures: Arc<ClaudeHeldFigures>,
    run_id: RunId,
    delivery: Option<RunDelivery>,
    written: Mutex<Option<oneshot::Sender<()>>>,
}

impl ClaudeStagedOpening {
    /// Check this process's launch before taking the live permission hold.
    /// Refuse a changed model, account, process or authority before writing.
    pub(crate) async fn admit(
        &self,
        legs: &ClaudeSpawnBoundLegs,
        initialize: &ClaudeInitializeDeclaration,
        channel: &dyn ClaudeProcessChannel,
    ) -> Result<ClaudePermissionSendTurn, ClaudeLaunchError> {
        let unavailable =
            |reason| claude_session_unavailable(reason, legs.session_id, Some(self.run_id));
        // This worktree has a separate process and can load different commands.
        self.commands.initialize(initialize.commands.clone());
        if !self.commands.builtin(CLAUDE_REVIEW_SKILL_NAME) {
            return Err(unavailable(ClaudeSessionUnavailableReason::ReviewSkillAbsent).into());
        }
        let posture = legs
            .execution_posture
            .as_ref()
            .ok_or_else(|| unavailable(ClaudeSessionUnavailableReason::ExecutionPostureAbsent))?;
        let level = posture.permission_level();
        let expected = self.permission.running();
        let actual = initialize.current_permission_mode;
        let refused = || ClaudeLaunchError::Build(permission_level_not_offered(level).into());
        if level == PermissionLevel::Reviewed && !initialize.auto_mode_models.contains(&legs.model)
        {
            return Err(refused());
        }
        if actual != Some(expected) {
            let mut sent = self.permission.begin_send(expected);
            if !sent
                .request(channel, actual == Some(ClaudePermissionMode::Auto))
                .await?
            {
                return Err(refused());
            }
            sent.acknowledge();
        }
        if level == PermissionLevel::Sandboxed {
            // A fresh process receives the sandbox after initialize. Confirm
            // availability on this account and the flags on this process.
            if initialize.sandbox_enabled != Some(true) {
                if legs.continues_interrupted_turn {
                    return Err(refused());
                }
                self.figures
                    .read_offered_levels(
                        &legs.spawn_environment,
                        legs.guest.clone(),
                        legs.payer.id.clone(),
                    )
                    .await
                    .check_sandbox()
                    .map_err(DriverError::from)?;
            }
            let reply = channel
                .send_control_request(ClaudeControlRequest::GetSettings {})
                .await?;
            let settings = ClaudeSettingsReply::read(reply.response.as_deref());
            let sandbox = settings
                .effective
                .as_ref()
                .and_then(|value| value.get("sandbox"));
            let switch = |key: &str| sandbox.and_then(|value| value.get(key)?.as_bool());
            if switch("enabled") != Some(true)
                || switch("failIfUnavailable") != Some(true)
                || switch("allowUnsandboxedCommands") != Some(false)
            {
                return Err(refused());
            }
        }
        let permissions = hold_claude_permission_sends(legs.session_id).await;
        if self.permission.reported_level().is_some() {
            return Err(refused());
        }
        self.run_start
            .confirm_delivery(
                &self.live,
                self.run_id,
                self.delivery.as_ref(),
                ClaudeTurnAuthority::Staged(legs),
            )
            .await?;
        Ok(permissions)
    }

    /// A command or mode report can withdraw admission while the pipe is blocked.
    pub(crate) fn command_guard(&self) -> ClaudeContinueWrite {
        let commands = Arc::clone(&self.commands);
        let permission = Arc::clone(&self.permission);
        let admission = self.admission.clone();
        let process = Arc::downgrade(&self.live);
        let start = self.run_start.clone();
        let run = self.run_id;
        let delivery = self.delivery.clone();
        ClaudeContinueWrite::new(
            None,
            move || {
                admission.strong_count() > 0
                    && process
                        .upgrade()
                        .is_some_and(|live| start.accepts_frame(&live))
                    && delivery.as_ref().is_none_or(|d| d.current(run) == d.sent())
                    && permission.reported_level().is_none()
                    && commands.builtin(CLAUDE_REVIEW_SKILL_NAME)
            },
            |_| {},
        )
    }

    /// The provider's writer accepted the message. No receipt is posted on launch failure.
    pub(crate) fn written(&self) {
        if let Some(written) = lock(&self.written).take() {
            let _unheard = written.send(());
        }
    }
}

// How a review of the staged set ended: refused by the model, or with its report.
enum ClaudeStagedReviewEnd {
    Refused(RunFailureCause),
    Reported {
        text: String,
        provider_message_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
        provider_block: Option<ProviderBlock>,
    },
}

// Why a review of the staged set has no end of its own.
#[derive(Debug, thiserror::Error)]
enum ClaudeStagedReviewError {
    #[error(transparent)]
    Worktree(#[from] CleanupFailures<StagedChangesError>),
    #[error(transparent)]
    Turn(#[from] ClaudeLaunchError),
    #[error("the staged review's Claude Code process sent no report")]
    NoReport,
    #[error("the staged review's report has a message id no event carries")]
    ReportIdUnwritable(#[source] TextError),
    #[error("the staged review was stopped before it began")]
    Stopped,
    #[error("the staged review's command channel could not be opened")]
    CommandChannel(#[source] io::Error),
    #[error(transparent)]
    SpawnContext(#[from] ClaudeSpawnContextError),
}

// The original admission and stop handle for the entire staged review.
#[derive(Clone)]
struct ClaudeStagedReviewOwner {
    stop: CancellationToken,
    admission: std::sync::Weak<()>,
    is_end_written: Arc<AtomicBool>,
}

impl ClaudeStagedReviewOwner {
    // A stop not yet asked for.
    fn new(admission: std::sync::Weak<()>) -> Self {
        Self {
            admission,
            stop: CancellationToken::new(),
            is_end_written: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl ClaudeSessionControls {
    // Keep setup and cleanup on the same task even if admission stops waiting.
    // The run starts when the initialized process accepts the first message.
    pub(super) async fn start_queued_staged_review(
        self: &Arc<Self>,
        live: &Arc<LiveClaudeSession>,
        run: ClaudeBoundRun,
        admission: std::sync::Weak<()>,
        delivery: Option<RunDelivery>,
    ) -> Result<(), DriverError> {
        let stop = ClaudeStagedReviewOwner::new(admission);
        bind_staged_run(&self.run_start.routes, &run, &stop);
        let cancel = stop.stop.clone().drop_guard();
        let (controls, live) = (Arc::clone(self), Arc::clone(live));
        let (started, answer) = oneshot::channel();
        tokio::spawn(async move {
            controls
                .review_staged(&live, run, &stop, delivery, started)
                .await
        });
        let result = answer
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        drop(cancel.disarm());
        result
    }

    // Before handoff the run engine owns a refusal. After handoff the review
    // ends the run and records the spend even if its caller has gone.
    async fn review_staged(
        &self,
        live: &Arc<LiveClaudeSession>,
        run: ClaudeBoundRun,
        stop: &ClaudeStagedReviewOwner,
        delivery: Option<RunDelivery>,
        started: oneshot::Sender<Result<(), DriverError>>,
    ) {
        let session_id = live.session_id;
        let mut started = Some(started);
        let ended = self
            .run_staged_review(live, &run, stop, delivery.as_ref(), &mut started)
            .await;
        let was_started = started.is_none();
        let change = match (ended, started) {
            (Ok(ClaudeStagedReviewEnd::Refused(cause)), _) => Some(RunStateReport {
                failure_category: Some(RunFailureCategory::Refused),
                ..RunStateReport::new(
                    run.run_id,
                    RunStateEntry::Failed {
                        intended_close: None,
                        failure_cause: Some(cause),
                        provider_failure_detail: None,
                        process_exit: None,
                    },
                )
            }),
            (
                Ok(ClaudeStagedReviewEnd::Reported {
                    text,
                    provider_message_id,
                    provider_block,
                }),
                _,
            ) => {
                self.deliver_report(live, &run, text, provider_message_id, provider_block)
                    .await;
                Some(RunStateReport::new(
                    run.run_id,
                    RunStateEntry::Completed {
                        intended_close: None,
                        structured_output: None,
                    },
                ))
            }
            (Err(error), Some(started)) => {
                let failure = match error {
                    ClaudeStagedReviewError::Turn(error) => error.into(),
                    error => DriverError::Internal(Box::new(error)),
                };
                let _unheard = started.send(Err(failure));
                None
            }
            (Err(_), None) if stop.stop.is_cancelled() => {
                (!stop.is_end_written.load(Ordering::Acquire)).then(|| {
                    RunStateReport::new(
                        run.run_id,
                        RunStateEntry::Interrupted {
                            intended_close: None,
                            trigger: None,
                        },
                    )
                })
            }
            (Err(error), None) => {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    session_id,
                    "the staged review",
                    &error,
                );
                Some(RunStateReport {
                    failure_category: Some(RunFailureCategory::ProviderFailure),
                    ..RunStateReport::new(
                        run.run_id,
                        RunStateEntry::Failed {
                            intended_close: None,
                            failure_cause: None,
                            provider_failure_detail: read_provider_failure_words(&error).cloned(),
                            process_exit: None,
                        },
                    )
                })
            }
        };
        if let Some(change) = change {
            drop(
                self.deliver(
                    session_id,
                    InboundDelivery::RunLifecycle {
                        binding: DeliveryBinding {
                            binding_id: run.binding_id.clone(),
                            operation: None,
                        },
                        change,
                        turn_end: None,
                        is_daemon_interrupt_end: false,
                    },
                )
                .await,
            );
        }
        self.run_start.routes.forget_apart_run(run.run_id);
        if was_started {
            self.post_notice(session_id, SessionNotice::ReviewFinished { session_id })
                .await;
        }
    }

    // The review's one turn on `run` in a worktree of the staged set, which goes however the turn
    // ends; a review stopped before it began opens no worktree and starts no process.
    async fn run_staged_review(
        &self,
        live: &Arc<LiveClaudeSession>,
        run: &ClaudeBoundRun,
        owner: &ClaudeStagedReviewOwner,
        delivery: Option<&RunDelivery>,
        started: &mut Option<oneshot::Sender<Result<(), DriverError>>>,
    ) -> Result<ClaudeStagedReviewEnd, ClaudeStagedReviewError> {
        let stop = &owner.stop;
        if stop.is_cancelled() {
            return Err(ClaudeStagedReviewError::Stopped);
        }
        let auto_memory = self
            .sources
            .resolve_live_spawn_context(live)
            .await?
            .auto_memory;
        let place = live
            .spawn_bound_legs
            .guest
            .as_ref()
            .map(|guest| sidekicks_contracts::place::Place::Wsl(guest.place.clone()));
        let worktree = self
            .staged_changes
            .open_staged_worktree(place.as_ref(), &live.spawn_bound_legs.working_directory)
            .await?;
        let (legs, command_channel) = match self
            .compose_review_legs(
                live,
                run.clone(),
                worktree.folder().to_path_buf(),
                auto_memory,
            )
            .await
        {
            Ok(composed) => composed,
            Err(error) => {
                close_review_worktree(live.session_id, worktree).await;
                return Err(ClaudeStagedReviewError::CommandChannel(error));
            }
        };
        let session_id = legs.session_id;
        if stop.is_cancelled() || started.as_ref().is_none_or(oneshot::Sender::is_closed) {
            close_review_resources(session_id, command_channel, worktree).await;
            return Err(ClaudeStagedReviewError::Stopped);
        }
        let (written, received) = oneshot::channel();
        let charge = ClaudeOneTurnCharge {
            session_id,
            binding_id: run.binding_id.clone(),
            owner: MeteredUsageOwner::Run,
            provider_account_id: legs.payer.id.clone(),
        };
        let mode = claude_spawn_permission_mode(None, legs.execution_posture.as_ref());
        let one_turn = self.run_one_turn(
            legs,
            None,
            ClaudeOneTurnReach::Session {
                opening: Arc::new(ClaudeStagedOpening {
                    commands: Arc::default(),
                    permission: Arc::new(ClaudePermissionModeRecord::new(mode)),
                    run_start: self.run_start.clone(),
                    figures: Arc::clone(&self.figures),
                    live: Arc::clone(live),
                    admission: owner.admission.clone(),
                    run_id: run.run_id,
                    delivery: delivery.cloned(),
                    written: Mutex::new(Some(written)),
                }),
                callback_tools: Arc::clone(&live.callback_tool_binding),
            },
            review_text(SessionReviewTarget::Staged).text,
            stop.clone(),
        );
        let turn = async move {
            let outcome = one_turn.await;
            close_review_resources(session_id, command_channel, worktree).await;
            outcome
        };
        // A setup failure drops the acknowledgment without a start notice.
        // A written message belongs to the tracked task through spend settlement.
        let acknowledge = async {
            if received.await.is_ok() {
                let opening = started.take().expect("a staged review has one opening");
                if opening.send(Ok(())).is_err() {
                    stop.cancel();
                }
                self.post_notice(
                    session_id,
                    SessionNotice::ReviewStarted {
                        session_id,
                        target: SessionReviewTarget::Staged,
                    },
                )
                .await;
            }
        };
        let (reply, ()) = tokio::join!(self.run_recorded_turn(turn, charge), acknowledge);
        let reply = reply?;
        if let Some(refusal) = reply.refusal {
            return Ok(ClaudeStagedReviewEnd::Refused(refusal));
        }
        // A review that sent no message has no report, so the run fails rather than ending empty;
        // one whose id no event carries fails too, since its report could not be stored.
        let provider_message_id = reply
            .provider_message_id
            .ok_or(ClaudeStagedReviewError::NoReport)?;
        let provider_message_id = FreeFormText::new(provider_message_id)
            .map_err(ClaudeStagedReviewError::ReportIdUnwritable)?;
        Ok(ClaudeStagedReviewEnd::Reported {
            text: reply.text,
            provider_message_id,
            provider_block: reply.provider_block,
        })
    }

    /// The legs the review's one-turn process starts on in `worktree_folder`, at `auto_memory`, the
    /// session's `Auto memory` switch as it stands, and the channel of its own its commands reach
    /// as rows under `run`, ending on its binding, where one opens, which the caller closes once
    /// the process ended. Fails as the channel cannot be opened.
    pub(crate) async fn compose_review_legs(
        &self,
        live: &LiveClaudeSession,
        run: ClaudeBoundRun,
        worktree_folder: PathBuf,
        auto_memory: Option<bool>,
    ) -> io::Result<(ClaudeSpawnBoundLegs, Option<Arc<ClaudeCommandChannel>>)> {
        let command_channel = self
            .command_channels
            .open_apart(
                live.session_id,
                run,
                live.spawn_bound_legs
                    .guest
                    .as_deref()
                    .map(|guest| (&self.sources.spawner, guest)),
            )
            .await?;
        let _permissions = hold_claude_permission_sends(live.session_id).await;
        let legs = one_turn_legs(
            live,
            Some(worktree_folder),
            command_channel.clone(),
            auto_memory,
        );
        Ok((legs, command_channel))
    }

    // The report lands as the run's reply.
    async fn deliver_report(
        &self,
        live: &LiveClaudeSession,
        run: &ClaudeBoundRun,
        text: String,
        provider_message_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
        provider_block: Option<ProviderBlock>,
    ) {
        let payload = RunAgentOutputPayload {
            session_id: live.session_id,
            provider_message_id,
            content_type: None,
            run_id: run.run_id,
            provider_block,
            origin: None,
            source_epoch: None,
            source_position: None,
            content_length: None,
            content_encoding: None,
        };
        drop(
            self.deliver(
                live.session_id,
                InboundDelivery::SessionRow {
                    binding: DeliveryBinding {
                        binding_id: run.binding_id.clone(),
                        operation: None,
                    },
                    row: LateAppendableRow::AgentMessageSent(payload),
                    content: Some(text),
                },
            )
            .await,
        );
    }
}

// Routes the review's run apart from the session's process, so its stop ends the review.
fn bind_staged_run(routes: &ClaudeRunRoutes, run: &ClaudeBoundRun, stop: &ClaudeStagedReviewOwner) {
    let run_stop = stop.clone();
    routes.bind_apart_run(
        run.run_id,
        Box::new(move |is_end_written| {
            run_stop
                .is_end_written
                .store(is_end_written, Ordering::Release);
            run_stop.stop.cancel();
        }),
    );
}

// Both an opening that was withdrawn and a completed turn release their temporary resources.
async fn close_review_resources(
    session_id: SessionId,
    command_channel: Option<Arc<ClaudeCommandChannel>>,
    worktree: StagedChangesWorktree,
) {
    if let Some(command_channel) = command_channel
        && let Err(leftover) = command_channel.close().await
    {
        record_unheard_claude_failure(
            DriverDiagnosticKind::ProcessReportFailed,
            session_id,
            "the staged review's command channel removal",
            &leftover,
        );
    }
    close_review_worktree(session_id, worktree).await;
}

// Removes the review's worktree; the review's result stands whether or not it went, so a leftover
// is recorded.
async fn close_review_worktree(session_id: SessionId, worktree: StagedChangesWorktree) {
    if let Err(leftover) = worktree.close().await {
        record_unheard_claude_failure(
            DriverDiagnosticKind::ProcessReportFailed,
            session_id,
            "the staged review's worktree removal",
            &leftover,
        );
    }
}
