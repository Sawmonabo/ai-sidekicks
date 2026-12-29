//! Runs whose end the daemon writes itself: a choice's refusal end the dialogs settled, or the
//! interrupt an intervention is about to send, whose end comes from the interrupt's answer. The
//! turn end Claude Code then sends is no second end: it is held while the daemon's end is not
//! certain, dropped once the daemon's end lands, delivered as Claude Code sent it when the daemon's
//! end did not happen, and delivered `interrupted` once Claude Code answered the interrupt. A mark
//! is made at once under the session's readings, so a `result` already queued sees it; a
//! settlement from off the session's task is queued, so it keeps its place among the frames. A run
//! whose turn did not fit the window ends once, with the failure the stream kept for it, as the cut
//! of that turn is answered, a turn end held for an interrupt Claude Code then answered included.

use std::sync::Arc;

use futures::FutureExt;
use futures::future::{BoxFuture, ready};
use sidekicks_contracts::run::failure_cause::TooLongTurnCutFailure;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::run::delivery::{InboundDelivery, InboundOutcome};
use sidekicks_provider::run::state_entry::{RunStateEntry, RunStateReport};
use sidekicks_provider::run::turn_end::TurnOutcome;
use tokio::sync::oneshot;

use super::{ClaudeDeliveryStream, ClaudeSessionStream, ClaudeSessionStreams};
use crate::delivery::dialogs::ClaudeDialogPorts;
use crate::delivery::run_readings::{
    ClaudeEndedAs, ClaudeMessageKey, ClaudeStreamSession, ClaudeTooLongRun, ClaudeTurnEndDelivery,
};
use crate::delivery::turn_end::ClaudeTurnEnd;
use crate::run::routes::{ClaudeRunRoute, ClaudeRunRoutes};
use crate::session::arrivals::{ClaudeOwnDelivery, ClaudeSessionArrival, deliver_in_session_order};

/// A run whose end the daemon writes itself, and the turn end held back until that end is certain.
#[derive(Debug)]
pub(crate) struct ClaudeDaemonEndedRun {
    /// Whether an interrupt the daemon sent on the run's turn writes the end from its answer.
    pub(crate) is_for_interrupt: bool,
    /// Whether the daemon's end is certain.
    pub(crate) is_confirmed: bool,
    /// The turn end Claude Code sent while the daemon's end was not certain.
    pub(crate) held: Option<ClaudeTurnEndDelivery>,
    /// Whether the run holds the session's turn into the one Claude Code starts with the steers it
    /// kept, decided as the held end arrived.
    pub(crate) is_carried: bool,
}

/// How the daemon's own end of a run settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeDaemonEndSettlement {
    /// It landed: a held turn end is dropped.
    Confirmed,
    /// It did not happen, or the interrupt never reached Claude Code: a held turn end is
    /// delivered as Claude Code sent it.
    Released,
    /// Claude Code answered the interrupt: the turn end, held or still coming, is delivered
    /// `interrupted`, but for a held turn too long for the window, which is cut and fails.
    Interrupted,
}

/// The ports the session's dialogs deliver through, each delivery in its session's order; the
/// daemon-end marks and settlements are the stream's.
pub(crate) struct ClaudeStreamDialogPorts {
    dispatch: Arc<dyn InboundDispatch>,
    routes: Arc<ClaudeRunRoutes>,
    streams: Arc<ClaudeSessionStreams>,
}

impl ClaudeStreamSession {
    /// Marks `run_id`'s end as the daemon's: `is_confirmed` when nothing will confirm or release
    /// it, `is_for_interrupt` when an interrupt's answer writes it; a mark already made takes the
    /// confirmation.
    pub(crate) fn mark_daemon_end(
        &mut self,
        run_id: RunId,
        is_confirmed: bool,
        is_for_interrupt: bool,
    ) {
        self.daemon_ended
            .entry(run_id)
            .and_modify(|marked| marked.is_confirmed |= is_confirmed)
            .or_insert(ClaudeDaemonEndedRun {
                is_for_interrupt,
                is_confirmed,
                held: None,
                is_carried: false,
            });
    }

