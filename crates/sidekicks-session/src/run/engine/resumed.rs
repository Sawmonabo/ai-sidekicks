//! A live run a restart's resume found again: re-armed from its log before the resume, so the
//! engine holds its open turn's step count, the limit it owes and its turns' cuts as it held them
//! before the restart; and finalized after the resume from its state before the restart and what
//! its provider holds of its turn.

use std::error::Error;
use std::sync::{Arc, LazyLock};

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::events::TurnEndCause;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::session_control::{ProviderTurnAnswer, ResumedRequests};
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::safe_int_column;
use sidekicks_store::events::session::append_lock::SessionAppendHold;
use sidekicks_store::events::session::insert::TOOL_CALL_ID_PAYLOAD_KEY;
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_workspace::run_setup_gates::RunSetupContext;

use crate::console_state::read_session_max_steps_per_turn;
use crate::run::engine::RunEngine;
use crate::run::engine::errors::RunEngineError;
use crate::run::engine::settle::{SettleCaller, daemon_turn_outcome};
use crate::run::engine::turns::StepCount;
use crate::run::engine::turns::guards::turn_holds_no_end_sql;
use crate::run::read::grants::read_run_grant;
use crate::run::read::{LiveRun, RunStateReader};
use crate::run::refusals::RunRefusal;
use crate::run::restart::{
    RestartTurnEnd, ResumedRunFinalized, ResumedRunMove, decide_resumed_move,
    decide_turn_gone_settlement, read_owed_limit, read_run_stops, read_turn_cuts,
    settlement_by_stops,
};
use crate::run::state_change::{RunStateChange, RunWriteCompanions};

// The run's newest open turn, with the tool calls of the run that ended after its start, each a
// step, and whether the step limit was reached after its start. A step is counted at its tool
// call's end, so a call still running at the restart is counted once, when it ends. A step is a
// call, not a row: a call the daemon settled and its provider's later ending count once, and a
// row naming no call counts one.
static SELECT_OPEN_TURN_STEPS_SQL: LazyLock<String> = LazyLock::new(|| {
    let started = SessionEventType::AgentTurnStarted;
    let completed = SessionEventType::AgentToolCallCompleted;
    let failed = SessionEventType::AgentToolCallFailed;
    let reached = SessionEventType::AgentRunStepLimitReached;
    format!(
        "SELECT started.turn_number,
    (SELECT COUNT(DISTINCT COALESCE(
        json_extract(step.payload, '$.{TOOL_CALL_ID_PAYLOAD_KEY}'), step.sequence))
      FROM session_events AS step
      WHERE step.run_id = started.run_id
        AND step.sequence > started.sequence
        AND ((step.category = '{completed_category}' AND step.type = '{completed}')
          OR (step.category = '{failed_category}' AND step.type = '{failed}'))),
    EXISTS (SELECT 1 FROM session_events AS reached
      WHERE reached.run_id = started.run_id
        AND reached.sequence > started.sequence
        AND reached.category = '{reached_category}'
        AND reached.type = '{reached}')
  FROM session_events AS started
  WHERE started.category = '{started_category}'
    AND started.type = '{started}'
    AND started.run_id = @run_id
    AND {no_end}
  ORDER BY started.turn_number DESC
  LIMIT 1",
        completed = completed.as_str(),
        completed_category = completed.category().as_str(),
        failed = failed.as_str(),
        failed_category = failed.category().as_str(),
        reached = reached.as_str(),
        reached_category = reached.category().as_str(),
        started = started.as_str(),
        started_category = started.category().as_str(),
        no_end = turn_holds_no_end_sql(),
    )
});

// The newest open turn of a run as its log shows it: its steps since its start, and whether its
// step limit was reached.
struct OpenTurnSteps {
    turn_number: SafeInt<1>,
    steps: u64,
    is_step_limit_reached: bool,
}

impl RunEngine {
    /// Prepares guarded cancellations for the questions, plans and provider choices the
    /// interrupted or vanished turn left behind, in the recovery question's own transaction.
    pub async fn recovery_wait_write(
        &self,
        run_id: RunId,
        retained: &ResumedRequests,
    ) -> Result<RunWriteCompanions, RunEngineError> {
        let mut write = RunWriteCompanions::default();
        crate::questions::run_end::settle_held_requests(
            &self.pool,
            &self.plan_holds,
            &self.held_choice_answers,
            run_id,
            if retained.interrupted {
                RunState::Interrupted
            } else {
                RunState::Failed
            },
            Some(&retained.questions),
            &mut write,
        )
        .await?;
        Ok(write)
    }

