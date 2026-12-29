//! Every Claude Code session's slot: whether its process is coming up, live, going down or
//! refusing to die, or no process runs while work on its conversation at rest holds the slot, so
//! none comes up on that conversation meanwhile. A transition takes its slot synchronously, under
//! a lock never held across an await, so no caller sees a free slot while a process spawns or
//! dies; its slow work then runs on a task that holds the transition's guard, which settles the
//! slot on every exit path, an aborted task included: a bring-up that installs nothing restores
//! what was there, and a close whose disposal never finished leaves the process quarantined. A
//! waiter waits on the transition's settle cell, then reads the slot again.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};

use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::SetOnce;

use crate::run::routes::ClaudeRunRoutes;
use crate::session::errors::{ClaudeSessionError, ClaudeSessionSlotState};
use crate::session::state::{ClaudeSessionSlot, ClaudeSlotSettled, LiveClaudeSession};
use crate::session::transport::channel::ClaudeProcessChannel;

/// What runs when a rewind's predecessor, restored after a failed fork, exited while the fork
/// held its slot: the path any unrequested exit takes.
pub(crate) type ClaudePredecessorExited = Arc<dyn Fn(ClaudeExitedSlot) + Send + Sync>;

/// The exited process retains its slot until its routes have been detached.
pub(crate) struct ClaudeExitedSlot {
    /// The process whose channel held the slot at exit.
    pub(crate) session: Arc<LiveClaudeSession>,
    /// Keeps a replacement from publishing routes during the handoff.
    pub(crate) hold: ClaudeSlotRestHold,
}

#[derive(Default)]
struct SlotTable {
    by_session: HashMap<SessionId, ClaudeSessionSlot>,
    // An interrupt can outlive a process close, but not its replacement.
    interrupts: HashMap<SessionId, Weak<()>>,
    // Sessions whose rewind predecessor exited while the fork held the slot.
    exited_predecessors: HashSet<SessionId>,
}

/// A live process observed before sending an interrupt.
pub(crate) struct ClaudeInterruptSlot {
    table: Weak<Mutex<SlotTable>>,
    session_id: SessionId,
    admission: Arc<()>,
}

impl ClaudeInterruptSlot {
    /// An establishing slot may already have rebound its conversation. Installation
    /// permanently retires this observation, even if the successor also exits.
    pub(crate) fn is_current(&self, closing: bool) -> bool {
        let Some(table) = self.table.upgrade() else {
            return false;
        };
        let table = lock(&table);
        if !table
            .interrupts
            .get(&self.session_id)
            .is_some_and(|current| current.ptr_eq(&Arc::downgrade(&self.admission)))
        {
            return false;
        }
        match table.by_session.get(&self.session_id) {
            Some(ClaudeSessionSlot::Live { .. }) => true,
            Some(ClaudeSessionSlot::Closing { .. }) | None => closing,
            _ => false,
        }
    }
}

/// One slot per session, shared by every transition and the guards that settle them.
#[derive(Clone)]
pub(crate) struct ClaudeSessionSlots {
    table: Arc<Mutex<SlotTable>>,
    predecessor_exited: ClaudePredecessorExited,
}

/// How a close found the session's slot.
pub(crate) enum ClaudeCloseStart {
    /// No process: nothing to close.
    Empty,
    /// Another transition is in flight; wait on it, then try again.
    Wait(ClaudeSlotSettled),
    /// Work on the conversation at rest holds the slot, with no process to close: wait on it,
    /// then try again, unless the daemon stops, whose process stop ends the work's process.
    Resting(ClaudeSlotSettled),
    /// The slot is the close's: dispose of the process, then finish the close.
    Closing(ClaudeSlotClose),
}

/// What a resume found once no transition held the session's slot.
pub(crate) enum ClaudeResumeSlot {
    /// The slot was empty and is the resume's now.
    Claimed(ClaudeSlotClaim),
    /// This process is live, left by a transition the resume waited out or already up.
    CameUp(Arc<LiveClaudeSession>),
}

