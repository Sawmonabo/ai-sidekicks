//! A Claude Code session's move onto another account: its process ended between turns and its
//! conversation resumed by id on that account, one relaunch of a session at a time. A busy
//! session's move waits for its turn to settle, and a move asked while one waits, or while the
//! relaunch that settle began has not read its account yet, joins it: a person's switch takes the
//! account and leg of whatever waits, while the driver's own relaunch onto an account (a hand-back,
//! a re-supplied token) is canceled when superseded by a person's switch.

use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, Weak};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::AccountFoldersError;
use sidekicks_provider::driver::contract::account::SessionToMove;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::{failed_resume_error, session_process_unavailable};
use sidekicks_provider::driver::session_control::DriverResumeResult;
use sidekicks_provider::driver::session_messages::{WriterRead, require_desktop_writer};
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::runtime_binding::store::RuntimeBindingMove;
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;

use super::{
    ClaudeRelaunchMark, ClaudeRestartStage, ClaudeRestartTable, ClaudeSessionRestarts,
    ClaudeSessionStanding,
};
use crate::delivery::stream::{ClaudeFirstRequest, ClaudeSessionStream};
use crate::session::establishment::resume::ClaudeResumedConversation;
use crate::session::slots::ClaudeSlotClose;
use crate::session::state::{ClaudeSlotSettled, LiveClaudeSession};

// One session's moves onto another account: whether its relaunch onto one runs, and the move the
// next relaunch makes.
#[derive(Default)]
pub(super) struct ClaudeSessionAccountMoves {
    is_relaunching: bool,
    next: Option<ClaudeAskedAccountMove>,
}

// The move the session's next relaunch makes: the account and leg of the move that stands, who
// asked it, where its landing is answered, and where it is answered to every move that joined it.
struct ClaudeAskedAccountMove {
    provider_account_id: ProviderAccountId,
    leg: ClaudeLegBinding,
    asker: ClaudeAccountMoveAsker,
    landed: AccountLandingSender,
    joined: Vec<AccountLandingSender>,
    recorded: Option<oneshot::Receiver<()>>,
}

// One queued move after it reserved both the idle process and its successor.
struct ClaudeAccountRelaunch {
    asked: ClaudeAskedAccountMove,
    close: ClaudeSlotClose,
    relaunching: ClaudeRelaunchMark,
}

type AccountLandingSender = oneshot::Sender<Result<ClaudeAccountLanding, DriverError>>;

/// Who asks a session's move onto another account.
pub(crate) enum ClaudeAccountMoveAsker {
    /// The person's switch replaces any move waiting and watches its own first request.
    Person(oneshot::Sender<ClaudeFirstRequest>),
    /// A replacement credential for the original process admission.
    Token(Weak<()>),
    /// A refusal from the move identified by the leg and the previous account's availability.
    HandBack(Result<(), AccountFoldersError>),
}

/// First request of a move. A maintenance restart changes the launch binding and, only if
/// recorded, the stored binding. The original binding still identifies the move.
pub(crate) struct ClaudeAccountWatch {
    owner: RuntimeBindingId,
    launch: RuntimeBindingId,
    binding_id: RuntimeBindingId,
    account: ProviderAccountId,
    answer: Option<oneshot::Sender<ClaudeFirstRequest>>,
}

/// Where a session's move onto another account landed: the binding its relaunched process runs
/// under, the account it runs on, and whether a newer move took this one's place while it waited,
/// the session then on that move's account.
#[derive(Clone)]
pub(crate) struct ClaudeAccountLanding {
    /// The binding.
    pub(crate) binding_id: RuntimeBindingId,
    /// The account.
    pub(crate) provider_account_id: ProviderAccountId,
    /// The payer this process actually replaced, which can change while the move waits.
    pub(crate) previous: ProviderAccountId,
    /// Whether another move landed the session.
    pub(crate) is_replaced: bool,
}

