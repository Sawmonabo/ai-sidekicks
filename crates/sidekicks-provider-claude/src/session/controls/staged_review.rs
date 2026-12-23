//! Claude Code's review of the staged set alone, as a run apart from the session's process:
//! a one-turn process in a worktree holding only the staged changes, on the session's account and
//! model, its commands reaching a command channel of its own and landing as rows under its run.
//! Its report lands as the run's reply and the run completes; a refusal fails it refused, a stop
//! ends it interrupted unless the daemon writes that end itself, and the worktree and channel go
//! and the review finishes however the turn ends. Its process's spend is recorded on its run, and
//! the turn with its worktree and channel closes runs on a task the daemon's stop waits for.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use sidekicks_contracts::event::declared_variants::{ProviderBlock, RunAgentOutputPayload};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::run::control::RunFailureCategory;
use sidekicks_contracts::run::failure_cause::RunFailureCause;
use sidekicks_contracts::session::controls::events::SessionNotice;
use sidekicks_contracts::session::controls::methods::SessionReviewTarget;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::{FreeFormText, TextError};
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::error_causes::read_provider_failure_words;
use sidekicks_provider::port::usage_sink::MeteredUsageOwner;
use sidekicks_provider::run::delivery::{DeliveryBinding, InboundDelivery, LateAppendableRow};
use sidekicks_provider::run::state_entry::{RunStateEntry, RunStateReport};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_workspace::git::worktree::staged_changes::{
    StagedChangesError, StagedChangesWorktree,
};
use tokio_util::sync::CancellationToken;

use super::review::review_text;
use super::{ClaudeOneTurnReach, ClaudeSessionControls, one_turn_legs};
use crate::delivery::commands::ClaudeCommandChannel;
use crate::pricing::ClaudeOneTurnCharge;
use crate::run::routes::{ClaudeBoundRun, ClaudeRunRoutes};
use crate::session::errors::record_unheard_claude_failure;
use crate::session::establishment::context::ClaudeSpawnContextError;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::spawn::launch::ClaudeLaunchError;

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

// How the review's run is stopped: its stop, and whether the daemon writes the run's end itself.
#[derive(Clone)]
struct ClaudeStagedReviewStop {
    stop: CancellationToken,
    is_end_written: Arc<AtomicBool>,
}

impl ClaudeStagedReviewStop {
    // A stop not yet asked for.
    fn new() -> Self {
        Self {
            stop: CancellationToken::new(),
            is_end_written: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl ClaudeSessionControls {
    // Starts the review under the run the queue admitted, stoppable at once; returns once the
    // start notice is out.
    pub(super) async fn start_queued_staged_review(
        self: &Arc<Self>,
        live: &Arc<LiveClaudeSession>,
        run: ClaudeBoundRun,
    ) {
        let stop = ClaudeStagedReviewStop::new();
        bind_staged_run(&self.run_start.routes, &run, &stop);
        self.begin_staged_review(live, run, stop).await;
    }

    // Posts the review's start, then runs it to its end in the background.
    async fn begin_staged_review(
        self: &Arc<Self>,
        live: &Arc<LiveClaudeSession>,
        run: ClaudeBoundRun,
        stop: ClaudeStagedReviewStop,
    ) {
        let session_id = live.session_id;
        self.post_notice(
            session_id,
            SessionNotice::ReviewStarted {
                session_id,
                target: SessionReviewTarget::Staged,
            },
        )
        .await;
        let (controls, live) = (Arc::clone(self), Arc::clone(live));
        tokio::spawn(async move { controls.review_staged(&live, run, &stop).await });
    }

    // Runs the review to its end, ends its run as the turn ended, then lets the route go and
    // finishes the review.
    async fn review_staged(
        &self,
        live: &LiveClaudeSession,
        run: ClaudeBoundRun,
        stop: &ClaudeStagedReviewStop,
    ) {
        let session_id = live.session_id;
        let ended = self.run_staged_review(live, &run, &stop.stop).await;
        let change = match ended {
            Ok(ClaudeStagedReviewEnd::Refused(cause)) => Some(RunStateReport {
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
            Ok(ClaudeStagedReviewEnd::Reported {
                text,
                provider_message_id,
                provider_block,
            }) => {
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
            Err(_) if stop.stop.is_cancelled() => (!stop.is_end_written.load(Ordering::Acquire))
                .then(|| {
                    RunStateReport::new(
                        run.run_id,
                        RunStateEntry::Interrupted {
                            intended_close: None,
                            trigger: None,
                        },
                    )
                }),
            Err(error) => {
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
        self.post_notice(session_id, SessionNotice::ReviewFinished { session_id })
            .await;
    }

    // The review's one turn on `run` in a worktree of the staged set, which goes however the turn
    // ends; a review stopped before it began opens no worktree and starts no process.
    async fn run_staged_review(
        &self,
        live: &LiveClaudeSession,
        run: &ClaudeBoundRun,
        stop: &CancellationToken,
    ) -> Result<ClaudeStagedReviewEnd, ClaudeStagedReviewError> {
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
        let (session_id, provider_account_id) =
            (live.session_id, live.admitted_provider_account_id());
        let one_turn = self.run_one_turn(
            legs,
            provider_account_id.clone(),
            None,
            ClaudeOneTurnReach::Session {
                permission_mode: None,
                callback_tools: Arc::clone(&live.callback_tool_binding),
            },
            review_text(SessionReviewTarget::Staged).text,
            stop.clone(),
        );
        // The channel and the worktree served only this turn's process, which has ended however
        // the turn did; both go on the turn's own task, so a review dropped mid-turn still removes
        // them.
        let turn = async move {
            let outcome = one_turn.await;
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
            outcome
        };
        // The review's spend is its run's however the turn ended, recorded before its end lands.
        let charge = ClaudeOneTurnCharge {
            session_id,
            binding_id: run.binding_id.clone(),
            owner: MeteredUsageOwner::Run,
            provider_account_id,
        };
        let reply = self.run_recorded_turn(turn, charge).await?;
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
fn bind_staged_run(routes: &ClaudeRunRoutes, run: &ClaudeBoundRun, stop: &ClaudeStagedReviewStop) {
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