/// What work on the conversation at rest found once no transition held the session's slot.
pub(crate) enum ClaudeRestSlot {
    /// The slot was empty and is reserved for the work now.
    Reserved(ClaudeSlotRestHold),
    /// This process is live, so the work goes to it.
    Live(Arc<LiveClaudeSession>),
}

/// What a session's slot holds at one read.
pub(crate) enum ClaudeSlotReading {
    /// No slot: no process runs and no work holds the conversation.
    Empty,
    /// A create, resume or rewind brings a process up; its cell is set once that settles.
    Establishing(ClaudeSlotSettled),
    /// Work on the conversation at rest holds the slot; its cell is set once the work ends.
    Resting(ClaudeSlotSettled),
    /// A process is live, going down or refusing to die.
    Process,
}

// What a slot held once no transition held it.
enum SettledSlot<Taken> {
    // It was empty, and what the caller took it with.
    Taken(Taken),
    // This process is live.
    Live(Arc<LiveClaudeSession>),
}

/// A hold on an empty slot while work on the conversation at rest runs, so no process comes up
/// on it meanwhile; dropped, it empties the slot again.
pub(crate) struct ClaudeSlotRestHold {
    table: Arc<Mutex<SlotTable>>,
    session_id: SessionId,
    settled: ClaudeSlotSettled,
}

/// A bring-up's hold on its slot. Installing a live session settles it; dropped without one, it
/// restores what was there, if the slot is still its own: a rewind's predecessor live again (or
/// taken down the exit path when it exited meanwhile), and no entry for a create or resume.
pub(crate) struct ClaudeSlotClaim {
    slots: ClaudeSessionSlots,
    session_id: SessionId,
    settled: ClaudeSlotSettled,
    is_installed: bool,
}

/// A close's hold on its slot. Finishing it empties the slot once the process is disposed of;
/// dropped otherwise, it leaves the process quarantined, the only handle on a process that may
/// still run.
pub(crate) struct ClaudeSlotClose {
    table: Arc<Mutex<SlotTable>>,
    session_id: SessionId,
    settled: ClaudeSlotSettled,
    session: Arc<LiveClaudeSession>,
    is_disposed: bool,
}

impl ClaudeSessionSlots {
    /// Observe only the original live slot. A failed rewind can restore that
    /// same process without granting its interrupts to another.
    pub(crate) fn observe_interrupt(
        &self,
        live: &Arc<LiveClaudeSession>,
    ) -> Option<ClaudeInterruptSlot> {
        let mut table = lock(&self.table);
        let session_id = live.session_id;
        if !matches!(table.by_session.get(&session_id),
            Some(ClaudeSessionSlot::Live { session }) if Arc::ptr_eq(session, live))
        {
            return None;
        }
        table
            .interrupts
            .retain(|_, token| token.strong_count() != 0);
        let current = table.interrupts.entry(session_id).or_default();
        let admission = current.upgrade().unwrap_or_default();
        *current = Arc::downgrade(&admission);
        Some(ClaudeInterruptSlot {
            table: Arc::downgrade(&self.table),
            session_id,
            admission,
        })
    }

    /// The slots, with what runs when a restored predecessor had exited.
    pub(crate) fn new(predecessor_exited: ClaudePredecessorExited) -> Self {
        Self {
            table: Arc::new(Mutex::new(SlotTable::default())),
            predecessor_exited,
        }
    }

    /// The session's live process; `None` while it comes up, goes down, refuses to die, or none
    /// runs, since only a live slot starts a run.
    pub(crate) fn live_session(&self, session_id: SessionId) -> Option<Arc<LiveClaudeSession>> {
        match lock(&self.table).by_session.get(&session_id)? {
            ClaudeSessionSlot::Live { session } => Some(Arc::clone(session)),
            ClaudeSessionSlot::Establishing { .. }
            | ClaudeSessionSlot::Resting { .. }
            | ClaudeSessionSlot::Closing { .. }
            | ClaudeSessionSlot::Quarantined { .. } => None,
        }
    }