/// The binding to move after the old process drains and before the next process starts.
pub(crate) struct ClaudeLegBinding {
    /// Where the move is written.
    pub(crate) bindings: Arc<dyn RuntimeBindingWriter>,
    /// The binding.
    pub(crate) binding_id: RuntimeBindingId,
}

impl ClaudeLegBinding {
    // The binding writer includes the latest continuing lead under its publication lock.
    // An independent agent can adopt a separate binding before its first request fails.
    async fn bindings_to_move(
        &self,
        engine: &dyn RunHost,
        live: &LiveClaudeSession,
        asker: &ClaudeAccountMoveAsker,
    ) -> Result<RuntimeBindingMove, DriverError> {
        let agent = live
            .spawn_bound_legs
            .agent
            .as_ref()
            .map(|agent| agent.agent_id);
        let restoring = matches!(asker, ClaudeAccountMoveAsker::HandBack(_));
        let relaunched = matches!(asker, ClaudeAccountMoveAsker::Person(_))
            && live
                .resumed_binding_id
                .as_ref()
                .is_some_and(|launch| launch != &self.binding_id);
        let binding_id = if relaunched || (restoring && agent.is_some()) {
            engine
                .read_session_leg(live.session_id, crate::DESCRIPTOR.provider_id(), agent)
                .await
                .map_err(DriverError::Internal)?
                .filter(|leg| {
                    (!restoring || !leg.spawn_config.is_account_pinned)
                        && leg.resume_handle.as_deref() == Some(live.provider_session_id.as_str())
                        && leg.spawn_config.provider_account_id
                            == live.admitted_provider_account_id()
                })
                .ok_or_else(|| session_process_unavailable(live.session_id))?
                .id
        } else {
            self.binding_id.clone()
        };
        let mut bindings = RuntimeBindingMove::from(binding_id);
        if restoring {
            bindings.include(self.binding_id.clone());
            bindings.required_payer = Some(live.admitted_provider_account_id());
        }
        Ok(bindings)
    }

    // Moves the binding onto `provider_account_id`'s account. Fails when nothing was recorded.
    async fn move_to(
        &self,
        bindings: RuntimeBindingMove,
        provider_account_id: ProviderAccountId,
    ) -> Result<(), DriverError> {
        self.bindings
            .move_account(bindings, provider_account_id)
            .await
            .map(drop)
            .map_err(DriverError::Internal)
    }
}

impl ClaudeAccountWatch {
    // A settings-only restart keeps the recorded binding. A build move records a fresh one.
    pub(super) fn on_relaunch(mut self, launch: &RuntimeBindingId, is_recorded: bool) -> Self {
        self.launch.clone_from(launch);
        if is_recorded {
            self.binding_id.clone_from(launch);
        }
        self
    }

    /// Whether the provider has yet to answer.
    pub(crate) fn is_waiting(&self) -> bool {
        self.answer.is_some()
    }

    /// Answer once, retaining the move's identity through a possible hand-back.
    pub(crate) fn settle(&mut self, outcome: ClaudeFirstRequest) -> bool {
        let Some(answer) = self.answer.take() else {
            return false;
        };
        answer.send(outcome).unwrap_or(());
        true
    }

    /// Only the process serving this move may hand back its stored binding.
    pub(crate) fn hand_back_binding(
        &self,
        owner: &RuntimeBindingId,
        live: &LiveClaudeSession,
    ) -> Option<RuntimeBindingId> {
        (&self.owner == owner
            && live.resumed_binding_id.as_ref() == Some(&self.launch)
            && live.admitted_provider_account_id() == self.account)
            .then(|| self.binding_id.clone())
    }
}

impl ClaudeRelaunchMark {
    // Only the relaunch that reserved the slot can pass a watch to the new stream.
    pub(super) fn carry_watch(&self, take: impl FnOnce() -> Option<ClaudeAccountWatch>) {
        let mut table = lock(&self.table);
        if let Some(ClaudeRestartStage::Relaunching {
            settled,
            watch,
            stream,
        }) = table.restarting.get_mut(&self.session_id)
            && Arc::ptr_eq(settled, &self.settled)
        {
            // Token replacement sees the draining stream or the staged watch.
            *watch = take();
            *stream = Weak::new();
        }
    }
}

