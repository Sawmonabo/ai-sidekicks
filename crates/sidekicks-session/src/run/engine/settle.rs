//! How a run ends outside its provider's own report: for an interrupt accepted earlier, when the
//! provider process under it exits on its own, and when a restart left it live and recovery could
//! not resume it or resumed it with its turn gone, or the person's stop of the service found it
//! live, its waiting messages ending in its write; and how a restart ends the open turns of a run
//! that had already ended. Each run's end carries the end of its open turn in the same write; a
//! process's exit and a restart's settle end every older open turn on its own first, oldest first.
//! A turn a limit cut ends with that limit, read from the engine's own cut first, then from the
//! limit's intervention row, the cut's one mark in the log, so the live path and a restart give a
//! turn one cause, except where the turn's end races its stop's row.

use std::borrow::Cow;
use std::iter;
use std::sync::LazyLock;

use rusqlite::named_params;
use rusqlite::types::Value;
use sidekicks_contracts::event::envelope::EventCategory;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::run::control::RunFailureCategory;
use sidekicks_contracts::run::events::{TurnEndCause, TurnEndOrigin};
use sidekicks_contracts::run::failure_cause::{DaemonFailureOrigin, RunFailureCause};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::RunLimit;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::run::state_entry::{ProviderProcessExit, RunStateEntry};
use sidekicks_provider::run::turn_end::TurnOutcome;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::schema::RUN_TERMINAL_EVENT_TYPES_SQL;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::events::session::append_lock::SessionAppendHold;
use sidekicks_store::events::session::appender::SessionEventDraftError;

use crate::interventions::unresolved::settle_pending_interrupts;
use crate::queue_store::{QueueItemReader, QueueItemRecord};
use crate::run::engine::errors::RunEngineError;
use crate::run::engine::limits::limit_run_end;
use crate::run::engine::turns::TurnEnd;
use crate::run::engine::{RunEngine, settled};
use crate::run::provider_choice::run_end::{WaitingRefusal, read_waiting_refusal};
use crate::run::provider_choice::{ChoiceDialog, refused_end};
use crate::run::read::{LiveRun, RunRead, RunStateReader, read_helper_lead};
use crate::run::refusals::RunRefusal;
use crate::run::restart::{
    RestartDecision, RestartFacts, RestartSettlement, RestartTurnEnd, decide_restart_settlement,
    decide_stop_settlement, limit_turn_cause, no_pending_interrupt_statement,
    no_waiting_item_statement, read_restart_facts, read_run_stops, settlement_by_stops,
};
use crate::run::state_change::{RunStateChange, RunWriteCompanions, RunWriteError};

// The position among an interrupt end's companions of its guard that the run has not ended since
// the interrupt was accepted: the first of the caller's companions, before the verdict's.
const INTERRUPT_END_SINCE_GUARD_COMPANION_INDEX: usize = 0;

// A terminal record of the run past a version, read by the event's own run columns and the
// stored category word, spelled as the unique index on terminal records spells its predicate.
static SELECT_TERMINAL_SINCE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM session_events
  WHERE category = '{}'
    AND type IN ({})
    AND run_id = @run_id
    AND run_version > @run_version
  LIMIT 1",
        EventCategory::RunLifecycle.as_str(),
        *RUN_TERMINAL_EVENT_TYPES_SQL
    )
});

/// A positive provider receipt authorizes admission. Unreadable items
/// stay out of automatic delivery and the returned draft.
#[derive(Default)]
pub struct WaitingReceipts {
    /// Messages the provider took.
    pub taken: Vec<QueueItemId>,
    /// Messages whose delivery could not be confirmed or excluded.
    pub unreadable: Vec<QueueItemId>,
}

/// Build the end of each message in the same write as its run's stop.
pub type WaitingMessagesEnd = fn(
    &[QueueItemRecord],
    RunId,
    &WaitingReceipts,
    &WireInstant,
) -> Result<RunWriteCompanions, SessionEventDraftError>;