    /// The session's live process once no transition holds its slot, waiting out each one in
    /// flight, such as a restart's bring-up; `None` where none runs or it refuses to die.
    pub(crate) async fn live_after_transitions(
        &self,
        session_id: SessionId,
    ) -> Option<Arc<LiveClaudeSession>> {
        loop {
            let settled = match lock(&self.table).by_session.get(&session_id)? {
                ClaudeSessionSlot::Live { session } => return Some(Arc::clone(session)),
                ClaudeSessionSlot::Establishing { settled, .. }
                | ClaudeSessionSlot::Resting { settled }
                | ClaudeSessionSlot::Closing { settled, .. } => Arc::clone(settled),
                ClaudeSessionSlot::Quarantined { .. } => return None,
            };
            settled.wait().await;
        }
    }

    /// Every session whose process is live now.
    pub(crate) fn live_sessions(&self) -> Vec<Arc<LiveClaudeSession>> {
        lock(&self.table)
            .by_session
            .values()
            .filter_map(|slot| match slot {
                ClaudeSessionSlot::Live { session } => Some(Arc::clone(session)),
                ClaudeSessionSlot::Establishing { .. }
                | ClaudeSessionSlot::Resting { .. }
                | ClaudeSessionSlot::Closing { .. }
                | ClaudeSessionSlot::Quarantined { .. } => None,
            })
            .collect()
    }

    /// Every session holding a slot, in any state.
    pub(crate) fn session_ids(&self) -> Vec<SessionId> {
        lock(&self.table).by_session.keys().copied().collect()
    }

    /// What the session's slot holds now, in one read.
    pub(crate) fn read_slot(&self, session_id: SessionId) -> ClaudeSlotReading {
        match lock(&self.table).by_session.get(&session_id) {
            None => ClaudeSlotReading::Empty,
            Some(ClaudeSessionSlot::Establishing { settled, .. }) => {
                ClaudeSlotReading::Establishing(Arc::clone(settled))
            }
            Some(ClaudeSessionSlot::Resting { settled }) => {
                ClaudeSlotReading::Resting(Arc::clone(settled))
            }
            Some(
                ClaudeSessionSlot::Live { .. }
                | ClaudeSessionSlot::Closing { .. }
                | ClaudeSessionSlot::Quarantined { .. },
            ) => ClaudeSlotReading::Process,
        }
    }

    /// Whether `channel` still writes this session's transcript: its live process, a rewind's
    /// predecessor while the fork comes up, or a closing process until its channel closes. A
    /// process the slot no longer binds acts on nothing.
    pub(crate) fn binds_channel(
        &self,
        session_id: SessionId,
        channel: &Arc<dyn ClaudeProcessChannel>,
    ) -> bool {
        lock(&self.table)
            .by_session
            .get(&session_id)
            .is_some_and(|slot| reads_channel(slot, channel))
    }

    /// The retiring process can clear session-wide state only while it still owns the slot.
    /// An exit after the fork released the turn matters only if the predecessor is restored.
    pub(crate) fn owns_exit(&self, live: &Arc<LiveClaudeSession>) -> bool {
        let mut table = lock(&self.table);
        match table.by_session.get(&live.session_id) {
            Some(ClaudeSessionSlot::Establishing {
                predecessor: Some(session),
                is_predecessor_released: true,
                ..
            }) if Arc::ptr_eq(session, live) => {
                table.exited_predecessors.insert(live.session_id);
                false
            }
            Some(ClaudeSessionSlot::Quarantined { session }) => Arc::ptr_eq(session, live),
            Some(slot) => reads_channel(slot, &live.channel),
            None => false,
        }
    }