impl ClaudeSessionAccountMoves {
    // Person switches share the final landing. Superseded driver requests are canceled,
    // so a later switch's success or failure never answers an earlier hand-back.
    fn join(&mut self, asked: ClaudeAskedAccountMove) {
        use ClaudeAccountMoveAsker::{HandBack, Person, Token};

        let Some(waiting) = self.next.as_mut() else {
            self.next = Some(asked);
            return;
        };
        if matches!(
            (&waiting.asker, &asked.asker),
            (Person(_), Token(_) | HandBack(_)) | (Token(_), HandBack(_))
        ) {
            return;
        }
        let replaced = std::mem::replace(waiting, asked);
        if matches!(replaced.asker, Person(_)) {
            waiting.joined.push(replaced.landed);
            waiting.joined.extend(replaced.joined);
        }
    }
}

impl ClaudeSessionRestarts {
    /// Arm only the exact launch the move or maintenance restart prepared. Return its
    /// settlement signal so a peer cannot start a turn before this launch is recorded.
    pub(crate) fn watch_account_move(
        &self,
        stream: &Arc<ClaudeSessionStream>,
        binding_id: &RuntimeBindingId,
    ) -> Option<ClaudeSlotSettled> {
        let mut table = lock(&self.table);
        if let Some(ClaudeRestartStage::Relaunching {
            watch,
            stream: starting,
            settled,
        }) = table.restarting.get_mut(&stream.session_id())
            && watch.as_ref().is_none_or(|next| {
                &next.launch == binding_id && stream.account().is_launched_on(&next.account)
            })
        {
            // Registered before spawn reads its token, through installation and recording.
            *starting = Arc::downgrade(stream);
            if let Some(next) = watch.take() {
                stream.watch_first_request(next);
            }
            return Some(Arc::clone(settled));
        }
        None
    }

    // A stream registered for this session may already belong to its successor.
    pub(super) fn live_stream(&self, live: &LiveClaudeSession) -> Option<Arc<ClaudeSessionStream>> {
        let stream = self.establishment.upgrade()?.streams.get(live.session_id)?;
        let (_, admission) = live.account.admission()?;
        stream
            .account()
            .admission()?
            .1
            .ptr_eq(&admission)
            .then_some(stream)
    }

    /// Retire the old credential's watches, including any in transit. Only admissions that
    /// survive their current restart can still need a restart on the new token.
    pub(crate) fn retire_token_watches(
        &self,
        account: &ProviderAccountId,
    ) -> HashMap<SessionId, Weak<()>> {
        let mut table = lock(&self.table);
        let mut admissions = HashMap::new();
        for stage in table.restarting.values_mut() {
            let ClaudeRestartStage::Relaunching { watch, stream, .. } = stage else {
                continue;
            };
            if watch.as_ref().is_some_and(|next| &next.account == account) {
                *watch = None;
            }
            if let Some(stream) = stream.upgrade()
                && let Some((id, admission)) = stream.account().admission()
                && &id == account
            {
                drop(stream.take_first_request_watch());
                admissions.insert(stream.session_id(), admission);
            }
        }
        for live in self.slots.live_sessions() {
            if let Some((id, admission)) = live.account.admission()
                && &id == account
            {
                if let Some(stream) = self.live_stream(&live) {
                    drop(stream.take_first_request_watch());
                }
                admissions.insert(live.session_id, admission);
            }
        }
        admissions
    }

    // A driver request is valid only on its original admission or an explicit continuation
    // of the refused move. Recheck after the home read and again when the turn is released.
    fn move_binding(
        &self,
        live: &LiveClaudeSession,
        account: &ProviderAccountId,
        leg: &ClaudeLegBinding,
        asker: &ClaudeAccountMoveAsker,
    ) -> Option<RuntimeBindingId> {
        match asker {
            ClaudeAccountMoveAsker::Person(_) => Some(leg.binding_id.clone()),
            ClaudeAccountMoveAsker::Token(admission) => {
                let (id, current) = live.account.admission()?;
                (&id == account && current.ptr_eq(admission)).then(|| leg.binding_id.clone())
            }
            ClaudeAccountMoveAsker::HandBack(_) => self
                .live_stream(live)?
                .hand_back_binding(&leg.binding_id, live),
        }
    }