    // Keep the run's own agent, account and checkout. A later correction of a
    // parent link cannot transfer authority to an existing helper.
    pub(super) async fn read_retained_context(
        &self,
        session_id: SessionId,
        run_id: RunId,
        state: RunState,
    ) -> Result<RunSetupContext, RunEngineError> {
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &session_id, None);
        self.pool
            .read(ReadLength::Short, move |reader| {
                read_run_grant(reader, session_id, run_id, state, bound)
            })
            .await
    }

    async fn rearm_grant(&self, run: &LiveRun) -> Result<(), RunEngineError> {
        let run_id = run.run_id;
        let context = self
            .read_retained_context(run.run.session_id, run_id, run.run.state)
            .await?;
        self.execution_postures
            .rearm_posture(&context)
            .await
            .map_err(|source| RunEngineError::Gate {
                run_id,
                source: Box::new(source),
            })?;
        Ok(())
    }

    /// Rechecks the last stamped grant before resuming the conversation. A refusal leaves
    /// the run without authority but still recovers its existing turn and pending stops.
    /// Re-arms `run`, a live run a restart left, from its log before its conversation is resumed,
    /// as the engine held it before the restart: its newest open turn's step count rebuilt from
    /// the steps since the turn's start against the session's step bound, the limit its log still
    /// owes held to be handed again once its provider runs, and each open turn a limit's interrupt
    /// row names cut with that limit. A turn the engine holds a cut of already keeps it. Fails as
    /// the read fails or a stored turn number, count or limit does not read as its type.
    pub async fn rearm_after_restart(&self, run: &LiveRun) -> Result<(), RunEngineError> {
        let run_id = run.run_id;
        let session_id = run.run.session_id;
        let (open_turn, step_bound, turn_cuts, owed_limit) = self
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, RunEngineError>((
                    read_open_turn_steps(reader, &run_id)?,
                    read_session_max_steps_per_turn(reader, &session_id)?,
                    read_turn_cuts(reader, &run_id)?,
                    read_owed_limit(reader, &run_id)?,
                ))
            })
            .await?;
        // Never mint authority from the session alone. A missing stamp or changed
        // checkout leaves just this run unavailable to helpers and shell requests.
        if !matches!(run.run.state, RunState::Queued | RunState::Starting)
            && !run.run.state.is_terminal()
            && let Err(error) = self.rearm_grant(run).await
        {
            tracing::warn!(
                %run_id,
                error = &error as &(dyn Error + 'static),
                "the run's permissions could not be restored"
            );
        }
        let mut live = lock(&self.live);
        if let (Some(open_turn), Some(bound)) = (open_turn, step_bound) {
            live.step_counts.insert(
                run_id,
                StepCount::counted(
                    open_turn.turn_number,
                    bound,
                    open_turn.steps,
                    open_turn.is_step_limit_reached,
                ),
            );
        }
        for turn_cut in turn_cuts {
            let cut = live.new_cut(turn_cut.limit);
            live.cut_turns
                .entry((run_id, turn_cut.turn_number))
                .or_insert_with(|| vec![cut]);
        }
        if let Some(limit) = owed_limit {
            live.reached_limits.insert((run_id, limit));
        }
        Ok(())
    }

    /// Ends `run_id`, a live run whose driver found the turn it owed it never started, as
    /// [`Self::finalize_resumed_run`] settles a gone turn: by its stops, else interrupted with
    /// `daemonRestart`. A run that ended meanwhile is left as it is. Fails as the reads fail and as
    /// [`RunEngine::transition`] does.
    pub(crate) async fn end_run_on_turn_gone(&self, run_id: RunId) -> Result<(), RunEngineError> {
        let session_id = self.require_run(run_id).await?.session_id;
        let live = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let live = RunStateReader::new(reader)
                    .list_live_runs(Some(&session_id))?
                    .into_iter()
                    .find(|live| live.run_id == run_id);
                Ok::<_, RunEngineError>(live)
            })
            .await?;
        let Some(live) = live else {
            return Ok(());
        };
        self.settle_after_restart(
            &live,
            |run, facts| decide_turn_gone_settlement(run, facts, false),
            false,
            &SettleCaller::TurnGone {
                companions: RunWriteCompanions::default(),
            },
            None,
        )
        .await?;
        Ok(())
    }

    /// Finalizes `run`, a live run as read after a resume that succeeded, from `state_before`, its
    /// state before the restart, and `answer`, what its provider holds of its turn, as
    /// `decide_resumed_move` decides from a stop of its own, read first, and returns the move it
    /// made; a lead's stop is not the helper's, so a helper's own end stands under it. A stop wins
    /// over the resume: a stopping run whose turn still runs, `paused` aside, is handed its owed
    /// limits again, its caller handing its pending interrupts, and any other ends by its
    /// stops. A run held on the person is left as it is. A turn still running leaves the run as it
    /// is, a running one handing again, on a task of its own, the interrupt of each limit it owes;
    /// a turn its provider ended is left to its end frame; a `pausing` run whose turn ended becomes
    /// `paused`, its open turns ended interrupted with `daemonRestart` where the turn is gone; any
    /// other gone turn settles the run by its stops, else interrupted with `daemonRestart`, its
    /// open turns ended interrupted and its asks let go by the run's end. Each move is written from
    /// the state `run` read, under `hold` where the caller holds the run's session, so a run that
    /// moved since is left as it now is; an end written under `hold` owes its terminal hooks until
    /// the caller hands the hold to [`RunEngine::release_session_hold`]. `companions` ride the
    /// write of a pause or a gone turn's settle, and the answer says whether that write landed;
    /// where it did not, the caller writes them itself. Fails as [`RunEngine::transition`] does.
    pub async fn finalize_resumed_run(
        self: &Arc<Self>,
        run: &LiveRun,
        state_before: RunState,
        answer: ProviderTurnAnswer,
        companions: RunWriteCompanions,
        hold: Option<&SessionAppendHold>,
    ) -> Result<ResumedRunFinalized, RunEngineError> {
        let run_id = run.run_id;
        let (pending, limit) = self
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, RunEngineError>(read_run_stops(reader, &run_id)?)
            })
            .await?;
        let stopping = settlement_by_stops(&pending, limit).is_some();
        let decide = |stopping| {
            decide_resumed_move(state_before, run.parent_run_id.is_some(), stopping, answer)
        };
        let mut resumed_move = decide(stopping);
        let mut is_written = false;
        if resumed_move == ResumedRunMove::TurnGone {
            let without_stop = decide(false);
            let stop_required = without_stop != ResumedRunMove::TurnGone;
            let settled = self
                .settle_after_restart(
                    run,
                    |run, facts| decide_turn_gone_settlement(run, facts, stop_required),
                    stopping,
                    &SettleCaller::TurnGone {
                        companions: companions.clone(),
                    },
                    hold,
                )
                .await?;
            is_written = settled.is_written;
            if !is_written && settled.run == run.run {
                resumed_move = without_stop;
            }
        } else if resumed_move != ResumedRunMove::Running {
            self.expire_lost_stops(run, &pending, hold).await?;
        }
        match resumed_move {
            ResumedRunMove::Left | ResumedRunMove::TurnGone => {}
            ResumedRunMove::Running => self.hand_owed_limit_interrupts(run.run_id),
            ResumedRunMove::Paused { is_turn_gone } => {
                is_written = self
                    .pause_resumed_run(run, is_turn_gone, companions, hold)
                    .await?;
            }
        }
        Ok(ResumedRunFinalized {
            resumed_move,
            is_written,
        })
    }

    // Moves `run`, `pausing` before the restart, to `paused` from the state it read, with its open
    // turns' ends where `is_turn_gone`, the newest in the move's write, and `companions` in it, and
    // answers whether the move was written; a run that moved since is left as it now is.
    async fn pause_resumed_run(
        &self,
        run: &LiveRun,
        is_turn_gone: bool,
        companions: RunWriteCompanions,
        hold: Option<&SessionAppendHold>,
    ) -> Result<bool, RunEngineError> {
        let run_id = run.run_id;
        let turn_end = if is_turn_gone {
            let open_turns = self.read_open_turns(run_id).await?;
            let turn_cuts = self.read_run_turn_cuts(run_id).await?;
            self.end_open_turns(
                run_id,
                &run.run,
                &open_turns,
                &turn_cuts,
                daemon_turn_outcome(RestartTurnEnd::Interrupted, TurnEndCause::DaemonRestart),
                false,
                hold,
            )
            .await?
        } else {
            None
        };
        let change = RunStateChange {
            expected_state: Some(run.run.state),
            ..RunStateChange::new(run_id, RunStateEntry::Paused)
        };
        match self
            .change_with_turn_end(change, companions, &run.run, turn_end, hold)
            .await
        {
            Ok(_paused) => Ok(true),
            Err(RunEngineError::Refused(RunRefusal::InvalidTransition { from_state, .. }))
                if from_state != run.run.state =>
            {
                Ok(false)
            }
            Err(RunEngineError::Refused(RunRefusal::AlreadyEnded { .. })) => Ok(false),
            Err(error) => Err(error),
        }
    }
}

// The newest open turn of `run_id` read on `reader`, with its steps; `None` when no turn is open.
// Fails when SQLite refuses the read or a stored turn number or count does not read as one.
fn read_open_turn_steps(
    reader: &Connection,
    run_id: &RunId,
) -> rusqlite::Result<Option<OpenTurnSteps>> {
    reader
        .prepare_cached(&SELECT_OPEN_TURN_STEPS_SQL)?
        .query_row(named_params! { "@run_id": run_id.text().as_str() }, |row| {
            Ok(OpenTurnSteps {
                turn_number: safe_int_column(row, 0)?,
                steps: safe_int_column::<0>(row, 1)?.get(),
                is_step_limit_reached: row.get(2)?,
            })
        })
        .optional()
}

#[cfg(test)]
mod tests;