    /// Stop the predecessor taking the turn again. Its task publishes its exit before
    /// checking this slot, so an exit already clearing the session finishes before
    /// installation. A predecessor still running is stopped after installation.
    pub(crate) async fn release_predecessor(&self, predecessor: &Arc<LiveClaudeSession>) {
        {
            let mut table = lock(&self.table);
            let Some(ClaudeSessionSlot::Establishing {
                predecessor: Some(session),
                is_predecessor_released,
                ..
            }) = table.by_session.get_mut(&predecessor.session_id)
            else {
                return;
            };
            if !Arc::ptr_eq(session, predecessor) {
                return;
            }
            *is_predecessor_released = true;
        }
        if predecessor.process_exit.get().is_some() {
            predecessor.task_ended.wait().await;
        }
    }

    /// Whether `live` is the predecessor of a fork coming up in its slot that let go its hold on
    /// the session's turn.
    pub(crate) fn is_released_predecessor(&self, live: &Arc<LiveClaudeSession>) -> bool {
        matches!(
            lock(&self.table).by_session.get(&live.session_id),
            Some(ClaudeSessionSlot::Establishing {
                predecessor: Some(session),
                is_predecessor_released: true,
                ..
            }) if Arc::ptr_eq(session, live)
        )
    }

    /// Claims an empty slot for a create, which starts a conversation of its own and so never
    /// waits on or takes over another's. Refuses `SessionAlreadyLive` with the slot's state.
    pub(crate) fn claim_create(
        &self,
        session_id: SessionId,
    ) -> Result<ClaudeSlotClaim, ClaudeSessionError> {
        let mut table = lock(&self.table);
        if let Some(slot) = table.by_session.get(&session_id) {
            return Err(ClaudeSessionError::SessionAlreadyLive {
                holder_state: state_of(slot),
            });
        }
        Ok(self.claim(&mut table, session_id, None))
    }

    /// Claims the slot for a resume once no transition holds it, waiting out each one in flight,
    /// one that settles into another included: an empty slot is claimed, and a live process is
    /// answered, whether a waited transition left it or it was already up. Refuses
    /// `SessionAlreadyLive` when the slot holds a quarantined process.
    pub(crate) async fn claim_resume(
        &self,
        session_id: SessionId,
    ) -> Result<ClaudeResumeSlot, ClaudeSessionError> {
        let settled = self
            .wait_for_settled_slot(session_id, |table| self.claim(table, session_id, None))
            .await?;
        Ok(match settled {
            SettledSlot::Taken(claim) => ClaudeResumeSlot::Claimed(claim),
            SettledSlot::Live(live) => ClaudeResumeSlot::CameUp(live),
        })
    }

    /// Holds the slot for work on the conversation at rest, such as a rename, once no transition
    /// holds it, waiting out each one in flight, so no process comes up on the conversation until
    /// the hold drops; a live process is answered instead. Refuses `SessionAlreadyLive` when the
    /// slot holds a quarantined process.
    pub(crate) async fn hold_at_rest(
        &self,
        session_id: SessionId,
    ) -> Result<ClaudeRestSlot, ClaudeSessionError> {
        let settled = self
            .wait_for_settled_slot(session_id, |table| self.reserve_rest(table, session_id))
            .await?;
        Ok(match settled {
            SettledSlot::Taken(hold) => ClaudeRestSlot::Reserved(hold),
            SettledSlot::Live(live) => ClaudeRestSlot::Live(live),
        })
    }

    fn reserve_rest(&self, table: &mut SlotTable, session_id: SessionId) -> ClaudeSlotRestHold {
        let settled: ClaudeSlotSettled = Arc::new(SetOnce::new());
        table.by_session.insert(
            session_id,
            ClaudeSessionSlot::Resting {
                settled: Arc::clone(&settled),
            },
        );
        ClaudeSlotRestHold {
            table: Arc::clone(&self.table),
            session_id,
            settled,
        }
    }