    /// A cold or crash-held conversation has no live process to verify. Require
    /// the original leg, with its own home, before changing the stored payer.
    pub(crate) async fn check_stored_move(
        &self,
        session: &SessionToMove,
    ) -> Result<(), DriverError> {
        let id = session.target.session_id;
        let missing = || session_process_unavailable(id);
        let establishment = self.establishment.upgrade().ok_or_else(missing)?;
        let leg = self
            .engine
            .read_session_leg(
                id,
                crate::DESCRIPTOR.provider_id(),
                session.target.independent_agent,
            )
            .await
            .map_err(DriverError::Internal)?
            .filter(|leg| leg.id == session.binding_id)
            .ok_or_else(missing)?;
        let owner = establishment
            .sources
            .saved_writer(|| Some(self.slots()), id, &leg, WriterRead::Current)
            .await?;
        Ok(require_desktop_writer(id, owner)?)
    }

    /// Wait for a hand-back or token restart. A superseded or retired request returns false.
    /// A binding write or relaunch failure belongs only to the request that attempted it.
    pub(crate) async fn relaunch_on_account(
        self: &Arc<Self>,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        leg: ClaudeLegBinding,
        asker: ClaudeAccountMoveAsker,
    ) -> Result<bool, DriverError> {
        let landing = self
            .ask_account_move(session_id, provider_account_id, leg, asker, None)
            .await;
        match landing.await {
            Ok(result) => result.map(|landing| !landing.is_replaced),
            Err(_superseded) => Ok(false),
        }
    }

    /// Queue a move until the session's turn and any relaunch in progress finish.
    /// Superseded driver requests close their channel without reporting a landing.
    pub(crate) async fn ask_account_move(
        self: &Arc<Self>,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        leg: ClaudeLegBinding,
        asker: ClaudeAccountMoveAsker,
        recorded: Option<oneshot::Receiver<()>>,
    ) -> oneshot::Receiver<Result<ClaudeAccountLanding, DriverError>> {
        let (landed, landing) = oneshot::channel();
        let is_started = loop {
            let settled = {
                let mut table = lock(&self.table);
                let is_driver = !matches!(asker, ClaudeAccountMoveAsker::Person(_));
                // Resolve the owner after a maintenance restart transfers the watch. An old
                // driver request must not displace a newer one in the meantime.
                if is_driver
                    && let Some(ClaudeRestartStage::Relaunching { settled, .. }) =
                        table.restarting.get(&session_id)
                {
                    Arc::clone(settled)
                } else {
                    if table.is_stopped
                        || is_driver
                            && self.slots.live_session(session_id).is_none_or(|live| {
                                self.move_binding(&live, &provider_account_id, &leg, &asker)
                                    .is_none()
                            })
                    {
                        return landing;
                    }
                    let moves = table.pending_account_moves.entry(session_id).or_default();
                    moves.join(ClaudeAskedAccountMove {
                        provider_account_id,
                        leg,
                        asker,
                        landed,
                        recorded,
                        joined: Vec::new(),
                    });
                    // Turn release checks the same table before starting a parked move.
                    let start = !moves.is_relaunching && !self.routes.is_turn_held(session_id);
                    if start {
                        moves.is_relaunching = true;
                    }
                    break start;
                }
            };
            settled.wait().await;
        };
        if is_started {
            self.spawn_account_relaunches(session_id);
        }
        landing
    }

