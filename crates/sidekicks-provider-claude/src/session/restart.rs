//! A Claude Code process that ended on its own: its runs end through the run engine, then the
//! session resumes after its crash window's next wait, or, once the window fills, the restarts stop
//! and the person is told, until the person's restart or the next send starts it again. Each
//! restart that brings back a session whose turn the crash ended, or whose crash loop stopped it,
//! tells the person. A new provider build relaunches each session the same way, an idle one
//! at once and a busy one when its turn settles or a command's hold on it is let go with no turn
//! of its own. Until a relaunch has composed its start, the ended process's settings are held, so
//! a level or mode moved meanwhile starts with it. A move onto another account relaunches it the
//! same way, on that account, in `account_move`. What an ended process leaves is in
//! `ended_process`, and the resume that brings it back in `relaunch`.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::SystemTime;

use futures::future::join_all;
use serde_json::json;
use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_contracts::session::controls::events::{SessionNotice, SessionNoticePostedPayload};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::crash_window::{CrashOutcome, CrashWindow};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::delivery_dispatch::dispatch_delivery;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::error_causes::{failed_resume_error, session_process_unavailable};
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_provider::driver::session_control::{
    DriverResumeResult, ProviderBuildChange, ResumeSessionParams,
};
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::run::delivery::InboundDelivery;
use sidekicks_provider::run::state_entry::ProviderProcessExit;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::settle_all::settle_all;
use tokio::sync::SetOnce;
use tokio_util::task::AbortOnDropHandle;

use self::account_move::{
    ClaudeSessionAccountMoves, drop_every_waiting_account_move, drop_waiting_account_move,
    take_waiting_account_move,
};
use self::ended_process::{ClaudeEndedConversation, ended_conversation_of};
use self::relaunch::compose_claude_relaunch;
use crate::DESCRIPTOR;
use crate::delivery::claude_delivery_origin;
use crate::run::routes::ClaudeRunRoutes;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::establishment::resume::ClaudeResumedConversation;
use crate::session::establishment::{ClaudeResumeAnswer, ClaudeSessionEstablishment};
use crate::session::slots::{
    ClaudeCloseStart, ClaudeSessionSlots, ClaudeSlotClose, ClaudeSlotReading,
};
use crate::session::state::{ClaudeLiveSettings, ClaudeSlotSettled, LiveClaudeSession};
use crate::session::waiting_changes::ClaudeWaitingChanges;

pub(crate) mod account_move;
pub(crate) mod ended_process;

pub(crate) mod relaunch;

// Every session's crash window and the sessions the driver brings back itself.
#[derive(Default)]
struct ClaudeRestartTable {
    crash_windows: HashMap<SessionId, CrashWindow>,
    restarting: HashMap<SessionId, ClaudeRestartStage>,
    // The build each busy session moves to when its turn settles or a command's hold on it is let
    // go with no turn of its own.
    pending_build_moves: HashMap<SessionId, ProviderBuildChange>,
    // The moves of each session onto another account: its relaunch onto one, and the move that
    // waits for its turn to settle, for a command's hold on it to be let go with no turn of its
    // own, or for that relaunch to end.
    pending_account_moves: HashMap<SessionId, ClaudeSessionAccountMoves>,
    // The conversation each session's last ended process wrote, until the session closes.
    ended_conversations: HashMap<SessionId, ClaudeEndedConversation>,
    // The sessions whose crash loop stopped the restarts, until a restart brings one back.
    crash_looped: HashSet<SessionId>,
    // The sessions whose running turn a crash ended, until a restart brings one back.
    turn_ended_by_crash: HashSet<SessionId>,
    // Set once the daemon stops: from then on no session is started again.
    is_stopped: bool,
}

// Where a session the driver brings back itself stands.
enum ClaudeRestartStage {
    // Its process ended and no relaunch has composed its start: the ended process's settings,
    // which the relaunch composes from, the crash window's wait once one is set, and the cell set
    // once the stage goes.
    Held {
        ended: Arc<LiveClaudeSession>,
        wait: Option<AbortOnDropHandle<()>>,
        left: ClaudeHeldStageLeft,
    },
    // A relaunch composed its start and brings the process up; set once it is done.
    Relaunching {
        settled: ClaudeSlotSettled,
    },
}