    // Waits out each transition holding the session's slot, one that settles into another
    // included, then, under the lock, takes an empty slot with `take` or answers the live process.
    // Refuses `SessionAlreadyLive` when the slot holds a quarantined process.
    async fn wait_for_settled_slot<Taken>(
        &self,
        session_id: SessionId,
        take: impl Fn(&mut SlotTable) -> Taken,
    ) -> Result<SettledSlot<Taken>, ClaudeSessionError> {
        loop {
            let settled = {
                let mut table = lock(&self.table);
                match table.by_session.get(&session_id) {
                    None => return Ok(SettledSlot::Taken(take(&mut table))),
                    Some(
                        ClaudeSessionSlot::Establishing { settled, .. }
                        | ClaudeSessionSlot::Resting { settled }
                        | ClaudeSessionSlot::Closing { settled, .. },
                    ) => Arc::clone(settled),
                    Some(ClaudeSessionSlot::Live { session }) => {
                        return Ok(SettledSlot::Live(Arc::clone(session)));
                    }
                    Some(slot @ ClaudeSessionSlot::Quarantined { .. }) => {
                        return Err(ClaudeSessionError::SessionAlreadyLive {
                            holder_state: state_of(slot),
                        });
                    }
                }
            };
            settled.wait().await;
        }
    }

    /// Claims the live slot of `predecessor` for a rewind, which keeps its process writing the
    /// transcript until the fork is up. `false` when the slot no longer holds it live.
    pub(crate) fn claim_rewind(
        &self,
        predecessor: &Arc<LiveClaudeSession>,
    ) -> Option<ClaudeSlotClaim> {
        let mut table = lock(&self.table);
        match table.by_session.get(&predecessor.session_id) {
            Some(ClaudeSessionSlot::Live { session }) if Arc::ptr_eq(session, predecessor) => {
                Some(self.claim(&mut table, predecessor.session_id, Some(predecessor)))
            }
            Some(_) | None => None,
        }
    }

    /// Starts a close: a live or quarantined process is the close's to dispose of, a transition
    /// in flight or work at rest is waited out first, and an empty slot needs nothing.
    pub(crate) fn begin_close(&self, session_id: SessionId) -> ClaudeCloseStart {
        let mut table = lock(&self.table);
        let session = match table.by_session.get(&session_id) {
            None => return ClaudeCloseStart::Empty,
            Some(
                ClaudeSessionSlot::Establishing { settled, .. }
                | ClaudeSessionSlot::Closing { settled, .. },
            ) => return ClaudeCloseStart::Wait(Arc::clone(settled)),
            Some(ClaudeSessionSlot::Resting { settled }) => {
                return ClaudeCloseStart::Resting(Arc::clone(settled));
            }
            Some(
                ClaudeSessionSlot::Live { session } | ClaudeSessionSlot::Quarantined { session },
            ) => Arc::clone(session),
        };
        ClaudeCloseStart::Closing(self.close(&mut table, session))
    }

    /// Starts the close of `live` while it is still the session's live process; `None` once the
    /// slot holds anything else, which is then not this close's to dispose of.
    pub(crate) fn begin_close_of(&self, live: &Arc<LiveClaudeSession>) -> Option<ClaudeSlotClose> {
        let mut table = lock(&self.table);
        match table.by_session.get(&live.session_id) {
            Some(ClaudeSessionSlot::Live { session }) if Arc::ptr_eq(session, live) => {
                Some(self.close(&mut table, Arc::clone(live)))
            }
            Some(_) | None => None,
        }
    }

    /// Takes an unrequested exit under a hold. A predecessor's exit waits for the
    /// fork to fail. A channel that no longer owns the slot gets no hold.
    pub(crate) fn release_exited(
        &self,
        session_id: SessionId,
        channel: &Arc<dyn ClaudeProcessChannel>,
    ) -> Option<ClaudeExitedSlot> {
        let mut table = lock(&self.table);
        match table.by_session.get(&session_id) {
            Some(ClaudeSessionSlot::Live { session }) if Arc::ptr_eq(&session.channel, channel) => {
                Some(ClaudeExitedSlot {
                    session: Arc::clone(session),
                    hold: self.reserve_rest(&mut table, session_id),
                })
            }
            Some(ClaudeSessionSlot::Establishing {
                predecessor: Some(session),
                ..
            }) if Arc::ptr_eq(&session.channel, channel) => {
                table.exited_predecessors.insert(session_id);
                None
            }
            Some(_) | None => None,
        }
    }