/// Who settles a run a restart or the person's stop of the service left live, and what that caller
/// adds to each attempt's write.
pub(super) enum SettleCaller<'detail> {
    /// A restart's settle, whose `failed` end carries the provider's own words where it gave any.
    Restart {
        /// The provider's words a `failed` end carries.
        provider_words: Option<&'detail FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
        /// The queue outcome of an opening left in flight.
        companions: RunWriteCompanions,
    },
    /// A resume that found the run's turn gone, whose caller's companions, given once, ride each
    /// attempt's write.
    TurnGone {
        /// The caller's companions.
        companions: RunWriteCompanions,
    },
    /// The person's stop of the service, which ends the run's waiting messages in its write, built
    /// at each attempt from the messages that attempt read and those the run's provider took.
    Stop {
        /// The builder of the messages' ends.
        end_waiting: WaitingMessagesEnd,
        /// The provider's delivery evidence for waiting messages.
        receipts: &'detail WaitingReceipts,
    },
}

impl SettleCaller<'_> {
    // The provider's words a `failed` end carries, where it gave any; `None` for a caller that
    // ends no run failed, since only a restart's own table does.
    #[expect(
        clippy::option_option,
        reason = "outer None means no failed run, inner None means no provider words"
    )]
    fn restart_words(&self) -> Option<Option<&FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>> {
        match self {
            Self::Restart { provider_words, .. } => Some(*provider_words),
            Self::TurnGone { .. } | Self::Stop { .. } => None,
        }
    }
}

/// A settle's end: the run as the settle leaves it, and whether the settle's own write landed,
/// with what its caller added to it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct RunSettled {
    /// The run as the settle leaves it.
    pub(super) run: RunRead,
    /// Whether the settle's write landed; a run left as it is, or ended by another write, wrote
    /// none.
    pub(super) is_written: bool,
}

// What one attempt of a settle read beside the run's facts, in the same read: the refusal choice
// the run waits on, and under a Stop the messages waiting for the run.
#[derive(Default)]
struct SettleAttemptRead {
    waiting_refusal: Option<WaitingRefusal>,
    waiting_items: Vec<QueueItemRecord>,
}

impl RunEngine {
    /// Ends the run for an applied or degraded interrupt accepted at `accepted_run_version`, with
    /// `verdict` in the same write: for a person's, `failed` (`refused`) with the refusal choice
    /// settled `canceled` where the run waits on that choice, else `interrupted`, and for the
    /// daemon's own the end `limit` gives, with `cut_turn`, the turn its row names, ended
    /// interrupted with the limit of its cuts the engine holds, else of the log's rows, else
    /// `limit`; on a run that reads ended, that turn still takes the limit's end, written on its
    /// own. Returns `true`, or `false` with no change of the run written when it ended since that
    /// version, the caller then recording the verdict alone; fails as the reads and
    /// [`RunEngine::transition`] do.
    pub async fn end_run_for_interrupt(
        &self,
        run_id: RunId,
        accepted_run_version: i64,
        limit: Option<RunLimit>,
        cut_turn: Option<SafeInt<1>>,
        verdict: RunWriteCompanions,
    ) -> Result<bool, RunEngineError> {
        let mut companions = verdict;
        companions.statements.insert(
            INTERRUPT_END_SINCE_GUARD_COMPANION_INDEX,
            no_terminal_since_statement(&run_id, accepted_run_version),
        );
        let ended = match limit {
            None => {
                let mut is_read_again = false;
                loop {
                    let mut attempt = companions.clone();
                    let (change, refusal_guard_index) =
                        self.person_interrupt_end(run_id, &mut attempt).await?;
                    match self.change(change, attempt, None).await {
                        // The person answered the refusal choice since the read: read once more.
                        Err(RunEngineError::Change(RunWriteError::CompanionRefused {
                            companion_index,
                            ..
                        })) if !is_read_again && Some(companion_index) == refusal_guard_index => {
                            is_read_again = true;
                        }
                        ended => break ended,
                    }
                }
            }
            Some(limit) => {
                let run = self.require_run(run_id).await?;
                let turn_end = match cut_turn {
                    Some(turn_number) => {
                        let limit_end = TurnOutcome::Interrupted(Some(limit_turn_cause(limit)));
                        Some(TurnEnd {
                            turn_number,
                            origin: TurnEndOrigin::Daemon,
                            outcome: self
                                .cut_outcome_of_ended_run(run_id, turn_number, limit_end)
                                .await?,
                        })
                    }
                    None => None,
                };
                self.change_with_turn_end(
                    RunStateChange::new(run_id, limit_run_end(limit)),
                    companions,
                    &run,
                    turn_end,
                    None,
                )
                .await
            }
        };
        match ended {
            Ok(_run) => Ok(true),
            Err(
                RunEngineError::Refused(RunRefusal::AlreadyEnded { .. })
                | RunEngineError::Change(RunWriteError::CompanionRefused {
                    companion_index: INTERRUPT_END_SINCE_GUARD_COMPANION_INDEX,
                    ..
                }),
            ) => Ok(false),
            Err(error) => Err(error),
        }
    }