/// Where a session's process stands for a control that moves its level or mode.
pub(crate) enum ClaudeSessionStanding {
    /// A process serves the session.
    Live(Arc<LiveClaudeSession>),
    /// The process ended and the driver brings it back from `ended`'s settings, which a move
    /// writes; `left` is set once the restart composed its start or was dropped.
    Held {
        /// The ended process, whose settings the relaunch composes from.
        ended: Arc<LiveClaudeSession>,
        /// Set once the session is no longer held.
        left: ClaudeSlotSettled,
    },
    /// A process comes up without the daemon's open; the move waits for this, then looks again.
    Settling(ClaudeSlotSettled),
    /// No process serves the session and none comes back until the daemon opens it.
    Down,
}

// The cell of a held restart, set when the stage goes: replaced by its relaunch, or dropped by a
// restart the person or a send makes, a close or the daemon's stop.
struct ClaudeHeldStageLeft(ClaudeSlotSettled);

/// Every Claude Code session's restarts after an exit, and its moves to a new build.
pub(crate) struct ClaudeSessionRestarts {
    slots: ClaudeSessionSlots,
    routes: Arc<ClaudeRunRoutes>,
    engine: Arc<dyn RunHost>,
    dispatch: Arc<dyn InboundDispatch>,
    establishment: Weak<ClaudeSessionEstablishment>,
    /// The daemon's ports, the queue's listeners among them.
    pub(crate) ports: Arc<DriverPorts>,
    waiting_changes: Arc<ClaudeWaitingChanges>,
    table: Mutex<ClaudeRestartTable>,
}

/// A relaunch marked as its session's stage; dropping it takes the mark out and settles whoever
/// waits for the relaunch.
pub(crate) struct ClaudeRelaunchMark<'restarts> {
    restarts: &'restarts ClaudeSessionRestarts,
    session_id: SessionId,
    settled: ClaudeSlotSettled,
}