    // Relaunches `session_id` onto the account of each move asked for it, one after another,
    // reading each move's account only as its relaunch begins; a move asked during a relaunch
    // waits for the next, which goes at once unless a turn holds the relaunched process, its
    // release then starting it.
    pub(super) fn spawn_account_relaunches(self: &Arc<Self>, session_id: SessionId) {
        let restarts = Arc::clone(self);
        tokio::spawn(async move {
            while let Some(next) = restarts.next_account_move(session_id).await {
                let asked = next.asked;
                let landed = restarts
                    .relaunch_now_on_account(
                        next.close,
                        &next.relaunching,
                        asked.provider_account_id,
                        asked.leg,
                        asked.asker,
                    )
                    .await;
                answer_account_landing(asked.landed, asked.joined, landed);
                // Keep the reservation through the guarded append. A replacement or a
                // caller that stopped waiting drops its sender and never holds a turn.
                if let Some(recorded) = asked.recorded {
                    let _finished = recorded.await;
                }
                drop(next.relaunching);
            }
        });
    }

    // Inspect the live writer outside the restart table. Only reserve the very
    // process checked. A build restart or a newer launch has to be read again.
    async fn next_account_move(&self, session_id: SessionId) -> Option<ClaudeAccountRelaunch> {
        loop {
            let checked = self
                .after_settlement(session_id, |table, standing| {
                    if table.pending_account_moves.get(&session_id)?.next.is_none() {
                        table.pending_account_moves.remove(&session_id);
                        return None;
                    }
                    Some(standing)
                })
                .await?;
            let permit = if let ClaudeSessionStanding::Live(live) = &checked {
                self.check_live_writer(live).await
            } else {
                Ok(())
            };
            let mut table = lock(&self.table);
            let standing = self.standing_in(&table, session_id);
            match (&standing, &checked) {
                (ClaudeSessionStanding::Live(now), ClaudeSessionStanding::Live(before))
                    if Arc::ptr_eq(now, before) =>
                {
                    if let Err(error) = permit {
                        let asked = table.pending_account_moves.remove(&session_id)?.next?;
                        answer_account_landing(asked.landed, asked.joined, Err(error));
                        return None;
                    }
                }
                (ClaudeSessionStanding::Live(_) | ClaudeSessionStanding::Settling(_), _) => {
                    continue;
                }
                _ => {}
            }
            return self.reserve_account_move(&mut table, session_id, standing);
        }
    }

    // Validate ownership under the same lock as maintenance, token replacement and turn release.
    fn reserve_account_move(
        &self,
        table: &mut ClaudeRestartTable,
        session_id: SessionId,
        standing: ClaudeSessionStanding,
    ) -> Option<ClaudeAccountRelaunch> {
        let mut moves = table.pending_account_moves.remove(&session_id)?;
        let mut asked = moves.next.take()?;
        let reserved = if let ClaudeSessionStanding::Live(live) = standing {
            let binding_id =
                self.move_binding(&live, &asked.provider_account_id, &asked.leg, &asked.asker)?;
            if let ClaudeAccountMoveAsker::HandBack(Err(error)) = asked.asker {
                answer_account_landing(asked.landed, asked.joined, Err(error.into()));
                return None;
            }
            // A run that won the turn keeps its process. Its release starts this queue again.
            let Some(reserved) = self.routes.with_idle_turn(session_id, || {
                self.reserve_relaunch_in(table, &live, Weak::new())
            }) else {
                moves.next = Some(asked);
                moves.is_relaunching = false;
                table.pending_account_moves.insert(session_id, moves);
                return None;
            };
            asked.leg.binding_id = binding_id;
            reserved
        } else {
            None
        };
        let Some((relaunching, close)) = reserved else {
            if matches!(asked.asker, ClaudeAccountMoveAsker::Person(_)) {
                answer_account_landing(
                    asked.landed,
                    asked.joined,
                    Err(session_process_unavailable(session_id).into()),
                );
            }
            return None;
        };
        table.pending_account_moves.insert(session_id, moves);
        Some(ClaudeAccountRelaunch {
            asked,
            close,
            relaunching,
        })
    }