    /// Holds a turn end of a marked run until the daemon's end settles; a turn too long for the
    /// window already held stays, since it is the run's one end should the interrupt be answered.
    pub(crate) fn hold_daemon_turn_end(
        &mut self,
        run_id: RunId,
        delivery: ClaudeTurnEndDelivery,
        is_carried: bool,
    ) {
        if let Some(marked) = self.daemon_ended.get_mut(&run_id)
            && marked
                .held
                .as_ref()
                .is_none_or(|held| held.end.too_long_message().is_none())
        {
            marked.held = Some(delivery);
            marked.is_carried = is_carried;
        }
    }

    /// The turn's end of a run whose daemon end is already certain: the mark goes and the run's
    /// readings settle; nothing is delivered.
    pub(crate) fn settle_confirmed_daemon_end(
        &mut self,
        routes: &ClaudeRunRoutes,
        run_id: RunId,
        ended: ClaudeEndedAs,
        is_carried: bool,
    ) {
        self.daemon_ended.remove(&run_id);
        self.settle_ended_run(routes, run_id, ended, is_carried);
    }

    /// Settles the daemon's end of `run_id` as `settlement` says, answering the turn end to
    /// deliver now, if any.
    pub(crate) fn settle_daemon_end(
        &mut self,
        routes: &ClaudeRunRoutes,
        run_id: RunId,
        settlement: ClaudeDaemonEndSettlement,
    ) -> Option<ClaudeTurnEndDelivery> {
        match settlement {
            ClaudeDaemonEndSettlement::Confirmed => {
                let marked = self.daemon_ended.get_mut(&run_id)?;
                let Some(held) = marked.held.take() else {
                    marked.is_confirmed = true;
                    return None;
                };
                self.daemon_ended.remove(&run_id);
                self.close_too_long_turn(run_id, &held);
                self.settle_ended_run(
                    routes,
                    run_id,
                    ClaudeEndedAs::of(held.end.change.as_ref()),
                    false,
                );
                None
            }
            ClaudeDaemonEndSettlement::Released => {
                let marked = self.daemon_ended.remove(&run_id)?;
                let held = marked.held?;
                self.close_too_long_turn(run_id, &held);
                self.settle_ended_run(
                    routes,
                    run_id,
                    ClaudeEndedAs::of(held.end.change.as_ref()),
                    marked.is_carried,
                );
                Some(held)
            }
            ClaudeDaemonEndSettlement::Interrupted => {
                self.settle_interrupted_daemon_end(routes, run_id)
            }
        }
    }

    /// Takes the failure kept for `run_id`'s turn too long for the window, which its taker
    /// delivers; the run's later turn ends stay dropped. `None` once taken, or for another run.
    pub(crate) fn take_too_long_failure(&mut self, run_id: RunId) -> Option<ClaudeTurnEndDelivery> {
        self.too_long_run
            .as_mut()
            .filter(|too_long| too_long.run_id == run_id)?
            .failure
            .take()
    }

    /// Signals whoever waits on `run_id`'s turn too long for the window that its one end is
    /// delivered.
    pub(crate) fn note_too_long_run_ended(&self, run_id: RunId) {
        if let Some(too_long) = self
            .too_long_run
            .as_ref()
            .filter(|too_long| too_long.run_id == run_id)
        {
            too_long.ended.send_replace(true);
        }
    }

    /// Claude Code answered the interrupt of a marked run whose held turn end is a turn too long
    /// for the window: that failure, not the interrupt, is the run's one end, so it is kept for the
    /// cut of its turn as an unmarked run's is. Answers whether it was.
    pub(crate) fn keep_held_too_long_end(&mut self, run_id: RunId) -> bool {
        let is_too_long = self
            .daemon_ended
            .get(&run_id)
            .and_then(|marked| marked.held.as_ref())
            .is_some_and(|held| held.end.too_long_message().is_some());
        if !is_too_long {
            return false;
        }
        if let Some(held) = self
            .daemon_ended
            .remove(&run_id)
            .and_then(|marked| marked.held)
        {
            self.too_long_run = Some(ClaudeTooLongRun::new(run_id, held));
        }
        true
    }