impl ClaudeSessionRestarts {
    /// The restarts of every session's slot, which they make here, resumed through
    /// `establishment`, which holds them: a rewind's predecessor that exited while its fork came up
    /// takes the exit path once the fork fails.
    pub(crate) fn new(
        routes: Arc<ClaudeRunRoutes>,
        engine: Arc<dyn RunHost>,
        dispatch: Arc<dyn InboundDispatch>,
        establishment: Weak<ClaudeSessionEstablishment>,
        ports: Arc<DriverPorts>,
        waiting_changes: Arc<ClaudeWaitingChanges>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|restarts: &Weak<Self>| {
            let restarts = restarts.clone();
            let slots = ClaudeSessionSlots::new(Arc::new(move |predecessor| {
                let Some(restarts) = restarts.upgrade() else {
                    return;
                };
                let exit = predecessor
                    .process_exit
                    .get()
                    .expect("a predecessor's exit is set before its slot records it")
                    .clone();
                tokio::spawn(async move { restarts.process_exited(predecessor, exit).await });
            }));
            Self {
                slots,
                routes,
                engine,
                dispatch,
                establishment,
                ports,
                waiting_changes,
                table: Mutex::new(ClaudeRestartTable::default()),
            }
        })
    }

    /// Every session's slot.
    pub(crate) fn slots(&self) -> &ClaudeSessionSlots {
        &self.slots
    }

    /// The changes each session's process has not taken, as its record shows them.
    pub(crate) fn waiting_changes(&self) -> &ClaudeWaitingChanges {
        &self.waiting_changes
    }

    /// Takes `live`'s process, which ended on its own while its slot held it, the slot already
    /// released so no run starts on it: each run it held ends on `exit`, its held presses are let
    /// go, and the session restarts after its window's wait or stops restarting. `exit` is `None`
    /// for an end no wait read.
    pub(crate) async fn process_exited(
        self: &Arc<Self>,
        live: Arc<LiveClaudeSession>,
        exit: Option<ProcessExit>,
    ) {
        let session_id = live.session_id;
        let runs = self.routes.bound_runs_on(session_id);
        // Decided before anything awaits, so a read of the session's state from here on, the
        // queue's on hearing the process gone among them, sees whether it comes back.
        let outcome = {
            let mut table = lock(&self.table);
            // The restart resumes on the build installed now, so a move that waited is done; every
            // waiting account move fails, its session no longer running.
            table.pending_build_moves.remove(&session_id);
            drop_waiting_account_move(&mut table, session_id);
            table
                .ended_conversations
                .insert(session_id, ended_conversation_of(&live));
            if table.is_stopped {
                None
            } else {
                let outcome = table
                    .crash_windows
                    .entry(session_id)
                    .or_insert_with(CrashWindow::provider)
                    .record_crash(SystemTime::now());
                if !runs.is_empty() {
                    table.turn_ended_by_crash.insert(session_id);
                }
                if matches!(outcome, CrashOutcome::CrashLoop) {
                    table.crash_looped.insert(session_id);
                }
                if matches!(outcome, CrashOutcome::RestartAfter(_)) {
                    // Held from the exit on, so a move while its runs end reaches the restart.
                    table.restarting.insert(
                        session_id,
                        ClaudeRestartStage::Held {
                            ended: Arc::clone(&live),
                            wait: None,
                            left: ClaudeHeldStageLeft(Arc::new(SetOnce::new())),
                        },
                    );
                }
                Some(outcome)
            }
        };
        self.routes.retire_run_routes(session_id);
        self.routes.retire_child_routes(session_id);
        for run in &runs {
            // Forgotten first with the helpers beneath it, so nothing is delivered to it after.
            self.routes.forget_run(run.run_id);
            let process_exit = ProviderProcessExit {
                provider: DESCRIPTOR.provider_id(),
                exit: exit.clone(),
            };
            if let Err(error) = self
                .engine
                .end_turn_on_process_exit(run.run_id, process_exit)
                .await
            {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    session_id,
                    "the run end of a process that exited",
                    &*error,
                );
            }
        }
        live.release_served_presses(&self.ports.reviewer_denials);
        self.report_gone(session_id);
        match outcome {
            None => {}
            Some(CrashOutcome::CrashLoop) => {
                self.report_crash_loop(session_id, exit.as_ref()).await;
            }
            Some(CrashOutcome::RestartAfter(wait)) => {
                // Spawned under the lock its wait is kept under, so the wait cannot end before it
                // is kept.
                let mut table = lock(&self.table);
                let Some(ClaudeRestartStage::Held {
                    ended,
                    wait: kept_wait,
                    ..
                }) = table.restarting.get_mut(&session_id)
                else {
                    // A restart by the person or a send, a close or the daemon's stop took it.
                    return;
                };
                if !Arc::ptr_eq(ended, &live) {
                    return;
                }
                let restarts = Arc::clone(self);
                let pending = tokio::spawn(async move {
                    tokio::time::sleep(wait).await;
                    restarts.restart(live).await;
                });
                *kept_wait = Some(AbortOnDropHandle::new(pending));
            }
        }
    }

    /// Forgets the session's crashes, so the next counts from the first, and drops a restart still
    /// waiting; the restart the person or the next send makes. A crash loop's mark stays until the
    /// restart brings the session back.
    pub(crate) fn clear_crash_window(&self, session_id: SessionId) {
        let mut table = lock(&self.table);
        if matches!(
            table.restarting.get(&session_id),
            Some(ClaudeRestartStage::Held { .. })
        ) {
            table.restarting.remove(&session_id);
        }
        if let Some(window) = table.crash_windows.get_mut(&session_id) {
            window.clear();
        }
    }

    /// Forgets a closed session's crash window and anything it had waiting.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        let mut table = lock(&self.table);
        table.restarting.remove(&session_id);
        table.crash_windows.remove(&session_id);
        table.pending_build_moves.remove(&session_id);
        drop_waiting_account_move(&mut table, session_id);
        table.ended_conversations.remove(&session_id);
        table.crash_looped.remove(&session_id);
        table.turn_ended_by_crash.remove(&session_id);
    }

    /// Whether the session's crash loop stopped its restarts and no restart has brought it back.
    pub(crate) fn is_crash_looped(&self, session_id: SessionId) -> bool {
        lock(&self.table).crash_looped.contains(&session_id)
    }

    /// Drops the session's crash loop and crash-ended turn marks once a resume other than a
    /// restart brings a process up for it, so that process reads live and owes no restart notice,
    /// or once a restart fails for a cause other than its process ending.
    pub(crate) fn forget_crash_marks(&self, session_id: SessionId) {
        let mut table = lock(&self.table);
        table.crash_looped.remove(&session_id);
        table.turn_ended_by_crash.remove(&session_id);
    }

    /// The conversation the session's last ended process wrote; `None` before any ended.
    pub(crate) fn ended_conversation(
        &self,
        session_id: SessionId,
    ) -> Option<ClaudeEndedConversation> {
        lock(&self.table)
            .ended_conversations
            .get(&session_id)
            .cloned()
    }

    /// Relaunches `session_id`'s live process before a turn that starts on it where the relaunch
    /// its launch owes the session is due, no turn and no background work running; while
    /// background work runs the turn goes ahead under the held values, unless the relaunch is
    /// owed before the next turn. Answers whether it relaunched; fails as
    /// [`Self::relaunch_for_start_change`].
    pub(crate) async fn relaunch_owed_before_turn(
        &self,
        session_id: SessionId,
    ) -> Result<bool, DriverError> {
        let Some(live) = self.slots.live_session(session_id) else {
            return Ok(false);
        };
        if !self.take_due_relaunch(&live) {
            return Ok(false);
        }
        self.relaunch_for_start_change(&live).await?;
        Ok(true)
    }

    /// Starts the relaunch `live`'s launch owes the session where it is due now, no turn and no
    /// background work running. Called where such a moment comes: a change to the session's rules
    /// or level, a turn's hold let go, and each frame read, which may end the last background work.
    pub(crate) fn start_owed_relaunch(self: &Arc<Self>, live: &Arc<LiveClaudeSession>) {
        if !self.take_due_relaunch(live) {
            return;
        }
        let (restarts, live) = (Arc::clone(self), Arc::clone(live));
        tokio::spawn(async move {
            if let Err(error) = restarts.relaunch_for_start_change(&live).await {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    live.session_id,
                    "the relaunch a value held from its launch owed",
                    &error,
                );
            }
        });
    }

    /// Relaunches `live`'s process before a turn that needs a start value changed which the
    /// process cannot change itself, a step bound or a value held from its launch, on the same
    /// conversation and binding. Does nothing once the process is no longer the session's; fails
    /// with the resume's failure, which the session directory records too.
    pub(crate) async fn relaunch_for_start_change(
        &self,
        live: &Arc<LiveClaudeSession>,
    ) -> Result<(), DriverError> {
        let session_id = live.session_id;
        // The runs keep their binding, so the session directory records no new one.
        let Some(ClaudeResumeAnswer { result, .. }) = self.relaunch(live, false).await else {
            return Ok(());
        };
        let DriverResumeResult::Failed {
            failure,
            provider_failure_detail,
            ..
        } = &result
        else {
            return Ok(());
        };
        self.report_gone(session_id);
        let failure = failed_resume_error(failure, provider_failure_detail.as_ref());
        if let Err(error) = self.report_relaunch(session_id, result).await {
            record_unheard_claude_failure(
                DriverDiagnosticKind::ProcessReportFailed,
                session_id,
                "the record of a failed relaunch",
                &error,
            );
        }
        Err(failure)
    }

    /// Drops every restart and build move still waiting and starts none from here, as the daemon
    /// stops.
    pub(crate) fn stop(&self) {
        let mut table = lock(&self.table);
        table.is_stopped = true;
        table
            .restarting
            .retain(|_, stage| matches!(stage, ClaudeRestartStage::Relaunching { .. }));
        table.pending_build_moves.clear();
        drop_every_waiting_account_move(&mut table);
    }

    /// Whether the daemon stops, so a process ending now was ended by the stop.
    pub(crate) fn is_stopped(&self) -> bool {
        lock(&self.table).is_stopped
    }

    /// Waits until the session's process no longer comes back on its own: a restart held for its
    /// crash window's wait, a relaunch or a bring-up in flight each waited out. Answers once the
    /// process is live; fails `provider.unavailable` once none serves the session.
    pub(crate) async fn settle(&self, session_id: SessionId) -> Result<(), DriverError> {
        loop {
            match self.standing(session_id) {
                ClaudeSessionStanding::Live(_) => return Ok(()),
                ClaudeSessionStanding::Down => {
                    return Err(DriverError::from(session_process_unavailable(session_id)));
                }
                ClaudeSessionStanding::Held { left, .. } => {
                    left.wait().await;
                }
                ClaudeSessionStanding::Settling(settled) => {
                    settled.wait().await;
                }
            }
        }
    }

    /// Where the session's process stands: live, held by a restart that has not composed its
    /// start, coming up without the daemon's open (a relaunch, or a fork that replaces it), or
    /// down. A read of what the driver holds.
    pub(crate) fn standing(&self, session_id: SessionId) -> ClaudeSessionStanding {
        match lock(&self.table).restarting.get(&session_id) {
            Some(ClaudeRestartStage::Held { ended, left, .. }) => {
                return ClaudeSessionStanding::Held {
                    ended: Arc::clone(ended),
                    left: Arc::clone(&left.0),
                };
            }
            Some(ClaudeRestartStage::Relaunching { settled }) => {
                return ClaudeSessionStanding::Settling(Arc::clone(settled));
            }
            None => {}
        }
        if let Some(live) = self.slots.live_session(session_id) {
            return ClaudeSessionStanding::Live(live);
        }
        match self.slots.read_slot(session_id) {
            ClaudeSlotReading::Establishing(settled) => ClaudeSessionStanding::Settling(settled),
            ClaudeSlotReading::Empty
            | ClaudeSlotReading::Resting(_)
            | ClaudeSlotReading::Process => ClaudeSessionStanding::Down,
        }
    }

    /// Writes `write` into the settings `ended`'s restart composes its start from, while they are
    /// still held for it; `false` once the relaunch composed it or the session left the restart.
    pub(crate) fn write_held_settings(
        &self,
        ended: &Arc<LiveClaudeSession>,
        write: impl FnOnce(&mut ClaudeLiveSettings),
    ) -> bool {
        // Written under the table's lock, which the relaunch takes before it composes.
        let table = lock(&self.table);
        let is_held = matches!(
            table.restarting.get(&ended.session_id),
            Some(ClaudeRestartStage::Held { ended: held, .. }) if Arc::ptr_eq(held, ended)
        );
        if is_held {
            write(&mut lock(&ended.settings));
        }
        is_held
    }

    /// Moves every live session onto the build that replaced the running one: an idle one at once,
    /// a busy one when its turn settles or a command's hold on it is let go with no turn of its
    /// own, each told with a `providerUpdated` notice. The idle ones move together, so one that
    /// fails strands none of the rest; fails with every failure once all have moved.
    pub(crate) async fn move_to_provider_build(
        self: &Arc<Self>,
        change: &ProviderBuildChange,
    ) -> Result<(), DriverError> {
        let mut idle = Vec::new();
        for live in self.slots.live_sessions() {
            // Read under the table's lock, which the start of a parked move takes, so a move
            // parked as the turn is let go is taken then.
            let mut table = lock(&self.table);
            if self.routes.is_turn_held(live.session_id) {
                table
                    .pending_build_moves
                    .insert(live.session_id, change.clone());
            } else {
                idle.push(live);
            }
        }
        let moves = join_all(idle.iter().map(|live| self.move_to_build(live, change))).await;
        settle_all(moves, "moving Claude Code sessions to the new build")
            .map(drop)
            .map_err(|failures| DriverError::Internal(Box::new(failures)))
    }

    /// Starts the account move or build move parked for `live`'s turn where nothing holds that
    /// turn now, as after its turn settled or after a command's hold was let go with no turn of
    /// its own, the account move's relaunch landing on the build installed now too, and with
    /// neither the relaunch its launch owes where it is due; a turn still held keeps them parked
    /// for its own release.
    pub(crate) fn start_moves_waiting_for_turn(self: &Arc<Self>, live: &Arc<LiveClaudeSession>) {
        let session_id = live.session_id;
        let (is_account_move, build_change) = {
            // Read under the table's lock, as a move asked meanwhile reads it, so each move either
            // parks for a turn still held or goes now.
            let mut table = lock(&self.table);
            if self.routes.is_turn_held(session_id) {
                return;
            }
            if take_waiting_account_move(&mut table, session_id) {
                (true, None)
            } else {
                (false, table.pending_build_moves.remove(&session_id))
            }
        };
        if is_account_move {
            self.spawn_account_relaunches(session_id);
            return;
        }
        let Some(change) = build_change else {
            self.start_owed_relaunch(live);
            return;
        };
        let (restarts, live) = (Arc::clone(self), Arc::clone(live));
        tokio::spawn(async move {
            if let Err(error) = restarts.move_to_build(&live, &change).await {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    live.session_id,
                    "the move to a new provider build",
                    &error,
                );
            }
        });
    }

    /// Records that the session's process runs again, and tells the person once where a crash
    /// ended its running turn or its crash loop stopped it. A resume a live process answered
    /// reports nothing, since what brought that process up reported it.
    pub(crate) async fn report_restarted(&self, session_id: SessionId) {
        emit_driver_diagnostic(&DriverDiagnosticRecord {
            provider: DESCRIPTOR.provider_id(),
            provider_account_id: None,
            kind: DriverDiagnosticKind::ProviderRestarted,
            raw_wire_type: None,
            disposition_reason: "the Claude Code process was started again".to_owned(),
            details: [("sessionId".to_owned(), json!(session_id))]
                .into_iter()
                .collect(),
        });
        let is_owed = {
            let mut table = lock(&self.table);
            let was_crash_looped = table.crash_looped.remove(&session_id);
            table.turn_ended_by_crash.remove(&session_id) || was_crash_looped
        };
        if is_owed {
            self.post_notice(
                session_id,
                SessionNotice::ProviderRestarted {
                    session_id,
                    provider: DESCRIPTOR.provider_id(),
                },
            )
            .await;
        }
    }

    // Ends the process the way a close does and resumes its conversation on the new build.
    async fn move_to_build(
        &self,
        live: &Arc<LiveClaudeSession>,
        change: &ProviderBuildChange,
    ) -> Result<(), DriverError> {
        let session_id = live.session_id;
        lock(&self.table).pending_build_moves.remove(&session_id);
        let Some(answer) = self.relaunch(live, true).await else {
            return Ok(());
        };
        let is_resumed = matches!(answer.result, DriverResumeResult::Resumed { .. });
        if !is_resumed {
            self.report_gone(session_id);
        }
        self.record_relaunch(session_id, answer).await?;
        if is_resumed {
            self.post_build_update(session_id, change).await;
        }
        Ok(())
    }

    // Tells the person the session's process now runs on `change`'s new build.
    async fn post_build_update(&self, session_id: SessionId, change: &ProviderBuildChange) {
        if let (Ok(from_version), Ok(to_version)) = (
            FreeFormText::new(change.from_version.clone()),
            FreeFormText::new(change.to_version.clone()),
        ) {
            self.post_notice(
                session_id,
                SessionNotice::ProviderUpdated {
                    session_id,
                    provider: DESCRIPTOR.provider_id(),
                    from_version,
                    to_version,
                },
            )
            .await;
        }
    }

    /// Starts `live`'s stop for the idle sleep and answers the resume that wakes it, which brings
    /// its conversation back on the same account, folder, settings and level; `None`, with nothing
    /// stopped, once the process is no longer the session's, the daemon stops, or the model it
    /// runs on has no name a resume carries.
    pub(crate) fn begin_sleep(
        &self,
        live: &Arc<LiveClaudeSession>,
    ) -> Option<(ClaudeSlotClose, ResumeSessionParams)> {
        let resume = compose_claude_relaunch(live)?;
        Some((self.begin_own_close(live)?, resume))
    }

    /// Ends the process a sleep's `close` holds the way a close does, keeping its conversation:
    /// its input closes, so Claude Code finishes writing it, and it settles once it exited.
    pub(crate) async fn finish_sleep(&self, close: ClaudeSlotClose, live: &LiveClaudeSession) {
        self.retire_keeping_conversation(close, live).await;
    }

    // Ends `live`'s process the way a close does and resumes its conversation, under a binding the
    // session directory opens first where `is_recorded`, since it records it; `None`, with
    // nothing ended, once the process is no longer the session's or the daemon stops.
    async fn relaunch(
        &self,
        live: &Arc<LiveClaudeSession>,
        is_recorded: bool,
    ) -> Option<ClaudeResumeAnswer> {
        let (_relaunching, relaunch) = self.retire_for_relaunch(live).await?;
        Some(
            self.resume(relaunch, is_recorded, ClaudeResumedConversation::Kept)
                .await,
        )
    }

    // Ends `live`'s process the way a close does, its conversation kept, and answers the resume
    // composed from it, beside the mark that holds the session relaunching until it drops; `None`,
    // with nothing ended, once the process is no longer the session's or the daemon stops.
    async fn retire_for_relaunch(
        &self,
        live: &Arc<LiveClaudeSession>,
    ) -> Option<(ClaudeRelaunchMark<'_>, Option<ResumeSessionParams>)> {
        let close = self.begin_own_close(live)?;
        let relaunching = self.mark_relaunching(live.session_id);
        let relaunch = compose_claude_relaunch(live);
        self.retire_keeping_conversation(close, live).await;
        Some((relaunching, relaunch))
    }

    /// Stops `live`'s process, whose resume ran another conversation, while it is still the
    /// session's: off the session's task, whose end the close waits on, ending the turn it runs at
    /// once rather than at the close's deadline, and never restarted, since resuming the same
    /// conversation again would be answered the same way.
    pub(crate) fn close_other_conversation(self: &Arc<Self>, live: &Arc<LiveClaudeSession>) {
        let Some(close) = self.slots.begin_close_of(live) else {
            return;
        };
        let restarts = Arc::clone(self);
        tokio::spawn(async move {
            close
                .retire_terminated_for_bring_up(&restarts.routes, &restarts.ports)
                .await;
        });
    }

    /// Takes `live`'s slot for a close that keeps its conversation; `None` once the process is no
    /// longer the session's or the daemon stops.
    pub(crate) fn begin_own_close(&self, live: &Arc<LiveClaudeSession>) -> Option<ClaudeSlotClose> {
        let is_own = self
            .slots
            .live_session(live.session_id)
            .is_some_and(|held| Arc::ptr_eq(&held.channel, &live.channel));
        if lock(&self.table).is_stopped || !is_own {
            return None;
        }
        match self.slots.begin_close(live.session_id) {
            ClaudeCloseStart::Closing(close) => Some(close),
            // A create, resume or close took the session first and owns it now.
            ClaudeCloseStart::Empty | ClaudeCloseStart::Wait(_) | ClaudeCloseStart::Resting(_) => {
                None
            }
        }
    }

    // Ends the process `close` holds, its conversation kept where a later read finds its file.
    async fn retire_keeping_conversation(&self, close: ClaudeSlotClose, live: &LiveClaudeSession) {
        self.keep_ended_conversation(live);
        close.retire_for_bring_up(&self.routes, &self.ports).await;
    }

    /// Keeps the conversation `live`'s process wrote, which it is about to stop, where a later read
    /// finds its file.
    pub(crate) fn keep_ended_conversation(&self, live: &LiveClaudeSession) {
        lock(&self.table)
            .ended_conversations
            .insert(live.session_id, ended_conversation_of(live));
    }

    // The wait passed: the session resumes from the settings held for it unless a create, resume
    // or close reached it meanwhile; work on its conversation at rest is waited out first.
    async fn restart(&self, live: Arc<LiveClaudeSession>) {
        let session_id = live.session_id;
        // Its own wait is taken out with its stage and kept to the end, so dropping it aborts
        // nothing of this restart.
        let (_own_wait, relaunching) = loop {
            let resting = {
                let mut table = lock(&self.table);
                let (wait, left) = match table.restarting.remove(&session_id) {
                    Some(ClaudeRestartStage::Held {
                        ended, wait, left, ..
                    }) if Arc::ptr_eq(&ended, &live) => (wait, left),
                    Some(stage) => {
                        table.restarting.insert(session_id, stage);
                        return;
                    }
                    None => return,
                };
                if table.is_stopped {
                    return;
                }
                // One read of the slot, so work at rest taken after it cannot cost the relaunch.
                match self.slots.read_slot(session_id) {
                    ClaudeSlotReading::Empty => {
                        let relaunching = self.mark_relaunching_in(&mut table, session_id);
                        // Whoever waited on the held stage now waits on the relaunch.
                        drop(left);
                        break (wait, relaunching);
                    }
                    ClaudeSlotReading::Resting(resting) => {
                        // Held again meanwhile, so a close or the daemon's stop still drops it.
                        table.restarting.insert(
                            session_id,
                            ClaudeRestartStage::Held {
                                ended: Arc::clone(&live),
                                wait,
                                left,
                            },
                        );
                        resting
                    }
                    ClaudeSlotReading::Establishing(_) | ClaudeSlotReading::Process => return,
                }
            };
            resting.wait().await;
        };
        let answer = self
            .resume(
                compose_claude_relaunch(&live),
                true,
                ClaudeResumedConversation::Kept,
            )
            .await;
        let is_resumed = matches!(answer.result, DriverResumeResult::Resumed { .. });
        if !is_resumed {
            // Let go first, so the session reads down once the relaunch failed.
            drop(relaunching);
            self.report_gone(session_id);
        }
        if let Err(error) = self.record_relaunch(session_id, answer).await {
            record_unheard_claude_failure(
                DriverDiagnosticKind::ProcessReportFailed,
                session_id,
                "the record of a restart",
                &error,
            );
            return;
        }
        if is_resumed {
            self.report_restarted(session_id).await;
        }
    }

    /// Tells the queue the session's process is gone: at an exit, and once a relaunch failed, after
    /// which the session stands down and its next run opens it again.
    pub(crate) fn report_gone(&self, session_id: SessionId) {
        if let Some(process_gone) = self.ports.process_gone.port() {
            process_gone.process_gone(session_id);
        }
    }

    // Reports the crash loop with how its last process ended, `exit`, or, where no wait read
    // that end, that it was unread.
    async fn report_crash_loop(&self, session_id: SessionId, exit: Option<&ProcessExit>) {
        let (exit_code, signal, silent_seconds) = match exit {
            Some(ProcessExit::Code(ended)) => (Some(ended.exit_code), None, None),
            Some(ProcessExit::Signal(ended)) => (None, Some(ended.signal.clone()), None),
            Some(ProcessExit::Silent(ended)) => (None, None, Some(ended.silent_seconds)),
            None => (None, None, None),
        };
        let is_end_unread = exit.is_none().then_some(true);
        let ending = match (&exit_code, &signal, &silent_seconds) {
            (Some(code), _, _) => ("exitCode".to_owned(), json!(code)),
            (None, None, Some(seconds)) => ("silentSeconds".to_owned(), json!(seconds)),
            (None, Some(signal), _) => ("signal".to_owned(), json!(signal)),
            (None, None, None) => ("isEndUnread".to_owned(), json!(true)),
        };
        emit_driver_diagnostic(&DriverDiagnosticRecord {
            provider: DESCRIPTOR.provider_id(),
            provider_account_id: None,
            kind: DriverDiagnosticKind::ProviderCrashLoop,
            raw_wire_type: None,
            disposition_reason:
                "the Claude Code process ended on its own too often to restart again".to_owned(),
            details: [("sessionId".to_owned(), json!(session_id)), ending]
                .into_iter()
                .collect(),
        });
        self.post_notice(
            session_id,
            SessionNotice::ProviderCrashLoop {
                session_id,
                provider: DESCRIPTOR.provider_id(),
                exit_code,
                signal,
                silent_seconds,
                start_failure: None,
                is_end_unread,
            },
        )
        .await;
    }

    // Posts `notice` on the session; the process that would order it among its rows is gone.
    async fn post_notice(&self, session_id: SessionId, notice: SessionNotice) {
        let delivery = InboundDelivery::SessionNotice {
            session_id,
            notice: SessionNoticePostedPayload::Notice(notice),
        };
        drop(
            dispatch_delivery(
                &*self.dispatch,
                claude_delivery_origin(None, None),
                delivery,
            )
            .await,
        );
    }
}

