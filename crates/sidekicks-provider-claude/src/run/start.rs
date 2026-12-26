//! A run's start on Claude Code: its opening words written to the session's live process as typed,
//! with its staged files, one turn at a time, after the output-speed level the run asks for is
//! applied. A turn the daemon starts itself (a goal, an `Allow once` with no run) or one
//! Claude Code started by itself is started as the session's own run through the run engine before
//! anything is written, at the session's current posture, so every row of the turn has a run; on a
//! session with no live process the run's binding opens one. A turn the daemon starts that meets
//! one Claude Code started by itself gives way to it, and what it opens with goes to that turn's
//! run.

use std::sync::{Arc, Mutex, Weak};

use futures::FutureExt;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::attachments::AttachmentResolver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{RunOpeningItem, StartRunParams};
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::ports::{LeadFreeRunner, MessageDispatch};
use sidekicks_provider::driver::run_control::{
    DaemonTurnBindingError, DaemonTurnBindingResolver, DriverRunRefusal,
};
use sidekicks_provider::driver::session_control::permission_level_not_offered;
use sidekicks_provider::outbound_text::OutboundText;
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::port::run_host::{DaemonTurnHeld, RunHost};
use sidekicks_provider::port::session_wake::SessionWaker;
use sidekicks_provider::run::posture::RunDelivery;
use sidekicks_provider::run::start_request::DaemonTurnStartRequest;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::time::Instant;

use crate::DESCRIPTOR;
use crate::attachments::{ClaudeAttachmentError, compose_claude_attachment_blocks};
use crate::delivery::stream::ClaudeSessionStreams;
use crate::handshake_register::ClaudeHandshakeRegister;
use crate::intervention::{interrupt_claude_turn, no_live_run};
use crate::output_speed::{apply_claude_output_speed, resolve_claude_output_speed};
use crate::run::prompts::ClaudeSentPrompts;
use crate::run::routes::{ClaudeBoundRun, ClaudeRunRoute, ClaudeRunRoutes, ClaudeTurnOpener};
use crate::session::controls::claude_full_model_id;
use crate::session::errors::{
    ClaudeSessionError, ClaudeSessionUnavailableReason, is_unavailable_for,
    record_unheard_claude_failure,
};
use crate::session::establishment::figures::ClaudeHeldFigures;
use crate::session::idle_sleep::ClaudeIdleSleep;
use crate::session::permissions::hold_claude_permission_sends;
use crate::session::restart::ClaudeSessionRestarts;
use crate::session::slots::ClaudeSessionSlots;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::session::transport::user_message::{
    ClaudeContinueWrite, ClaudeUserContentBlock, ClaudeWriteAttempt, ClaudeWriteDelivery,
    compose_claude_user_frame,
};
use crate::spawn::legs::assert_claude_session_realization;

mod commands;
mod daemon;
mod settings;

pub(crate) use commands::ClaudeCommandCheck;

/// The process whose permission applies at delivery.
pub(crate) enum ClaudeTurnAuthority<'a> {
    /// A new frame to the live process.
    Live,
    /// A turn the provider already started.
    Started(ExecutionPosture),
    /// A separate launch that must still match its session.
    Staged(&'a ClaudeSpawnBoundLegs),
}

/// What a turn the daemon starts on a session itself opens with: words, with the blocks of the
/// files a person's message carries, written to the session's own process under the message id a
/// later cut names; a command of Claude Code's own, written as words are only where the process
/// lists it; or the turn Claude Code started by itself, which its run takes with nothing written.
pub(crate) enum ClaudeDaemonTurnOpening {
    /// Words written to the session's process.
    Text {
        /// The words.
        text: OutboundText,
        /// The message's id.
        message_id: String,
        /// The blocks of its files, in staging order.
        attachment_blocks: Vec<ClaudeUserContentBlock>,
    },
    /// A command Claude Code runs, written only where the process's handshake lists `name`; one it
    /// does not list refuses the turn `CommandAbsent` before anything is held or written.
    Command {
        /// The command's name, bare, as the handshake lists it.
        name: &'static str,
        /// The command line, `/<name>` and its arguments.
        text: OutboundText,
        /// The message's id.
        message_id: String,
    },
    /// The turn Claude Code started by itself.
    Provider,
    /// A peer's frame for a session whose binding must first open its process.
    Peer {
        /// The receiver's socket.
        inbox: std::path::PathBuf,
        /// The complete user frame under the sender's own id.
        frame: serde_json::Value,
    },
    /// Words the daemon tells the session's live, awake process only: with none live or the
    /// session asleep, the turn is refused `NoLiveSession` before anything wakes, opens or is
    /// written, and so is one whose process is let go before its binding, which opens none.
    Narration {
        /// The process and account that started the command.
        target: ClaudeNarrationTarget,
        /// The words.
        text: OutboundText,
        /// The message's id.
        message_id: String,
    },
}