    // A person's interrupt's end of `run_id`, from one read: `failed` (`refused`) where the run
    // waits on the refusal choice, which `companions` then settle `canceled` with its guard last,
    // that guard's position returned beside the end; else `interrupted`.
    async fn person_interrupt_end(
        &self,
        run_id: RunId,
        companions: &mut RunWriteCompanions,
    ) -> Result<(RunStateChange, Option<usize>), RunEngineError> {
        let waiting_refusal = self
            .pool
            .read(
                ReadLength::Short,
                move |reader| match RunStateReader::new(reader).read_run(&run_id)? {
                    Some(run) if run.state == RunState::WaitingForInput => {
                        read_waiting_refusal(reader, run.session_id, run_id)
                    }
                    _ => Ok(None),
                },
            )
            .await?;
        let Some(refusal) = waiting_refusal else {
            let interrupted = RunStateEntry::Interrupted {
                intended_close: None,
                trigger: None,
            };
            return Ok((RunStateChange::new(run_id, interrupted), None));
        };
        companions.statements.push(refusal.settlement.guard);
        companions.preceding_events.push(refusal.settlement.event);
        companions.settled_choices.push(ChoiceDialog::Refusal);
        Ok((
            refused_end(run_id, refusal.cause),
            Some(companions.statements.len() - 1),
        ))
    }