    // Marks the slot closing for `session`'s disposal, under the caller's lock.
    fn close(&self, table: &mut SlotTable, session: Arc<LiveClaudeSession>) -> ClaudeSlotClose {
        let session_id = session.session_id;
        let settled: ClaudeSlotSettled = Arc::new(SetOnce::new());
        table.by_session.insert(
            session_id,
            ClaudeSessionSlot::Closing {
                settled: Arc::clone(&settled),
                reading: Some(Arc::clone(&session.channel)),
            },
        );
        ClaudeSlotClose {
            table: Arc::clone(&self.table),
            session_id,
            settled,
            session,
            is_disposed: false,
        }
    }

    fn claim(
        &self,
        table: &mut SlotTable,
        session_id: SessionId,
        predecessor: Option<&Arc<LiveClaudeSession>>,
    ) -> ClaudeSlotClaim {
        let settled: ClaudeSlotSettled = Arc::new(SetOnce::new());
        table.exited_predecessors.remove(&session_id);
        table.by_session.insert(
            session_id,
            ClaudeSessionSlot::Establishing {
                settled: Arc::clone(&settled),
                predecessor: predecessor.cloned(),
                is_predecessor_released: false,
            },
        );
        ClaudeSlotClaim {
            slots: self.clone(),
            session_id,
            settled,
            is_installed: false,
        }
    }
}

impl ClaudeSlotClaim {
    /// Installs the live process and returns any predecessor for the caller to dispose of.
    /// Only a rewind runs `publish_replacement`, under the slot lock before another transition
    /// can replace this process. A lost claim returns the uninstalled process to end.
    pub(crate) fn install(
        mut self,
        live: Arc<LiveClaudeSession>,
        publish_replacement: impl FnOnce(),
    ) -> Result<Option<Arc<LiveClaudeSession>>, Arc<LiveClaudeSession>> {
        let mut table = lock(&self.slots.table);
        let predecessor = match table.by_session.get(&self.session_id) {
            Some(ClaudeSessionSlot::Establishing {
                settled,
                predecessor,
                ..
            }) if Arc::ptr_eq(settled, &self.settled) => predecessor.clone(),
            Some(_) | None => return Err(live),
        };
        table.exited_predecessors.remove(&self.session_id);
        table.interrupts.remove(&self.session_id);
        table
            .by_session
            .insert(self.session_id, ClaudeSessionSlot::Live { session: live });
        if predecessor.is_some() {
            publish_replacement();
        }
        drop(table);
        self.is_installed = true;
        Ok(predecessor)
    }
}

impl Drop for ClaudeSlotRestHold {
    fn drop(&mut self) {
        {
            let mut table = lock(&self.table);
            let is_own = matches!(
                table.by_session.get(&self.session_id),
                Some(ClaudeSessionSlot::Resting { settled }) if Arc::ptr_eq(settled, &self.settled)
            );
            if is_own {
                table.by_session.remove(&self.session_id);
            }
        }
        settle(&self.settled);
    }
}