impl Drop for ClaudeHeldStageLeft {
    fn drop(&mut self) {
        drop(self.0.set(()));
    }
}

impl Drop for ClaudeRelaunchMark<'_> {
    fn drop(&mut self) {
        {
            let mut table = lock(&self.restarts.table);
            let is_own = matches!(
                table.restarting.get(&self.session_id),
                Some(ClaudeRestartStage::Relaunching { settled })
                    if Arc::ptr_eq(settled, &self.settled)
            );
            if is_own {
                table.restarting.remove(&self.session_id);
            }
        }
        drop(self.settled.set(()));
    }
}

impl ClaudeSessionRestarts {
    // Takes the relaunch `live`'s launch owes where it is due: never while a turn runs, and while
    // the process's background work runs only where it is owed before the next turn.
    fn take_due_relaunch(&self, live: &LiveClaudeSession) -> bool {
        live.launch_held.take_due(
            || self.routes.is_turn_held(live.session_id),
            || {
                self.establishment
                    .upgrade()
                    .and_then(|establishment| establishment.streams.get(live.session_id))
                    .is_some_and(|stream| stream.has_background_work())
            },
        )
    }

    /// Marks the session relaunching until the mark drops.
    pub(crate) fn mark_relaunching(&self, session_id: SessionId) -> ClaudeRelaunchMark<'_> {
        self.mark_relaunching_in(&mut lock(&self.table), session_id)
    }

    // Marks the session relaunching in `table`, which the caller holds locked.
    fn mark_relaunching_in(
        &self,
        table: &mut ClaudeRestartTable,
        session_id: SessionId,
    ) -> ClaudeRelaunchMark<'_> {
        let settled: ClaudeSlotSettled = Arc::new(SetOnce::new());
        table.restarting.insert(
            session_id,
            ClaudeRestartStage::Relaunching {
                settled: Arc::clone(&settled),
            },
        );
        ClaudeRelaunchMark {
            restarts: self,
            session_id,
            settled,
        }
    }
}