/// An initiating lead's process and uninterrupted payer admission.
#[derive(Clone)]
pub(crate) struct ClaudeNarrationTarget {
    /// The process that held the stopped command.
    pub(crate) owner: Weak<LiveClaudeSession>,
    /// Retired by any account move.
    pub(crate) account: Weak<()>,
}

impl ClaudeNarrationTarget {
    fn owns(&self, live: &Arc<LiveClaudeSession>) -> bool {
        self.owner.ptr_eq(&Arc::downgrade(live))
            && live
                .account
                .admission()
                .is_some_and(|(_, active)| active.ptr_eq(&self.account))
    }

    /// A queued writer must still target the same process, payer and turn.
    pub(crate) fn owns_turn(&self, start: &ClaudeRunStart, session: SessionId, run: RunId) -> bool {
        start
            .slots
            .live_session(session)
            .is_some_and(|live| self.owns(&live))
            && start
                .routes
                .lead_run_on(session)
                .is_some_and(|lead| lead.run_id == run)
    }
}

enum OpeningSource<'a> {
    Message(&'a StartRunParams, MessageDispatch),
    Daemon(&'a RunDelivery, Option<&'static str>),
    Narration(ClaudeNarrationTarget, &'a RunDelivery),
}

/// Starts runs on live Claude Code sessions; clones share everything.
#[derive(Clone)]
pub(crate) struct ClaudeRunStart {
    /// Every session's slot.
    pub(crate) slots: ClaudeSessionSlots,
    /// The runs bound to each session.
    pub(crate) routes: Arc<ClaudeRunRoutes>,
    /// Each live session's stream.
    pub(crate) streams: Arc<ClaudeSessionStreams>,
    /// Each process's handshake, which settles a run's output speed.
    pub(crate) handshakes: Arc<ClaudeHandshakeRegister>,
    /// The installed build's reply reserve for each model a session moves to.
    pub(crate) figures: Arc<ClaudeHeldFigures>,
    /// The messages written and not yet reported taken.
    pub(crate) prompts: Arc<Mutex<ClaudeSentPrompts>>,
    /// Starts daemon turns and ends the runs a closed session held.
    pub(crate) engine: Arc<dyn RunHost>,
    /// The run engine's dispatch, which takes what the session's controls deliver.
    pub(crate) dispatch: Arc<dyn InboundDispatch>,
    /// Resolves a message's files.
    pub(crate) attachments: Arc<dyn AttachmentResolver>,
    /// Opens the binding of a turn the daemon starts itself.
    pub(crate) bindings: Arc<dyn DaemonTurnBindingResolver>,
    /// Which sessions the idle sleep stopped.
    pub(crate) idle_sleep: Arc<ClaudeIdleSleep>,
    /// The daemon's wake of a sleeping session, once registered.
    pub(crate) session_wakes: Arc<PortRegistration<Arc<dyn SessionWaker>>>,
    /// The run queue's run of a write outside every hold on the session's lead, once registered.
    pub(crate) lead_free_runs: Arc<PortRegistration<Arc<dyn LeadFreeRunner>>>,
    /// Starts a parked move when a run releases the turn without a settlement.
    pub(crate) restarts: Arc<ClaudeSessionRestarts>,
}

impl ClaudeRunStart {
    /// Reserve a physical message id before the process can see this write.
    pub(crate) async fn prepare_message(
        &self,
        session_id: SessionId,
        item_id: QueueItemId,
    ) -> Result<MessageDispatch, DriverError> {
        self.restarts
            .ports
            .message_taken
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))?
            .prepare_message(session_id, item_id)
            .await
    }

    /// Wakes the session where the idle sleep stopped it, answering once its process is up; a
    /// session awake goes on at once. Fails as the wake fails, the session left asleep.
    pub(crate) async fn wake_if_asleep(&self, session_id: SessionId) -> Result<(), DriverError> {
        if !self.idle_sleep.is_asleep(session_id) {
            return Ok(());
        }
        self.session_wakes
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))?
            .wake_for_message(session_id)
            .await
            .map_err(DriverError::Internal)
    }

    /// Writes the run's opening words `text` to its session's live process, with the staged files
    /// `attachments`, waking the session first where it sleeps. Claude Code takes one turn at a
    /// time, so a run already holding the turn is refused `RunAlreadyDispatched` and one while
    /// another holds it `SessionTurnInFlight`, at once where a run Claude Code opened holds it; a
    /// run whose last turn an interrupt is ending first waits, within the request deadline, for
    /// that turn's end, and one that meets a turn Claude Code started by itself whose run is still
    /// opening waits, within that deadline, for that run to hold it. Fails with no live session, a
    /// failed wake, a run the session's process cannot carry, files that cannot be read (before
    /// anything is held), and a write that never left; one that may have left starts the run, its
    /// failure recorded, and nothing is resent. Words that would reset the session refuse the run,
    /// with nothing held or written.
    pub(crate) async fn start_run(
        &self,
        params: &StartRunParams,
        text: &OutboundText,
        attachments: &[ArtifactId],
    ) -> Result<(), DriverError> {
        let opening = &params.opening;
        let session_id = opening.session_id;
        let run_id = params.run_id;
        self.wake_if_asleep(session_id).await?;
        // Taken before the turn is read, so its release while this runs still wakes the wait.
        let mark = self.routes.turn_mark(session_id);
        let is_ending_for_interrupt = self
            .streams
            .get(session_id)
            .is_some_and(|stream| stream.is_turn_ending_for_interrupt(run_id));
        if is_ending_for_interrupt
            && self.routes.is_turn_held(session_id)
            && !self
                .routes
                .when_turn_changed_after(session_id, mark, CLAUDE_REQUEST_DEADLINE)
                .await
        {
            return Err(claude_session_unavailable(
                ClaudeSessionUnavailableReason::SessionTurnInFlight,
                session_id,
                Some(run_id),
            )
            .into());
        }
        let live = self.slots.live_session(session_id).ok_or_else(|| {
            claude_session_unavailable(
                ClaudeSessionUnavailableReason::NoLiveSession,
                session_id,
                Some(run_id),
            )
        })?;
        assert_claude_session_realization(params, &live)?;
        // A file that cannot be read holds no turn. A refused picture fails the run.
        let attachment_blocks =
            compose_claude_attachment_blocks(&*self.attachments, &session_id, attachments)
                .await
                .map_err(|error| claude_attachment_failure(&live, error))?;
        if self
            .routes
            .lead_run_on(session_id)
            .is_some_and(|lead| lead.run_id == run_id)
        {
            return Err(claude_session_unavailable(
                ClaudeSessionUnavailableReason::RunAlreadyDispatched,
                session_id,
                Some(run_id),
            )
            .into());
        }
        let live = self.prepare_opening_model(live, params).await?;
        let dispatch = self.prepare_message(session_id, opening.message_id).await?;
        self.open_turn(
            &live,
            ClaudeBoundRun {
                run_id,
                binding_id: opening.binding_id.clone(),
            },
            text,
            dispatch.provider_id.to_string(),
            attachment_blocks,
            OpeningSource::Message(params, dispatch),
        )
        .await?;
        Ok(())
    }

    /// Starts a turn the daemon starts on a session itself, or one Claude Code started by itself,
    /// as the session's own run, waking the session first where it sleeps, and answers the run's id
    /// once its opening is written and the run is running. A live process runs it at its current
    /// posture on its account; a session with no live process is admitted through the binding
    /// resolver, and the run's binding opens its process. A text or command opening is refused
    /// `SessionTurnInFlight`, before any run exists, while anything holds the session's turn, and
    /// so is any opening the run engine refuses for a turn it holds for another run; every opening
    /// on a live process holding no posture is refused `ExecutionPostureAbsent`, and a narration
    /// with no live, awake process `NoLiveSession`. Fails as the wake or the admission fails, and
    /// as the run engine's start fails, the run then ended `failed` by the engine; a refusal of the
    /// run's binding reaches the caller as that refusal.
    pub(crate) async fn start_daemon_turn(
        &self,
        session_id: SessionId,
        opening: ClaudeDaemonTurnOpening,
    ) -> Result<RunId, DriverError> {
        let is_live_only = matches!(opening, ClaudeDaemonTurnOpening::Narration { .. });
        if !is_live_only {
            self.wake_if_asleep(session_id).await?;
        }
        let live = self.slots.live_session(session_id);
        if let ClaudeDaemonTurnOpening::Narration { target, .. } = &opening
            && (live.as_ref().is_none_or(|live| !target.owns(live))
                || self.idle_sleep.is_asleep(session_id))
        {
            return Err(claude_session_unavailable(
                ClaudeSessionUnavailableReason::NoLiveSession,
                session_id,
                None,
            )
            .into());
        }
        let (admitted_provider_account_id, execution_posture) = if let Some(live) = live {
            let execution_posture =
                lock(&live.settings)
                    .execution_posture
                    .clone()
                    .ok_or_else(|| {
                        claude_session_unavailable(
                            ClaudeSessionUnavailableReason::ExecutionPostureAbsent,
                            session_id,
                            None,
                        )
                    })?;
            (live.admitted_provider_account_id(), execution_posture)
        } else {
            let admission = self
                .bindings
                .admit_daemon_turn(session_id)
                .await
                .map_err(daemon_turn_binding_failure)?;
            (
                admission.admitted_provider_account_id,
                admission.execution_posture,
            )
        };
        let is_provider_started = matches!(opening, ClaudeDaemonTurnOpening::Provider);
        if !is_provider_started && self.routes.is_turn_held(session_id) {
            return Err(claude_session_unavailable(
                ClaudeSessionUnavailableReason::SessionTurnInFlight,
                session_id,
                None,
            )
            .into());
        }
        let opening = Arc::new(Mutex::new(Some(opening)));
        let start = self.clone();
        let interrupt = self.clone();
        let started = is_provider_started.then(|| execution_posture.clone());
        let request = DaemonTurnStartRequest {
            session_id,
            provider: DESCRIPTOR.provider_id(),
            admitted_provider_account_id,
            execution_posture,
            is_provider_started,
            start_turn: Box::new(move |run_id| {
                let start = start.clone();
                let opening = lock(&opening).take();
                let started = started.clone();
                async move { start.start_turn(session_id, run_id, opening, started).await }.boxed()
            }),
            interrupt_turn: Box::new(move |run_id| {
                let interrupt = interrupt.clone();
                async move {
                    let live = interrupt.live_session(session_id)?;
                    let current = interrupt
                        .lead_control(&live, Some(run_id))
                        .ok_or_else(|| no_live_run(run_id))?;
                    interrupt_claude_turn(&interrupt, &live, run_id, current).await?;
                    Ok(())
                }
                .boxed()
            }),
        };
        self.engine
            .start_daemon_turn(request)
            .await
            .map_err(|error| {
                if error.downcast_ref::<DaemonTurnHeld>().is_some() {
                    claude_session_unavailable(
                        ClaudeSessionUnavailableReason::SessionTurnInFlight,
                        session_id,
                        None,
                    )
                    .into()
                } else {
                    match error
                        .downcast::<DaemonTurnBindingError>()
                        .map(|binding| *binding)
                    {
                        // The process a narration needs was let go before its binding.
                        Ok(DaemonTurnBindingError::NoProviderSession { .. }) if is_live_only => {
                            claude_session_unavailable(
                                ClaudeSessionUnavailableReason::NoLiveSession,
                                session_id,
                                None,
                            )
                            .into()
                        }
                        Ok(binding) => daemon_turn_binding_failure(binding),
                        Err(error) => DriverError::Internal(error),
                    }
                }
            })
    }

    /// Runs `hold`, a hold or a read of the session's turn, and where it is refused while a turn
    /// Claude Code started by itself holds the turn for its opening run, or the turn changed as it
    /// ran, waits within the request deadline for that run to hold the turn or the opening's hold
    /// to go, then runs it again; nothing is awaited after a hold that succeeds. Answers `hold`'s
    /// refusal once the turn is held otherwise, unchanged, or the deadline passes first.
    pub(crate) async fn hold_after_claude_code_opening<Held, Refusal>(
        &self,
        session_id: SessionId,
        mut hold: impl FnMut() -> Result<Held, Refusal>,
    ) -> Result<Held, Refusal> {
        let deadline = Instant::now() + CLAUDE_REQUEST_DEADLINE;
        loop {
            // Taken before the try, so an opening that takes the turn as it runs is seen.
            let mark = self.routes.turn_mark(session_id);
            let refusal = match hold() {
                Ok(held) => return Ok(held),
                Err(refusal) => refusal,
            };
            let is_settled = !self.routes.is_turn_opening(session_id)
                && self.routes.turn_mark(session_id) == mark;
            if is_settled
                || !self
                    .routes
                    .when_turn_changed_after(
                        session_id,
                        mark,
                        deadline.saturating_duration_since(Instant::now()),
                    )
                    .await
            {
                return Err(refusal);
            }
        }
    }

    /// The run of a turn Claude Code started by itself that holds the session's turn, where a
    /// daemon turn's start was refused `SessionTurnInFlight`, read once such a turn whose run is
    /// still opening has that run or lets its hold go, within the request deadline; `None` for any
    /// other failure, or when no such run holds the turn then. A daemon turn that meets one hands
    /// its opening to that run, as Claude Code alone takes what is written during its own turn at
    /// its next step.
    pub(crate) async fn find_claude_code_turn_run(
        &self,
        session_id: SessionId,
        refusal: &DriverError,
    ) -> Option<ClaudeBoundRun> {
        if !is_unavailable_for(refusal, ClaudeSessionUnavailableReason::SessionTurnInFlight) {
            return None;
        }
        self.hold_after_claude_code_opening(session_id, || {
            self.routes.claude_code_turn_run(session_id).ok_or(())
        })
        .await
        .ok()
    }

    /// Runs `attempt`, and where it is refused because the session's turn is held, by a command,
    /// another run or a run whose end is not yet written, waits within the request deadline for
    /// the turn's next change and runs it once more. The mark is taken before the first try, so a
    /// change while it runs still wakes the wait. Fails `SessionTurnInFlight` when the turn does
    /// not change within the deadline or is still held at the second try, and as `attempt` fails.
    pub(crate) async fn retry_after_turn_change<T, Attempt>(
        &self,
        session_id: SessionId,
        attempt: impl Fn() -> Attempt,
    ) -> Result<T, DriverError>
    where
        Attempt: Future<Output = Result<T, DriverError>>,
    {
        let mark = self.routes.turn_mark(session_id);
        match attempt().await {
            Err(error)
                if is_unavailable_for(
                    &error,
                    ClaudeSessionUnavailableReason::SessionTurnInFlight,
                ) =>
            {
                if !self
                    .routes
                    .when_turn_changed_after(session_id, mark, CLAUDE_REQUEST_DEADLINE)
                    .await
                {
                    return Err(error);
                }
                attempt().await
            }
            done => done,
        }
    }

    /// Recheck permission, memory and process changes while the frame was queued.
    pub(crate) fn accepts_frame(&self, live: &Arc<LiveClaudeSession>) -> bool {
        self.is_live(live)
            && live.inspector_reads.accepts_turn(live)
            && !live.permission_mode.has_unapproved_auto()
            && !live.launch_held.requires_relaunch_before_next_turn()
    }

    /// Recheck the actual account and running model after waiting for permission sends.
    pub(crate) async fn allows_frame(live: &LiveClaudeSession, level: PermissionLevel) -> bool {
        level != PermissionLevel::Reviewed
            || live
                .offers_reviewed(&live.admitted_provider_account_id())
                .await
    }

    /// Confirms the authority of the process that will take this frame. A turn
    /// Claude already started carries the permission it had on arrival.
    pub(crate) async fn confirm_delivery(
        &self,
        live: &Arc<LiveClaudeSession>,
        run_id: RunId,
        delivery: Option<&RunDelivery>,
        authority: ClaudeTurnAuthority<'_>,
    ) -> Result<ExecutionPosture, DriverError> {
        let posture = match &authority {
            ClaudeTurnAuthority::Started(actual) => Some(actual.clone()),
            ClaudeTurnAuthority::Live => lock(&live.settings).execution_posture.clone(),
            ClaudeTurnAuthority::Staged(legs) => legs.execution_posture.clone(),
        }
        .ok_or_else(|| {
            claude_session_unavailable(
                ClaudeSessionUnavailableReason::ExecutionPostureAbsent,
                live.session_id,
                Some(run_id),
            )
        })?;
        // A saved choice or a pre-model-change capability cannot grant Auto
        // on a new frame. Provider-started turns have already been sent.
        if !matches!(authority, ClaudeTurnAuthority::Started(_))
            && !Self::allows_frame(live, posture.permission_level()).await
        {
            return Err(permission_level_not_offered(PermissionLevel::Reviewed).into());
        }
        self.refuse_unless_live(live, run_id)?;
        if let ClaudeTurnAuthority::Staged(legs) = authority {
            if live.admitted_provider_account_id() != legs.payer.id {
                return Err(claude_session_unavailable(
                    ClaudeSessionUnavailableReason::ProviderAccountAmbiguous,
                    live.session_id,
                    Some(run_id),
                )
                .into());
            }
            let settings = lock(&live.settings);
            if settings.execution_posture.as_ref() != Some(&posture)
                || claude_full_model_id(&live.initialize, &settings.running_model) != legs.model
            {
                return Err(claude_session_unavailable(
                    ClaudeSessionUnavailableReason::ExecutionPostureMismatch,
                    live.session_id,
                    Some(run_id),
                )
                .into());
            }
        }
        if (matches!(authority, ClaudeTurnAuthority::Live) && !self.accepts_frame(live))
            || delivery.is_some_and(|delivery| !delivery.confirm(run_id, &posture))
        {
            return Err(claude_session_unavailable(
                ClaudeSessionUnavailableReason::ExecutionPostureMismatch,
                live.session_id,
                Some(run_id),
            )
            .into());
        }
        Ok(posture)
    }

    // Hold the turn through the settings requests and the opening write so a concurrent
    // interrupt can find the run. A write Claude Code may have taken keeps its hold.
    async fn open_turn(
        &self,
        live: &Arc<LiveClaudeSession>,
        run: ClaudeBoundRun,
        text: &OutboundText,
        message_id: String,
        attachment_blocks: Vec<ClaudeUserContentBlock>,
        source: OpeningSource<'_>,
    ) -> Result<ExecutionPosture, DriverError> {
        let command = source.check_command(live, text)?;
        let admission = live.account.admission();
        let ClaudeBoundRun { run_id, binding_id } = run;
        let session_id = live.session_id;
        self.hold_after_claude_code_opening(session_id, || {
            self.routes.hold_turn(
                run_id,
                session_id,
                binding_id.clone(),
                ClaudeTurnOpener::Daemon,
            )
        })
        .await
        .map_err(|_held| {
            DriverError::from(claude_session_unavailable(
                ClaudeSessionUnavailableReason::SessionTurnInFlight,
                session_id,
                Some(run_id),
            ))
        })?;
        // `live` was read before the start's awaits; a transition that took the slot since keeps
        // the turn for the process it brings, never for this run.
        self.refuse_unless_live(live, run_id)?;
        if let Some(servers) = &live.tool_servers {
            servers.refresh_browser_tools();
        }
        live.record_served_binding(binding_id);
        if let OpeningSource::Message(params, _) = &source {
            if let Err(error) = self.apply_turn_settings(live, params).await {
                if self.is_live(live) {
                    self.routes.unbind_run(run_id);
                    self.restarts.start_moves_waiting_for_turn(live);
                }
                return Err(error);
            }
            if let Some(level) = params
                .output_speed_for_turn
                .as_ref()
                .or(params.output_speed.as_ref())
            {
                self.apply_output_speed(live, run_id, level.as_str())
                    .await?;
            }
        }
        let _permissions = hold_claude_permission_sends(session_id).await;
        let delivery = match &source {
            OpeningSource::Message(params, _) => params.delivery.as_ref(),
            OpeningSource::Daemon(delivery, _) | OpeningSource::Narration(_, delivery) => {
                Some(*delivery)
            }
        };
        let sent = self
            .confirm_delivery(live, run_id, delivery, ClaudeTurnAuthority::Live)
            .await
            .inspect_err(|_| {
                self.routes.unbind_run(run_id);
                self.restarts.start_moves_waiting_for_turn(live);
            })?;
        // Armed before the write, so the turn's handshake cannot outrun it; recorded before the
        // write, since Claude Code may report the message taken before the write returns.
        self.handshakes
            .arm_run_output_speed(session_id, &live.provider_session_id, run_id);
        {
            let mut prompts = lock(&self.prompts);
            if let OpeningSource::Message(_, dispatch) = &source {
                prompts.bind_dispatch(session_id, *dispatch);
            }
            prompts.record_written(session_id, run_id, &message_id, false);
            let daemon_opening = match &source {
                OpeningSource::Message(params, _) => {
                    matches!(params.opening.item, RunOpeningItem::Review { .. })
                }
                OpeningSource::Daemon(..) | OpeningSource::Narration(..) => true,
            };
            if daemon_opening {
                prompts.record_daemon_opening(session_id, &message_id);
            }
        }
        let mut frame = compose_claude_user_frame(text, message_id.clone(), attachment_blocks);
        let delivery = delivery.cloned();
        let target = match source {
            OpeningSource::Narration(target, _) => Some(target),
            _ => None,
        };
        let start = self.clone();
        let process = Arc::downgrade(live);
        frame.continuation = Some(ClaudeContinueWrite::new(
            None,
            move || {
                process
                    .upgrade()
                    .is_some_and(|live| start.accepts_frame(&live) && command.allowed(&live))
                    && admission
                        .as_ref()
                        .is_some_and(|(_, payer)| payer.strong_count() > 0)
                    && delivery
                        .as_ref()
                        .is_none_or(|d| d.current(run_id) == d.sent())
                    && start
                        .routes
                        .lead_run_on(session_id)
                        .is_some_and(|lead| lead.run_id == run_id)
                    && target
                        .as_ref()
                        .is_none_or(|target| target.owns_turn(&start, session_id, run_id))
            },
            |_| {},
        ));
        match live.channel.write_user_frame(frame).await {
            ClaudeWriteAttempt::Written => Ok(sent),
            // A write that never left releases the hold now, as a settled turn would, a move
            // parked for the turn starting.
            ClaudeWriteAttempt::Failed {
                delivery: ClaudeWriteDelivery::Unsent,
                cause,
            } => {
                self.handshakes.disarm_run_output_speed(session_id);
                lock(&self.prompts).record_dropped(session_id, &message_id);
                self.routes.unbind_run(run_id);
                self.restarts.start_moves_waiting_for_turn(live);
                Err(ClaudeSessionError::InputUnwritable(cause).into())
            }
            // Bytes that may have been taken can still start the run's turn, whose end releases
            // the hold, so the run stands as started and nothing is resent; the failure is
            // recorded.
            ClaudeWriteAttempt::Failed {
                delivery: ClaudeWriteDelivery::Indeterminate,
                cause,
            } => {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    session_id,
                    "a run's opening words, which Claude Code may still take,",
                    &cause,
                );
                Ok(sent)
            }
        }
    }

    // Sends the run's output-speed level once, before the turn it governs, only when it differs
    // from the level the process took; a refusal runs the turn on the level the process holds. A
    // failed request lets the run's hold go, a move parked for the turn starting.
    async fn apply_output_speed(
        &self,
        live: &Arc<LiveClaudeSession>,
        run_id: RunId,
        level: &str,
    ) -> Result<(), ClaudeSessionError> {
        let session_id = live.session_id;
        let applied = lock(&live.settings).applied_output_speed.clone();
        if applied.as_deref() == Some(resolve_claude_output_speed(level)) {
            return Ok(());
        }
        match apply_claude_output_speed(&*live.channel, session_id, level).await {
            Ok(Some(level)) => {
                lock(&live.settings).applied_output_speed = Some(level.to_owned());
            }
            Ok(None) => {}
            Err(error) => {
                self.routes.unbind_run(run_id);
                self.restarts.start_moves_waiting_for_turn(live);
                return Err(error);
            }
        }
        // A close or rewind during the request retired this process and its routes, so nothing is
        // armed or written on it.
        self.refuse_unless_live(live, run_id)
    }

    /// Whether `live` is its session's live process now, no transition holding the slot.
    pub(crate) fn is_live(&self, live: &Arc<LiveClaudeSession>) -> bool {
        self.slots
            .live_session(live.session_id)
            .is_some_and(|current| Arc::ptr_eq(&current, live))
    }

    /// Lets `run_id`'s hold go and refuses `NoLiveSession` where `live` is no longer its session's
    /// live process.
    pub(crate) fn refuse_unless_live(
        &self,
        live: &Arc<LiveClaudeSession>,
        run_id: RunId,
    ) -> Result<(), ClaudeSessionError> {
        if self.is_live(live) {
            return Ok(());
        }
        self.routes.unbind_run(run_id);
        Err(claude_session_unavailable(
            ClaudeSessionUnavailableReason::NoLiveSession,
            live.session_id,
            Some(run_id),
        ))
    }

    /// The live process of a lead run or of a helper's child run. Fails `NoLiveRun` for a run
    /// apart from its session's process or bound to none.
    pub(crate) fn live_session_for_run(
        &self,
        run_id: RunId,
    ) -> Result<Arc<LiveClaudeSession>, ClaudeSessionError> {
        let session_id = match self.routes.route_of(run_id) {
            Some(ClaudeRunRoute::Lead { session_id, .. }) => Some(session_id),
            Some(ClaudeRunRoute::Child(route)) => Some(route.session_id),
            Some(ClaudeRunRoute::Apart) | None => None,
        };
        session_id
            .and_then(|session_id| self.slots.live_session(session_id))
            .ok_or(ClaudeSessionError::Unavailable {
                reason: ClaudeSessionUnavailableReason::NoLiveRun,
                detail: None,
                session_id,
                run_id: Some(run_id),
            })
    }

    /// The session's live process. Fails `NoLiveSession`.
    pub(crate) fn live_session(
        &self,
        session_id: SessionId,
    ) -> Result<Arc<LiveClaudeSession>, ClaudeSessionError> {
        self.slots.live_session(session_id).ok_or_else(|| {
            claude_session_unavailable(
                ClaudeSessionUnavailableReason::NoLiveSession,
                session_id,
                None,
            )
        })
    }
}