impl Drop for ClaudeSlotClaim {
    fn drop(&mut self) {
        if !self.is_installed {
            let exited = {
                let mut table = lock(&self.slots.table);
                let is_own = matches!(
                    table.by_session.get(&self.session_id),
                    Some(ClaudeSessionSlot::Establishing { settled, .. })
                        if Arc::ptr_eq(settled, &self.settled)
                );
                let has_exited = table.exited_predecessors.remove(&self.session_id);
                let restored = if is_own {
                    table
                        .by_session
                        .remove(&self.session_id)
                        .and_then(ClaudeSessionSlot::after_failed_bring_up)
                } else {
                    None
                };
                match restored {
                    Some(ClaudeSessionSlot::Live { session }) if has_exited => {
                        Some(ClaudeExitedSlot {
                            session,
                            hold: self.slots.reserve_rest(&mut table, self.session_id),
                        })
                    }
                    Some(slot) => {
                        table.by_session.insert(self.session_id, slot);
                        None
                    }
                    None => None,
                }
            };
            if let Some(predecessor) = exited {
                (self.slots.predecessor_exited)(predecessor);
            }
        }
        settle(&self.settled);
    }
}

impl ClaudeSlotClose {
    /// The session whose process the close disposes of.
    pub(crate) fn session(&self) -> &Arc<LiveClaudeSession> {
        &self.session
    }

    /// Closes the process's channel, waits until the process's task has taken every arrival its
    /// reader queued before the exit, or ended without it, then stops taking its frames: every
    /// frame read before the process exited reaches the session, whole, and none after.
    pub(crate) async fn close_channel(&self) {
        self.session.channel.close().await;
        self.wait_for_task_end().await;
    }

    // Waits for the session's task to end once its process is stopped, and lets the slot's reading
    // go.
    async fn wait_for_task_end(&self) {
        self.session.task_ended.wait().await;
        if let Some(ClaudeSessionSlot::Closing { settled, reading }) =
            lock(&self.table).by_session.get_mut(&self.session_id)
            && Arc::ptr_eq(settled, &self.settled)
        {
            *reading = None;
        }
    }

    /// Empties the slot once the process is disposed of.
    pub(crate) fn finish(mut self) {
        self.is_disposed = true;
    }

    /// Closes the process for a bring-up that follows, at once or at the session's wake, keeping
    /// its runs bound for the next process: closes its channel, retires its run routes after it,
    /// empties the slot and tells the queue the process is gone.
    pub(crate) async fn retire_for_bring_up(self, routes: &ClaudeRunRoutes, ports: &DriverPorts) {
        self.close_channel().await;
        self.retire_stopped(routes, ports);
    }

    /// Retires the process as [`Self::retire_for_bring_up`] does, but stopped as the system stops
    /// a child, its input never closed, so it takes no waiting message into a turn first.
    pub(crate) async fn retire_terminated_for_bring_up(
        self,
        routes: &ClaudeRunRoutes,
        ports: &DriverPorts,
    ) {
        self.session.channel.terminate().await;
        self.wait_for_task_end().await;
        self.retire_stopped(routes, ports);
    }

    // Retire the routes and empty the slot before telling the queue the process is gone.
    fn retire_stopped(self, routes: &ClaudeRunRoutes, ports: &DriverPorts) {
        let session_id = self.session_id;
        // Once the process is stopped, so a frame read before it still reaches its run.
        routes.retire_run_routes(session_id);
        self.finish();
        if let Some(process_gone) = ports.process_gone.port() {
            process_gone.process_gone(session_id);
        }
    }
}

impl Drop for ClaudeSlotClose {
    fn drop(&mut self) {
        {
            let mut table = lock(&self.table);
            let is_own = matches!(
                table.by_session.get(&self.session_id),
                Some(ClaudeSessionSlot::Closing { settled, .. })
                    if Arc::ptr_eq(settled, &self.settled)
            );
            if is_own {
                if self.is_disposed {
                    table.by_session.remove(&self.session_id);
                } else {
                    table.by_session.insert(
                        self.session_id,
                        ClaudeSessionSlot::Quarantined {
                            session: Arc::clone(&self.session),
                        },
                    );
                }
            }
        }
        settle(&self.settled);
    }
}