    /// Whether `run_id` has ended since `run_version`, read from its terminal records, a run
    /// ended and continued since included. Fails as the read fails.
    pub(crate) async fn has_ended_since(
        &self,
        run_id: RunId,
        run_version: i64,
    ) -> Result<bool, RunEngineError> {
        self.pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, RunEngineError>(reader.prepare_cached(&SELECT_TERMINAL_SINCE_SQL)?.exists(
                    named_params! {
                        "@run_id": run_id.text().as_str(),
                        "@run_version": run_version,
                    },
                )?)
            })
            .await
    }

    /// Ends the turns a provider process left when it ended on its own: the run, and each run the
    /// provider dispatched beneath it as its own subagent, at any depth, that is live or holds a
    /// turn with no end, each in its own write: a live run settles by its stops, else fails, a lead
    /// with the exit and a provider's own helper as one its lead's process ended, and every open
    /// turn ends interrupted with the limit that cut it, else failed with the exit. Every run is
    /// ended before the failures return, together.
    pub(crate) async fn end_turn_on_process_exit(
        &self,
        run_id: RunId,
        process_exit: ProviderProcessExit,
    ) -> Result<(), RunEngineError> {
        self.end_turns_on_process_end(
            run_id,
            RunProcessEnd::Exited(&process_exit),
            "ending the turns of a run and its provider's subagents on their process's exit",
        )
        .await
    }

    /// Ends the turns a provider process left when the daemon closed its session, as
    /// [`Self::end_turn_on_process_exit`] ends them, except that a live run settles by its stops,
    /// else ends interrupted, its end marked as the daemon's intended close, and an open turn no
    /// limit cut ends interrupted.
    pub(crate) async fn end_turn_on_close(&self, run_id: RunId) -> Result<(), RunEngineError> {
        self.end_turns_on_process_end(
            run_id,
            RunProcessEnd::Closed,
            "ending the turns of a run and its provider's subagents as their session closed",
        )
        .await
    }

    // Ends `run_id` and each run its provider dispatched beneath it that is unsettled, each in its
    // own write, as `end` decides, a provider's own helper, `run_id` among them where it is one, as
    // its lead's end reaches it; every run is ended before the failures return, together.
    async fn end_turns_on_process_end(
        &self,
        run_id: RunId,
        end: RunProcessEnd<'_>,
        what: &'static str,
    ) -> Result<(), RunEngineError> {
        let (is_helper, subagents) = self
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, RunEngineError>((
                    read_helper_lead(reader, &run_id)?.is_some(),
                    RunStateReader::new(reader).list_unsettled_provider_subagents(&run_id)?,
                ))
            })
            .await?;
        let helper_end = end.helper_end();
        let run_end = if is_helper { helper_end } else { end };
        let mut outcomes = Vec::with_capacity(1 + subagents.len());
        let helper_ends = subagents.into_iter().map(|subagent| (subagent, helper_end));
        for (ended_run_id, ended_run_end) in iter::once((run_id, run_end)).chain(helper_ends) {
            outcomes.push(self.end_on_process_end(ended_run_id, ended_run_end).await);
        }
        settled(outcomes, what)
    }

    /// One run's end when its provider process ended. A live run settles as a restart settles it
    /// by its stops, else fails with the exit, as one its lead's process ended where it is a
    /// provider's own helper, or, on a close, ends interrupted: its newest open
    /// turn's end rides that write and every older one is written before it. Pending interrupts
    /// settle in that write. Unaccepted priority sends and draft returns expire. A new pending
    /// row refuses the write, which reads the run again and decides once more.
    /// A run resting, ended or queued keeps its state and its
    /// rows, its open turns ended on their own. A turn a limit cut, by the engine's cut or a row of
    /// the log, ends interrupted with that limit, every other `agent.turn.failed` with the exit, or
    /// `agent.turn.interrupted` on a close. Fails as the reads fail and as
    /// [`RunEngine::transition`] does, the second refusal returned.
    async fn end_on_process_end(
        &self,
        run_id: RunId,
        end: RunProcessEnd<'_>,
    ) -> Result<(), RunEngineError> {
        let (uncut_end, intended_close) = match end {
            RunProcessEnd::Exited(_) | RunProcessEnd::LeadExited => {
                (TurnOutcome::Failed(Some(TurnEndCause::ProcessExit)), None)
            }
            RunProcessEnd::Closed => (TurnOutcome::Interrupted(None), Some(True::default())),
        };
        let mut is_read_again = false;
        loop {
            let run = self.require_run(run_id).await?;
            let open_turns = self.read_open_turns(run_id).await?;
            let turn_cuts = self.read_run_turn_cuts(run_id).await?;
            if run.state.is_terminal() || run.state == RunState::Queued {
                if let Some(turn_end) = self
                    .end_open_turns(
                        run_id,
                        &run,
                        &open_turns,
                        &turn_cuts,
                        uncut_end,
                        false,
                        None,
                    )
                    .await?
                {
                    self.record_turn_end_alone(run_id, &run, turn_end, false, None)
                        .await?;
                }
                return Ok(());
            }
            let (pending_interrupts, owed_limit) = self
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, RunEngineError>(read_run_stops(reader, &run_id)?)
                })
                .await?;
            let change = settlement_change(
                run_id,
                settlement_by_stops(&pending_interrupts, owed_limit),
                intended_close,
                || match end {
                    RunProcessEnd::Exited(process_exit) => RunStateChange {
                        failure_category: Some(RunFailureCategory::ProviderFailure),
                        ..RunStateChange::new(
                            run_id,
                            RunStateEntry::Failed {
                                intended_close: None,
                                failure_cause: None,
                                provider_failure_detail: None,
                                process_exit: Some(Box::new(process_exit.clone())),
                            },
                        )
                    },
                    RunProcessEnd::LeadExited => RunStateChange {
                        failure_category: Some(RunFailureCategory::ProviderFailure),
                        ..RunStateChange::new(
                            run_id,
                            RunStateEntry::Failed {
                                intended_close: None,
                                failure_cause: Some(RunFailureCause::LeadProcessEnded {
                                    origin: DaemonFailureOrigin::Value,
                                }),
                                provider_failure_detail: None,
                                process_exit: None,
                            },
                        )
                    },
                    RunProcessEnd::Closed => RunStateChange::new(
                        run_id,
                        RunStateEntry::Interrupted {
                            intended_close,
                            trigger: None,
                        },
                    ),
                },
            );
            let mut companions = settle_pending_interrupts(
                run_id,
                run.session_id,
                change.entry.state().into(),
                &pending_interrupts,
            )?;
            companions
                .statements
                .push(no_pending_interrupt_statement(&run_id));
            let turn_end = self
                .end_open_turns(
                    run_id,
                    &run,
                    &open_turns,
                    &turn_cuts,
                    uncut_end,
                    false,
                    None,
                )
                .await?;
            match self
                .change_with_turn_end(change, companions, &run, turn_end, None)
                .await
            {
                // An interrupt moved or asked for since the read: read the run and its stops
                // again, once.
                Err(RunEngineError::Change(RunWriteError::CompanionRefused { .. }))
                    if !is_read_again =>
                {
                    is_read_again = true;
                }
                settled => return settled.map(drop),
            }
        }
    }

    /// Settles a run a restart left live that recovery could not resume, without a driver, as
    /// `decide_restart_settlement` decides, a run it leaves returned as it is: its end or a lead's
    /// pause reached, every pending interrupt settled, and its open turns' ends, each a limit's
    /// row names with that limit and every other with `daemonRestart`, guarded on no interrupt
    /// appearing since, a `failed` end carrying `provider_words`, the provider's own, where the
    /// provider gave any. The caller reads `is_stopping` before any run of the session settles,
    /// since a lead's own settle discharges the stop its helper waits on. An interrupt that
    /// moved or appeared since the facts were read refuses the write, and the run and its
    /// facts are read again once.
    /// The caller's `companions` commit in the same write as the end.
    /// Every write goes under `hold` where the caller holds the run's session, and an end written
    /// under it owes its terminal hooks until the caller hands the hold to
    /// [`RunEngine::release_session_hold`]. Fails as [`RunEngine::transition`] does, the second
    /// refusal returned.
    pub async fn settle_run_after_restart(
        &self,
        run: &LiveRun,
        is_stopping: bool,
        provider_words: Option<&FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
        companions: RunWriteCompanions,
        hold: Option<&SessionAppendHold>,
    ) -> Result<RunRead, RunEngineError> {
        self.settle_after_restart(
            run,
            decide_restart_settlement,
            is_stopping,
            &SettleCaller::Restart {
                provider_words,
                companions,
            },
            hold,
        )
        .await
        .map(|settled| settled.run)
    }

    /// Settles a run the person's stop of the service found live, without a driver, as
    /// `decide_stop_settlement` decides, a run it leaves returned as it is, as
    /// [`RunEngine::settle_run_after_restart`] settles a run, except that its open turns end with
    /// `daemonStop`, no run ends failed with words, and the messages waiting for the run end in its
    /// write as `end_waiting` builds them from those the attempt read and the provider receipts,
    /// guarded last on no message waiting that it did not read. Any refusal
    /// of the write, a message queued or one that left since the read among them, reads the run,
    /// its facts and its messages again once. Fails as [`RunEngine::transition`] does, the second
    /// refusal returned.
    pub async fn settle_run_at_stop(
        &self,
        run: &LiveRun,
        end_waiting: WaitingMessagesEnd,
        receipts: &WaitingReceipts,
        hold: Option<&SessionAppendHold>,
    ) -> Result<RunRead, RunEngineError> {
        // The Stop's table reads no lead's stop for a helper, so no stopping read is taken.
        self.settle_after_restart(
            run,
            decide_stop_settlement,
            false,
            &SettleCaller::Stop {
                end_waiting,
                receipts,
            },
            hold,
        )
        .await
        .map(|settled| settled.run)
    }

    /// Settles `run`, a run a restart or the person's stop of the service left live, as `decide`
    /// decides from its facts and `is_stopping`, as [`RunEngine::settle_run_after_restart`]
    /// settles it, with what `caller` adds to each attempt's write, and answers whether that write
    /// landed. Fails as [`RunEngine::transition`] does, the second refusal returned.
    pub(super) async fn settle_after_restart(
        &self,
        run: &LiveRun,
        decide: impl Fn(&LiveRun, &RestartFacts) -> Option<RestartDecision> + Sync,
        is_stopping: bool,
        caller: &SettleCaller<'_>,
        hold: Option<&SessionAppendHold>,
    ) -> Result<RunSettled, RunEngineError> {
        let mut read = run.clone();
        let mut is_read_again = false;
        let lists_waiting = matches!(caller, SettleCaller::Stop { .. });
        loop {
            let facts_of = read.clone();
            let (facts, attempt_read) = self
                .pool
                .read(ReadLength::Short, move |reader| {
                    let mut facts = read_restart_facts(reader, &facts_of, is_stopping)?;
                    let waiting_refusal = if facts.is_refusal_waiting {
                        read_waiting_refusal(reader, facts_of.run.session_id, facts_of.run_id)?
                    } else {
                        None
                    };
                    // The facts take the refusal this read holds, settled since the first or not.
                    facts.is_refusal_waiting = waiting_refusal.is_some();
                    let waiting_items = if lists_waiting {
                        QueueItemReader::new(reader).list_waiting_for_run(&facts_of.run_id)?
                    } else {
                        Vec::new()
                    };
                    Ok::<_, RunEngineError>((
                        facts,
                        SettleAttemptRead {
                            waiting_refusal,
                            waiting_items,
                        },
                    ))
                })
                .await?;
            #[cfg(any(test, feature = "test-support"))]
            self.restart_facts_pause.pass().await;
            let decision = decide(&read, &facts);
            match self
                .settle_run_from_facts(&read, &facts, decision, caller, attempt_read, hold)
                .await
            {
                Err(RunEngineError::Change(RunWriteError::CompanionRefused { .. }))
                    if !is_read_again =>
                {
                    is_read_again = true;
                    let now = self.require_run(read.run_id).await?;
                    if now.state.is_terminal() {
                        return Ok(RunSettled {
                            run: now,
                            is_written: false,
                        });
                    }
                    read.run = now;
                }
                settled => return settled,
            }
        }
    }

    // The settle of `run` as `decision`, decided from `facts` and `attempt_read` read before its
    // write, with what `caller` adds, written from the state `run` read: a run that moved since is
    // left as it now is, its write not landed.
    async fn settle_run_from_facts(
        &self,
        run: &LiveRun,
        facts: &RestartFacts,
        decision: Option<RestartDecision>,
        caller: &SettleCaller<'_>,
        attempt_read: SettleAttemptRead,
        hold: Option<&SessionAppendHold>,
    ) -> Result<RunSettled, RunEngineError> {
        let left = || RunSettled {
            run: run.run.clone(),
            is_written: false,
        };
        let Some(decision) = decision else {
            self.expire_lost_stops(run, &facts.pending_interrupts, hold)
                .await?;
            return Ok(left());
        };
        let run_id = run.run_id;
        let SettleAttemptRead {
            waiting_refusal,
            waiting_items,
        } = attempt_read;
        let change = settlement_change(run_id, Some(decision.settlement), None, || {
            if decision.settlement == RestartSettlement::Refused {
                let refusal = waiting_refusal
                    .as_ref()
                    .expect("a refused settle is decided only on a refusal its read found waiting");
                return refused_end(run_id, refusal.cause.clone());
            }
            let provider_words = caller
                .restart_words()
                .expect("the Stop's table and a gone turn's end no run failed");
            RunStateChange {
                failure_category: Some(RunFailureCategory::ProviderFailure),
                recovery_condition: Some(RecoveryCondition::RecoveryNeeded),
                ..RunStateChange::new(
                    run_id,
                    RunStateEntry::Failed {
                        intended_close: None,
                        failure_cause: None,
                        provider_failure_detail: provider_words.cloned(),
                        process_exit: None,
                    },
                )
            }
        });
        let change = RunStateChange {
            expected_state: Some(run.run.state),
            ..change
        };
        let mut companions = settle_pending_interrupts(
            run_id,
            run.run.session_id,
            change.entry.state().into(),
            &facts.pending_interrupts,
        )?;
        companions
            .statements
            .push(no_pending_interrupt_statement(&run_id));
        // A refused end settles the refusal choice `canceled` itself, so the run's end leaves it.
        if decision.settlement == RestartSettlement::Refused
            && let Some(refusal) = waiting_refusal
        {
            companions.statements.push(refusal.settlement.guard);
            companions.preceding_events.push(refusal.settlement.event);
            companions.settled_choices.push(ChoiceDialog::Refusal);
        }
        let is_stop = match caller {
            SettleCaller::Restart {
                companions: added, ..
            }
            | SettleCaller::TurnGone { companions: added } => {
                add_caller_companions(&mut companions, added.clone());
                false
            }
            SettleCaller::Stop {
                end_waiting,
                receipts,
            } => {
                add_caller_companions(
                    &mut companions,
                    end_waiting(&waiting_items, run_id, receipts, &WireInstant::now())?,
                );
                true
            }
        };
        let is_queued = run.run.state == RunState::Queued;
        // Last, so a message queued since the read refuses the write whatever the caller added;
        // under a Stop every run takes it, since its write ends the run's waiting messages.
        let waiting_guard_index = (is_queued || is_stop).then(|| {
            companions
                .statements
                .push(no_waiting_item_statement(&run_id));
            companions.statements.len() - 1
        });
        // A restart leaves a queued run a message queued since its read starts; a Stop reads again.
        let left_guard_index = waiting_guard_index.filter(|_| !is_stop);
        let turn_end = match decision.open_turn_end {
            Some(uncut_end) => {
                let open_turns = self.read_open_turns(run_id).await?;
                self.end_open_turns(
                    run_id,
                    &run.run,
                    &open_turns,
                    &facts.turn_cuts,
                    daemon_turn_outcome(uncut_end, decision.turn_cause),
                    false,
                    hold,
                )
                .await?
            }
            None => None,
        };
        match self
            .change_with_turn_end(change, companions, &run.run, turn_end, hold)
            .await
        {
            Ok(settled) => Ok(RunSettled {
                run: settled,
                is_written: true,
            }),
            // A message queued for the run since its facts were read starts it, so it is left.
            Err(RunEngineError::Change(RunWriteError::CompanionRefused {
                companion_index,
                ..
            })) if Some(companion_index) == left_guard_index => Ok(left()),
            // The run moved from the state its facts were read in, so it is left as it is now; a
            // move the table refuses from that very state is the settle's own failure.
            Err(RunEngineError::Refused(RunRefusal::InvalidTransition { from_state, .. }))
                if from_state != run.run.state =>
            {
                Ok(left())
            }
            Err(RunEngineError::Refused(RunRefusal::AlreadyEnded { .. })) => Ok(left()),
            Err(error) => Err(error),
        }
    }

    /// Ends after a restart every open turn of each ended run in `run_ids`, oldest first, each on
    /// its own as the daemon's report held to its run's version, interrupted with the limit of a
    /// row naming it else `daemonRestart`, a run that reads live left to its own ends. Every run
    /// is tried before the failures, from the reads and the writes, return together.
    pub async fn end_open_turns_of_ended_runs(
        &self,
        run_ids: &[RunId],
    ) -> Result<(), RunEngineError> {
        let mut outcomes = Vec::with_capacity(run_ids.len());
        for &run_id in run_ids {
            let ended = match self.require_run(run_id).await {
                Ok(run) => self.end_open_turns_of_ended_run(run_id, &run).await,
                Err(error) => Err(error),
            };
            outcomes.push(ended);
        }
        settled(
            outcomes,
            "ending the open turns of runs that had ended before the restart",
        )
    }

    // The open turns of `run_id`, read as `run`, each ended on its own after a restart while the
    // run is still ended at that version.
    async fn end_open_turns_of_ended_run(
        &self,
        run_id: RunId,
        run: &RunRead,
    ) -> Result<(), RunEngineError> {
        if !run.state.is_terminal() {
            return Ok(());
        }
        let turn_cuts = self.read_run_turn_cuts(run_id).await?;
        let open_turns = self.read_open_turns(run_id).await?;
        let uncut_end =
            daemon_turn_outcome(RestartTurnEnd::Interrupted, TurnEndCause::DaemonRestart);
        if let Some(turn_end) = self
            .end_open_turns(run_id, run, &open_turns, &turn_cuts, uncut_end, true, None)
            .await?
        {
            self.record_turn_end_alone(run_id, run, turn_end, true, None)
                .await?;
        }
        Ok(())
    }
}