    /// Claude Code answered the interrupt of a marked run: a turn end already held is delivered
    /// `interrupted`, and one still coming is marked to be.
    pub(crate) fn settle_interrupted_daemon_end(
        &mut self,
        routes: &ClaudeRunRoutes,
        run_id: RunId,
    ) -> Option<ClaudeTurnEndDelivery> {
        let marked = self.daemon_ended.remove(&run_id)?;
        let Some(held) = marked.held else {
            self.interrupted_runs.insert(run_id);
            return None;
        };
        self.close_too_long_turn(run_id, &held);
        let interrupted = ClaudeTurnEndDelivery {
            end: ClaudeTurnEnd {
                change: Some(RunStateReport::new(
                    run_id,
                    RunStateEntry::Interrupted {
                        intended_close: None,
                        trigger: None,
                    },
                )),
                outcome: TurnOutcome::Interrupted(None),
                is_daemon_interrupt_end: true,
            },
            ..held
        };
        self.settle_ended_run(
            routes,
            run_id,
            ClaudeEndedAs::Interrupted,
            marked.is_carried,
        );
        Some(interrupted)
    }

    // Closes the turn kept open for a held turn too long for the window whose cut is not sent,
    // since `held` ends the run.
    fn close_too_long_turn(&mut self, run_id: RunId, held: &ClaudeTurnEndDelivery) {
        if held.end.too_long_message().is_some()
            && self.turn.as_ref().is_some_and(|turn| turn.run_id == run_id)
        {
            self.turn = None;
        }
    }
}

impl ClaudeSessionStream {
    /// A reported pause already ended its turn. Keep the interrupted run
    /// continuable without waiting for a second provider result.
    pub(crate) fn interrupt_paused_lead(&self, routes: &ClaudeRunRoutes, run_id: RunId) -> bool {
        let mut readings = self.lock();
        if readings.turn.is_some()
            || readings.daemon_ended.contains_key(&run_id)
            || !routes.owns_idle_lead(self.session_id, run_id)
        {
            return false;
        }
        readings.settle_ended_run(routes, run_id, ClaudeEndedAs::Interrupted, false);
        true
    }

    /// Marks a run whose turn an intervention's interrupt is about to stop, whose end the daemon
    /// writes from the interrupt's answer; settled by [`Self::interrupt_daemon_end`] or
    /// [`Self::release_daemon_end`].
    pub(crate) fn hold_turn_end_for_interrupt(&self, run_id: RunId) {
        self.lock().mark_daemon_end(run_id, false, true);
    }

    /// Takes `run_id`'s open turn for an end the daemon writes, and answers its number; a turn
    /// whose end Claude Code already sent is held for the daemon's end, so that end's number is
    /// answered. `None` when no turn of the run is open or held, or the engine could not number it.
    pub(crate) fn take_open_turn_number(&self, run_id: RunId) -> Option<SafeInt<1>> {
        let mut readings = self.lock();
        if readings
            .turn
            .as_ref()
            .is_some_and(|turn| turn.run_id == run_id)
        {
            return readings.turn.take().and_then(|turn| turn.turn_number);
        }
        readings
            .daemon_ended
            .get(&run_id)?
            .held
            .as_ref()?
            .turn_number
    }

    /// Whether `run_id`'s failure is held for the cut of its turn too long for the window, so no
    /// steer is written behind that cut.
    pub(crate) fn is_end_held_for_cut(&self, run_id: RunId) -> bool {
        self.lock()
            .too_long_run
            .as_ref()
            .is_some_and(|too_long| too_long.run_id == run_id && too_long.failure.is_some())
    }

    /// Drops the failure kept for `run_id`'s turn too long for the window, as another end of the
    /// run is its one end; the run's later turn ends stay dropped.
    pub(crate) fn drop_too_long_failure(&self, run_id: RunId) {
        let mut readings = self.lock();
        readings.take_too_long_failure(run_id);
        readings.note_too_long_run_ended(run_id);
    }