    // Relaunches the session on `provider_account_id`'s account now, under a binding that copies
    // `leg`'s, and answers that binding on that account. The move is recorded once the old process
    // has ended, so a request it ended meanwhile is charged to the account it ran on: a move that
    // cannot be written then resumes the session on its own account and fails with the write's
    // failure. A relaunch that did not land leaves the session and `leg` on an account that is
    // still registered, back on their own where it failed because `provider_account_id` is gone.
    async fn relaunch_now_on_account(
        &self,
        close: ClaudeSlotClose,
        relaunching: &ClaudeRelaunchMark,
        provider_account_id: ProviderAccountId,
        leg: ClaudeLegBinding,
        asker: ClaudeAccountMoveAsker,
    ) -> Result<ClaudeAccountLanding, DriverError> {
        let live = Arc::clone(close.session());
        let session_id = live.session_id;
        let previous = live.admitted_provider_account_id();
        // Only the session directory opens a new binding. Agent runs keep their own
        // binding and use a fresh launch id to distinguish successive refusal watches.
        let is_recorded = live.spawn_bound_legs.agent.is_none();
        let mut relaunch = self.retire_for_relaunch(close, &live).await;
        // The relaunch resumes on the build installed now, so a build move that waited lands here.
        let pending_build = lock(&self.table).pending_build_moves.remove(&session_id);
        // After the process drains, resolve its binding. On a failed read keep the old payer.
        let moved = async {
            let bindings = leg.bindings_to_move(&*self.engine, &live, &asker).await?;
            leg.move_to(bindings.clone(), provider_account_id.clone())
                .await?;
            Ok::<_, DriverError>(bindings)
        }
        .await;
        if let Ok(bindings) = &moved {
            live.account.move_to(provider_account_id.clone());
            if let Some(relaunch) = relaunch.as_mut() {
                relaunch.provider_account_id = provider_account_id.clone();
                if let ClaudeAccountMoveAsker::Person(answer) = asker {
                    relaunching.carry_watch(|| {
                        Some(ClaudeAccountWatch {
                            owner: relaunch.binding_id.clone(),
                            launch: relaunch.binding_id.clone(),
                            binding_id: if is_recorded {
                                relaunch.binding_id.clone()
                            } else {
                                bindings.binding_id.clone()
                            },
                            account: provider_account_id.clone(),
                            answer: Some(answer),
                        })
                    });
                }
            }
        }
        let resumed = self
            .resume(relaunch, is_recorded, ClaudeResumedConversation::Kept)
            .await;
        let target = provider_account_id.clone();
        let (answer, relaunched) = match resumed {
            Err(refusal) => (None, Err(refusal)),
            Ok(answer) => {
                let landing = match &answer.result {
                    DriverResumeResult::Resumed { binding_id, .. } => Ok(ClaudeAccountLanding {
                        binding_id: binding_id.clone(),
                        provider_account_id,
                        previous: previous.clone(),
                        is_replaced: false,
                    }),
                    DriverResumeResult::Failed {
                        failure,
                        provider_failure_detail,
                        ..
                    } => Err(failed_resume_error(
                        failure,
                        provider_failure_detail.as_ref(),
                    )),
                    // The move's relaunch names no live run, so it never defers.
                    DriverResumeResult::Deferred { .. } => {
                        Err(session_process_unavailable(session_id).into())
                    }
                };
                (Some(answer), landing)
            }
        };
        let is_resumed = relaunched.is_ok();
        // Moved back before the session reads down, so a run waiting on it never composes on a
        // target that is gone.
        if !is_resumed
            && let Ok(bindings) = &moved
            && self.is_account_gone(&target).await
            && !self.is_account_gone(&previous).await
        {
            live.account.move_to(previous.clone());
            let mut restore = bindings.clone();
            restore.required_payer = Some(target);
            if let Err(error) = leg.move_to(restore, previous).await {
                tracing::warn!(
                    %session_id,
                    error = &error as &(dyn Error + 'static),
                    "a session whose relaunch failed on a removed account was not moved back"
                );
            }
        }
        if !is_resumed {
            self.report_gone(session_id);
        }
        // A move that was not written leaves the session resumed on its own account.
        let relaunched = moved.and(relaunched);
        let build_change =
            pending_build.and_then(|pending| pending.change.landed_on(&answer.as_ref()?.result));
        if is_recorded && let Some(answer) = answer {
            self.record_relaunch(session_id, answer).await?;
        }
        if let Some(change) = &build_change {
            self.post_notice(
                session_id,
                crate::DESCRIPTOR.update_notice(session_id, change),
            )
            .await;
        }
        relaunched
    }

    /// Moves the account `ended`'s restart starts on to `provider_account_id`'s, while its
    /// settings are still held for it; `false` once the relaunch composed its start or the
    /// session left the restart.
    pub(crate) fn move_held_account(
        &self,
        ended: &Arc<LiveClaudeSession>,
        provider_account_id: ProviderAccountId,
    ) -> bool {
        // Moved under the table's lock, which the relaunch takes before it composes.
        let table = lock(&self.table);
        let is_held = matches!(
            table.restarting.get(&ended.session_id),
            Some(ClaudeRestartStage::Held { ended: held, .. }) if Arc::ptr_eq(held, ended)
        );
        if is_held {
            ended.account.move_to(provider_account_id);
        }
        is_held
    }

    // Whether `provider_account_id` is no longer registered, as an account removed or being
    // removed; any other answer, the driver's establishment gone or a failed read included, is
    // read as registered, which keeps the binding where the relaunch would otherwise leave it.
    async fn is_account_gone(&self, provider_account_id: &ProviderAccountId) -> bool {
        let Some(establishment) = self.establishment.upgrade() else {
            return false;
        };
        matches!(
            establishment
                .sources
                .account_folders(provider_account_id)
                .await,
            Err(AccountFoldersError::NotFound)
        )
    }
}

// Marks the move waiting for `session_id`'s turn as relaunching, where one waits and no relaunch
// runs; answers whether the caller starts that relaunch.
pub(super) fn take_waiting_account_move(
    table: &mut ClaudeRestartTable,
    session_id: SessionId,
) -> bool {
    match table.pending_account_moves.get_mut(&session_id) {
        Some(moves) if !moves.is_relaunching && moves.next.is_some() => {
            moves.is_relaunching = true;
            true
        }
        Some(_) | None => false,
    }
}

// Drops the move waiting for `session_id`'s turn, so each move waiting is told the session is
// gone; a relaunch onto an account that runs keeps its own entry, which it ends.
pub(super) fn drop_waiting_account_move(table: &mut ClaudeRestartTable, session_id: SessionId) {
    let Some(moves) = table.pending_account_moves.get_mut(&session_id) else {
        return;
    };
    moves.next = None;
    if !moves.is_relaunching {
        table.pending_account_moves.remove(&session_id);
    }
}

// Drops every move waiting for a turn, as the daemon stops; the relaunches that run end their own.
pub(super) fn drop_every_waiting_account_move(table: &mut ClaudeRestartTable) {
    table.pending_account_moves.retain(|_, moves| {
        moves.next = None;
        moves.is_relaunching
    });
}

// Answers `landed` with the relaunch's outcome, and each move in `joined` with the same landing as
// replaced, or a copy of the failure.
fn answer_account_landing(
    landed: AccountLandingSender,
    joined: Vec<AccountLandingSender>,
    landing: Result<ClaudeAccountLanding, DriverError>,
) {
    let landing = landing.map_err(Arc::new);
    for waiting in joined {
        let answer = match &landing {
            Ok(landing) => Ok(ClaudeAccountLanding {
                is_replaced: true,
                ..landing.clone()
            }),
            Err(failure) => Err(DriverError::shared(failure)),
        };
        // A move that stopped waiting needs no answer.
        waiting.send(answer).unwrap_or(());
    }
    let answer = landing.map_err(|failure| DriverError::shared(&failure));
    landed.send(answer).unwrap_or(());
}