// How a run's provider process ended under it: on its own, under a lead or under a provider's own
// helper, whose lead's end carries the exit, or closed by the daemon with its session.
#[derive(Clone, Copy)]
enum RunProcessEnd<'exit> {
    Exited(&'exit ProviderProcessExit),
    LeadExited,
    Closed,
}

impl RunProcessEnd<'_> {
    // How the end reaches a provider's own helper running in the process.
    fn helper_end(self) -> Self {
        match self {
            Self::Exited(_) | Self::LeadExited => Self::LeadExited,
            Self::Closed => Self::Closed,
        }
    }
}

// The change that settles `run_id` as `settlement` decides, an interrupted or stopped end carrying
// `intended_close`, a reached pause moving it to `paused`; `None`, a `failed` or a refused
// settlement takes `fallback_change`: the exit's failure, the close's interruption, or a settle's
// failed end.
fn settlement_change(
    run_id: RunId,
    settlement: Option<RestartSettlement>,
    intended_close: Option<True>,
    fallback_change: impl FnOnce() -> RunStateChange,
) -> RunStateChange {
    match settlement {
        Some(RestartSettlement::Interrupted { trigger }) => RunStateChange::new(
            run_id,
            RunStateEntry::Interrupted {
                intended_close,
                trigger,
            },
        ),
        Some(RestartSettlement::Stopped { trigger }) => RunStateChange::new(
            run_id,
            RunStateEntry::Stopped {
                intended_close,
                trigger: Some(trigger),
            },
        ),
        Some(RestartSettlement::Paused) => RunStateChange::new(run_id, RunStateEntry::Paused),
        Some(RestartSettlement::Failed | RestartSettlement::Refused) | None => fallback_change(),
    }
}