    /// Answers once the failure held for the cut of `run_id`'s turn too long for the window is
    /// delivered, or another end of the run took its place; at once where none is held.
    pub(crate) async fn when_too_long_run_ended(&self, run_id: RunId) {
        let ended = self
            .lock()
            .too_long_run
            .as_ref()
            .filter(|too_long| too_long.run_id == run_id && too_long.failure.is_some())
            .map(|too_long| too_long.ended.subscribe());
        if let Some(mut ended) = ended {
            // An error is the signal gone with the session's readings, which ends the wait too.
            drop(ended.wait_for(|is_ended| *is_ended).await);
        }
    }

    /// The message the cut of `run_id`'s turn too long for the window goes back to, while that
    /// run's failure is held for the cut.
    pub(crate) fn too_long_message(&self, run_id: RunId) -> Option<String> {
        let readings = self.lock();
        let too_long = readings.too_long_run.as_ref()?;
        if too_long.run_id != run_id {
            return None;
        }
        too_long
            .failure
            .as_ref()?
            .end
            .too_long_message()
            .map(str::to_owned)
    }

    /// Has the session's task end `run_id`, whose turn did not fit the window, with the failure
    /// kept for it, once Claude Code answered that turn's cut: `cut_failure` says why the
    /// conversation still holds the turn, `None` once the cut landed, and the messages the landed
    /// cut `removed` that Claude Code never reported taken are reported taken in the run's turn
    /// first. Answers once the task has done it, or at once where the task has ended.
    pub(crate) async fn end_too_long_run(
        &self,
        run_id: RunId,
        cut_failure: Option<TooLongTurnCutFailure>,
        removed: Vec<String>,
    ) {
        let (ended, is_ended) = oneshot::channel();
        let is_queued = self.arrivals().push(ClaudeSessionArrival::Deliver(
            ClaudeOwnDelivery::TooLongEnd {
                run_id,
                cut_failure,
                removed,
                ended,
            },
        ));
        if is_queued {
            // A task that ended first did nothing more.
            is_ended.await.unwrap_or(());
        }
    }

    /// Marks a run whose turn the driver's own interrupt is stopping, so the turn end Claude Code
    /// then sends is delivered `interrupted`.
    pub(crate) fn mark_interrupted(&self, run_id: RunId) {
        self.lock().interrupted_runs.insert(run_id);
    }

    /// The interrupt was not sent: the run's turn end is delivered as Claude Code reports it.
    pub(crate) fn unmark_interrupted(&self, run_id: RunId) {
        self.lock().interrupted_runs.remove(&run_id);
        if self.is_independent_agent {
            self.release_carried_turn(run_id);
        }
    }

    /// Whether an interrupt is stopping `run_id`'s turn whose end has not yet arrived, so the
    /// run's next turn waits for that end.
    pub(crate) fn is_turn_ending_for_interrupt(&self, run_id: RunId) -> bool {
        let readings = self.lock();
        readings.interrupted_runs.contains(&run_id)
            || readings
                .daemon_ended
                .get(&run_id)
                .is_some_and(|marked| marked.is_for_interrupt)
    }

    /// Claude Code answered the interrupt of a marked run; settled on the session's task, and
    /// answers once it is, or at once where the task has ended.
    pub(crate) async fn interrupt_daemon_end(&self, run_id: RunId) {
        if let Some(settled) = self.settle_on_task(run_id, ClaudeDaemonEndSettlement::Interrupted) {
            // A task that ended first settled nothing more.
            settled.await.unwrap_or(());
        }
    }

    /// The daemon's end of a marked run did not happen; settled on the session's task.
    pub(crate) fn release_daemon_end(&self, run_id: RunId) {
        // No caller waits for the settlement.
        drop(self.settle_on_task(run_id, ClaudeDaemonEndSettlement::Released));
    }

    /// The daemon's end of a marked run landed; settled on the session's task.
    pub(crate) fn confirm_daemon_end(&self, run_id: RunId) {
        // No caller waits for the settlement.
        drop(self.settle_on_task(run_id, ClaudeDaemonEndSettlement::Confirmed));
    }