fn reads_channel(slot: &ClaudeSessionSlot, channel: &Arc<dyn ClaudeProcessChannel>) -> bool {
    match slot {
        ClaudeSessionSlot::Live { session }
        | ClaudeSessionSlot::Establishing {
            predecessor: Some(session),
            ..
        } => Arc::ptr_eq(&session.channel, channel),
        ClaudeSessionSlot::Closing {
            reading: Some(reading),
            ..
        } => Arc::ptr_eq(reading, channel),
        ClaudeSessionSlot::Establishing {
            predecessor: None, ..
        }
        | ClaudeSessionSlot::Resting { .. }
        | ClaudeSessionSlot::Closing { reading: None, .. }
        | ClaudeSessionSlot::Quarantined { .. } => false,
    }
}

fn state_of(slot: &ClaudeSessionSlot) -> ClaudeSessionSlotState {
    match slot {
        ClaudeSessionSlot::Establishing { .. } => ClaudeSessionSlotState::Establishing,
        ClaudeSessionSlot::Resting { .. } => ClaudeSessionSlotState::Resting,
        ClaudeSessionSlot::Live { .. } => ClaudeSessionSlotState::Live,
        ClaudeSessionSlot::Closing { .. } => ClaudeSessionSlotState::Closing,
        ClaudeSessionSlot::Quarantined { .. } => ClaudeSessionSlotState::Quarantined,
    }
}

// Sets a transition's cell from its guard; each guard drops once, so a second set cannot happen,
// and were it to, the first settlement stands.
fn settle(settled: &SetOnce<()>) {
    drop(settled.set(()));
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::sync::Arc;

    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_provider::driver::test_registry::new_session_id;

    use super::{ClaudeCloseStart, ClaudeSessionSlots};
    use crate::session::errors::{ClaudeSessionError, ClaudeSessionSlotState};
    use crate::session::scripted::channel::ScriptedChannel;
    use crate::session::scripted::scripted_live_session;
    use crate::session::state::LiveClaudeSession;

    fn live(session_id: SessionId) -> Arc<LiveClaudeSession> {
        Arc::new(scripted_live_session(
            session_id,
            Arc::new(ScriptedChannel::default()),
        ))
    }

    fn install(slots: &ClaudeSessionSlots, live: &Arc<LiveClaudeSession>) {
        let installed = slots
            .claim_create(live.session_id)
            .expect("the slot is free")
            .install(Arc::clone(live), || {});
        assert!(installed.is_ok(), "a fresh claim installs");
    }

    // Killed by a create taking a slot mid-disposal, by a resume claim answered before the
    // disposal settles, by a failed disposal emptying the slot, which loses the only handle on a
    // process that may still run, and by a quarantined slot read as a close in flight.
    #[tokio::test]
    async fn a_close_refuses_a_create_holds_a_resume_and_a_failed_disposal_quarantines() {
        let slots = ClaudeSessionSlots::new(Arc::new(|_predecessor| {}));
        let session_id = new_session_id();
        let live = live(session_id);
        install(&slots, &live);

        let ClaudeCloseStart::Closing(close) = slots.begin_close(session_id) else {
            unreachable!("a live slot is the close's")
        };
        let refused = |slots: &ClaudeSessionSlots, state| {
            matches!(
                slots.claim_create(session_id),
                Err(ClaudeSessionError::SessionAlreadyLive { holder_state })
                    if holder_state == state
            )
        };
        assert!(refused(&slots, ClaudeSessionSlotState::Closing));
        let mut resuming = pin!(slots.claim_resume(session_id));
        assert!(futures::poll!(resuming.as_mut()).is_pending());
        drop(close);
        assert!(matches!(
            resuming.await,
            Err(ClaudeSessionError::SessionAlreadyLive {
                holder_state: ClaudeSessionSlotState::Quarantined
            })
        ));
        assert!(refused(&slots, ClaudeSessionSlotState::Quarantined));

        let ClaudeCloseStart::Closing(close) = slots.begin_close(session_id) else {
            unreachable!("a quarantined process is the next close's")
        };
        assert!(Arc::ptr_eq(close.session(), &live));
        close.finish();
        assert!(slots.claim_create(session_id).is_ok());
    }
}