/// How a restart or the person's stop of the service ends an open turn no limit cut: as
/// `uncut_end` with `cause`.
pub(super) fn daemon_turn_outcome(uncut_end: RestartTurnEnd, cause: TurnEndCause) -> TurnOutcome {
    match uncut_end {
        RestartTurnEnd::Interrupted => TurnOutcome::Interrupted(Some(cause)),
        RestartTurnEnd::Failed => TurnOutcome::Failed(Some(cause)),
    }
}

// Adds `added`, a caller's companions, after those `companions` holds. A caller outside this crate
// sets no leading event.
fn add_caller_companions(companions: &mut RunWriteCompanions, added: RunWriteCompanions) {
    let RunWriteCompanions {
        cancel_before_queue,
        statements,
        preceding_events,
        leading_event: _,
        settled_interventions,
        interrupt_releases,
        settled_choices,
    } = added;
    if cancel_before_queue.is_some() {
        companions.cancel_before_queue = cancel_before_queue;
    }
    companions.statements.extend(statements);
    companions.preceding_events.extend(preceding_events);
    companions
        .settled_interventions
        .extend(settled_interventions);
    companions.interrupt_releases.extend(interrupt_releases);
    companions.settled_choices.extend(settled_choices);
}

// Holds only while the run has written no terminal after `run_version`.
fn no_terminal_since_statement(run_id: &RunId, run_version: i64) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(SELECT_TERMINAL_SINCE_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@run_id", run_id.text().as_str()),
            (Cow::Borrowed("@run_version"), Value::Integer(run_version)),
        ]),
        expected_row_count: Some(0),
    }
}

#[cfg(test)]
mod tests;