    /// A message the run carried its turn over for was taken back or never written; settled on the
    /// session's task.
    pub(crate) fn release_carried_turn(&self, run_id: RunId) {
        self.arrivals().push(ClaudeSessionArrival::Deliver(
            ClaudeOwnDelivery::CarriedRelease { run_id },
        ));
    }

    // Queues the settlement on the session's task, answering what tells when it ran; `None`
    // where the task has ended.
    fn settle_on_task(
        &self,
        run_id: RunId,
        settlement: ClaudeDaemonEndSettlement,
    ) -> Option<oneshot::Receiver<()>> {
        let (settled, is_settled) = oneshot::channel();
        self.arrivals()
            .push(ClaudeSessionArrival::Deliver(
                ClaudeOwnDelivery::DaemonEnd {
                    run_id,
                    settlement,
                    settled,
                },
            ))
            .then_some(is_settled)
    }
}

impl ClaudeDeliveryStream {
    /// Takes one delivery a caller off the session's task queued, in its place among the frames.
    /// Answers the run whose turn too long for the window the settlement of an interrupt left to
    /// be cut, which the caller cuts.
    /// A process the slot no longer binds, `is_bound` false, sends no cut, so its turn ends
    /// `interrupted` as any other.
    pub(crate) async fn take_own_delivery(
        &self,
        session: &ClaudeSessionStream,
        delivery: ClaudeOwnDelivery,
        is_bound: bool,
    ) -> Option<RunId> {
        match delivery {
            ClaudeOwnDelivery::BackgroundWake(wake) => {
                if is_bound {
                    let warnings = wake.warnings(&mut session.lock().command_tasks);
                    for warning in warnings {
                        self.send_warning(session, warning, "transcript_mirror")
                            .await;
                    }
                }
            }
            ClaudeOwnDelivery::RecordedPrompt(uuid) => {
                if is_bound {
                    self.report_recorded_prompt(session, uuid).await;
                }
            }
            ClaudeOwnDelivery::ProviderPrompt(prompt) => {
                if is_bound {
                    self.report_provider_prompt(session, prompt).await;
                }
            }
            ClaudeOwnDelivery::RemovedHelper(emission, end) => {
                if is_bound {
                    let id = emission.subagent_id.clone();
                    self.deliver_helper_lifecycle(session, None, None, Some(&end), emission)
                        .await;
                    self.finish_confirmed_helper(session, &id, &end).await;
                }
            }
            ClaudeOwnDelivery::HelperCompaction(compaction) => {
                if is_bound {
                    self.take_helper_compaction(session, compaction).await;
                }
            }
            ClaudeOwnDelivery::MirroredRequest(report) => {
                if is_bound {
                    self.take_mirrored_request(session, report).await;
                }
            }
            ClaudeOwnDelivery::Dispatch { delivery, outcome } => {
                let answered = self.send(session, *delivery, None).await;
                // A caller that stopped waiting needs no outcome.
                outcome.send(answered).unwrap_or(());
            }
            ClaudeOwnDelivery::DaemonEnd {
                run_id,
                settlement,
                settled,
            } => {
                let is_interrupted = settlement == ClaudeDaemonEndSettlement::Interrupted;
                // Claude Code answered the interrupt, so no file-tool call of its turn writes on.
                if is_interrupted {
                    session
                        .file_tool_writes
                        .settle_all_unread(session.session_id);
                }
                // A turn too long for the window that ended ahead of the interrupt's answer is
                // still in Claude Code's conversation, so it is cut, and its failure is the end.
                if is_interrupted && is_bound && session.lock().keep_held_too_long_end(run_id) {
                    // A caller that stopped waiting needs no answer.
                    settled.send(()).unwrap_or(());
                    return Some(run_id);
                }
                let routes = &self.dependencies.routes;
                let delivered = {
                    let mut readings = session.lock();
                    // An interrupt between agent turns has no new result to wait for. Settle the
                    // held end as interrupted or confirmed, dropping its provisional answer.
                    if session.is_independent_agent
                        && settlement != ClaudeDaemonEndSettlement::Released
                        && readings.turn.is_none()
                        && readings.daemon_ended.contains_key(&run_id)
                        && let Some(held) = readings.carried_ends.remove(&run_id)
                    {
                        routes.unbind_run(run_id);
                        readings.hold_daemon_turn_end(run_id, held, false);
                    }
                    readings.settle_daemon_end(routes, run_id, settlement)
                };
                if let Some(delivery) = delivered {
                    self.deliver_turn_end(session, run_id, delivery).await;
                } else if session.is_independent_agent
                    && settlement == ClaudeDaemonEndSettlement::Released
                {
                    self.release_carried_turn(session, run_id).await;
                } else if settlement == ClaudeDaemonEndSettlement::Confirmed {
                    // The daemon's own end is written, and a turn end held for it is dropped
                    // undelivered, so the end is noted here.
                    self.dependencies.routes.note_turn_freed(session.session_id);
                }
                // A caller that stopped waiting needs no answer.
                settled.send(()).unwrap_or(());
            }
            ClaudeOwnDelivery::CarriedRelease { run_id } => {
                self.release_carried_turn(session, run_id).await;
            }
            ClaudeOwnDelivery::TooLongEnd {
                run_id,
                cut_failure,
                removed,
                ended,
            } => {
                self.end_too_long_run(session, run_id, cut_failure, removed)
                    .await;
                // A caller that stopped waiting needs no answer.
                ended.send(()).unwrap_or(());
            }
        }
        None
    }
}