/// The refusal of an operation the session cannot carry out now, for `reason`.
pub(crate) fn claude_session_unavailable(
    reason: ClaudeSessionUnavailableReason,
    session_id: SessionId,
    run_id: Option<RunId>,
) -> ClaudeSessionError {
    ClaudeSessionError::Unavailable {
        reason,
        detail: None,
        session_id: Some(session_id),
        run_id,
    }
}

/// The failure a message's files that cannot be composed answer: a picture Claude Code refuses is
/// the run's refusal, naming the full id of the model the session runs; files that cannot be bound
/// or read, or a model id no refusal can carry, are internal.
pub(crate) fn claude_attachment_failure(
    live: &LiveClaudeSession,
    error: ClaudeAttachmentError,
) -> DriverError {
    error
        .picture_refusal()
        .and_then(|sentence| claude_run_refusal(live, sentence))
        .unwrap_or_else(|| DriverError::Internal(Box::new(error)))
}

// A daemon turn's admission or binding that failed: its refusal as the refusal a client reads by
// its code, and any other failure as internal.
fn daemon_turn_binding_failure(error: DaemonTurnBindingError) -> DriverError {
    match error {
        DaemonTurnBindingError::Refused { refusal, .. } => DriverError::Refused(refusal),
        error @ (DaemonTurnBindingError::NoProviderSession { .. }
        | DaemonTurnBindingError::NotAdmitted { .. }
        | DaemonTurnBindingError::BindingNotRecorded { .. }) => {
            DriverError::Internal(Box::new(error))
        }
    }
}

// The run's refusal in `sentence`, naming the full id of the model the session runs; none for a
// model id no refusal can carry.
fn claude_run_refusal(live: &LiveClaudeSession, sentence: String) -> Option<DriverError> {
    let running_model = lock(&live.settings).running_model.clone();
    let model = FreeFormText::new(claude_full_model_id(&live.initialize, &running_model)).ok()?;
    Some(DriverError::RunRefused(DriverRunRefusal {
        model,
        sentence,
    }))
}

#[cfg(test)]
mod tests;