impl ClaudeStreamDialogPorts {
    /// Ports over the run engine's dispatch, the runs' routes and every session's stream.
    pub(crate) fn new(
        dispatch: Arc<dyn InboundDispatch>,
        routes: Arc<ClaudeRunRoutes>,
        streams: Arc<ClaudeSessionStreams>,
    ) -> Self {
        Self {
            dispatch,
            routes,
            streams,
        }
    }

    // The stream of the session `run_id` is bound to as a lead run.
    fn lead_stream(&self, run_id: RunId) -> Option<Arc<ClaudeSessionStream>> {
        match self.routes.route_of(run_id)? {
            ClaudeRunRoute::Lead { session_id, .. } => self.streams.get(session_id),
            ClaudeRunRoute::Child(_) | ClaudeRunRoute::Apart => None,
        }
    }
}

impl ClaudeDialogPorts for ClaudeStreamDialogPorts {
    fn deliver(
        &self,
        session_id: SessionId,
        delivery: InboundDelivery<'static>,
    ) -> BoxFuture<'_, Option<InboundOutcome>> {
        deliver_in_session_order(&*self.dispatch, &self.streams, session_id, delivery)
    }

    fn event_ids_for_messages(
        &self,
        session_id: SessionId,
        message_uuids: Vec<String>,
    ) -> BoxFuture<'_, Vec<String>> {
        let Some(stream) = self.streams.get(session_id) else {
            return ready(Vec::new()).boxed();
        };
        let readings = stream.lock();
        let mut event_ids = Vec::new();
        for uuid in message_uuids {
            let block_key = readings.streamed_blocks.block_key_for(&uuid).cloned();
            for key in [
                Some(ClaudeMessageKey::Uuid(uuid)),
                block_key.map(ClaudeMessageKey::Block),
            ]
            .into_iter()
            .flatten()
            {
                event_ids.extend(
                    readings
                        .event_ids_by_message_key
                        .get(&key)
                        .into_iter()
                        .flatten()
                        .map(|event_id| event_id.as_str().to_owned()),
                );
            }
        }
        ready(event_ids).boxed()
    }

    fn mark_daemon_ended(&self, run_id: RunId, is_confirmed: bool) {
        // A run bound to no session holds no turn, so no turn end of it is coming.
        if let Some(stream) = self.lead_stream(run_id) {
            stream.lock().mark_daemon_end(run_id, is_confirmed, false);
        }
    }

    fn confirm_daemon_end(&self, run_id: RunId) {
        if let Some(stream) = self.streams.holding_daemon_end(run_id) {
            stream.confirm_daemon_end(run_id);
        }
    }

    fn release_daemon_end(&self, run_id: RunId) {
        if let Some(stream) = self.streams.holding_daemon_end(run_id) {
            stream.release_daemon_end(run_id);
        }
    }
}
