//! The restart's replay of a reloaded run's events onto a fresh walk: every settlement, retry,
//! park, cancel and Resume the log holds walked again in log order, each settled step's outputs
//! read back, so the walk's rounds, loops and joins stand as they stood when the daemon stopped,
//! with the ending a cancel or a failure decided and each wave of branches it canceled.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::document::WorkflowVersionId;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::run::events::{
    WorkflowRunFailedOutcome, WorkflowRunResumedPayload,
};
use sidekicks_contracts::workflow::run::snapshot::{WorkflowRunEpoch, WorkflowRunPauseNumber};
use sidekicks_contracts::workflow::run::status::WorkflowStepStatus;
use sidekicks_contracts::workflow::run::step::events::suspended::WorkflowPhaseSuspendedPayload;
use sidekicks_contracts::workflow::run::step::events::{
    WorkflowPhaseCancellationReason, WorkflowReadiedStep,
};
use sidekicks_contracts::workflow::run::step::record::{WorkflowPayloadRef, WorkflowStepKey};

use super::super::resuming::{RepinTarget, kept_variables, move_run};
use crate::engine::partial_run::covered_mask;
use crate::engine::ports::StepPayloadArtifacts;
use crate::engine::start::{ReloadedRepin, ReloadedStep, ReplayedEvent, StartedReusedStep};
use crate::engine::tick::commit::RunEnding;
use crate::engine::tick::live_runs::LiveRun;
use crate::engine::tick::step_failure::RunStop;
use crate::engine::tick::walk::{
    KeptStep, ReusedSeedStep, ReusedStepRecord, WalkSkipReason, WalkTurn,
};
use crate::expressions::lineage::{StepKey, StepOutput};
use crate::kinds::PersonAsk;
use crate::kinds::records::{StepRecords, apply_run_variables};
use crate::runs::projection::{step_key, suspended_step};
use crate::runs::step_payload::{
    read_run_variables, read_step_payload, split_step_outputs, stored_output_lengths,
};

/// A reloaded run walked again: its live run, its kept failures and the steps a park canceled, both
/// still in its walk, and what its log says of its steps still to settle.
pub(super) struct ReplayedRun {
    /// The run on its replayed walk, its outputs, epoch, approval pauses, stop and decided ending.
    pub(super) live: LiveRun,
    /// The failed and stopped steps the run keeps live, by a park or under its decided ending,
    /// which a Resume of a park runs again.
    pub(super) parked_steps: Vec<WorkflowStepKey>,
    /// The steps its park canceled before they settled, in the order they were canceled.
    pub(super) park_canceled: Vec<WorkflowStepKey>,
    /// The waves of running steps still winding down, in the order they were decided.
    pub(super) waves: Vec<ReplayedWave>,
    /// The steps a first-to-arrive merge's win canceled before they settled, by execution index.
    pub(super) merge_losers: HashSet<u64>,
    /// The instant of each held step's last hold report, by execution index.
    pub(super) last_hold_reports: HashMap<u64, WireInstant>,
    /// The instant each retry attempt not yet settled was readied at, by execution index.
    pub(super) retried_at: HashMap<u64, WireInstant>,
    /// The log lines and run variables each step parked on a spent account had recorded, by
    /// execution index.
    pub(super) parked_records: HashMap<u64, StepRecords>,
    /// What each step waiting on a person asks, by execution index.
    pub(super) asks: HashMap<u64, ReplayedAsk>,
    /// The sequence of the run's newest replayed event.
    pub(super) newest_sequence: SafeInt<0>,
}

/// A wave of running steps one turn canceled together, as its `workflow.phase.canceling` events
/// name it: the step whose turn decided it, why, and its members still winding down, in order.
pub(super) struct ReplayedWave {
    /// The step whose turn decided the wave.
    pub(super) deciding: WorkflowStepKey,
    /// Why its members were canceled.
    pub(super) reason: WorkflowPhaseCancellationReason,
    /// Its members, none settled yet.
    pub(super) members: Vec<WorkflowStepKey>,
}

/// What a step waiting on a person asks, when it began waiting, and for an approval the pause
/// number its snapshot point takes.
pub(super) struct ReplayedAsk {
    /// What the person is asked.
    pub(super) ask: PersonAsk,
    /// When the step began waiting.
    pub(super) started_at: WireInstant,
    /// The pause number of an approval's snapshot point, `None` for a form or a reply.
    pub(super) pause_number: Option<WorkflowRunPauseNumber>,
}

/// A replay under way, with the last failed step still eligible for an automatic retry.
struct Replay<'run> {
    run: ReplayedRun,
    rows: &'run HashMap<u64, &'run ReloadedStep>,
    failing: Option<WorkflowStepKey>,
    output_lengths: HashMap<u64, Vec<usize>>,
    repins: std::vec::IntoIter<ReloadedRepin>,
    events: &'run [ReplayedEvent],
    payloads: &'run dyn StepPayloadArtifacts,
}

/// The earlier steps a node run or a retry replays, every one its started event among `events`
/// names, each with its outputs and assignments read back from the run's session. Fails with
/// the reason when a payload does not read.
pub(super) async fn reused_seeds(
    events: &[ReplayedEvent],
    session_id: SessionId,
    payloads: &dyn StepPayloadArtifacts,
) -> Result<Vec<StartedReusedStep>, String> {
    let Some(started) = events.iter().find_map(|replayed| {
        if let SessionEvent::WorkflowRunStarted(started) = &replayed.event {
            Some(started)
        } else {
            None
        }
    }) else {
        return Ok(Vec::new());
    };
    let mut seeds = Vec::with_capacity(started.reused_steps.len());
    for reused in &started.reused_steps {
        let output_lengths = stored_output_lengths(&reused.output_item_counts);
        let outputs = read_outputs(payloads, &reused.output_ref, &output_lengths).await?;
        let run_variables = read_run_variables(payloads, reused.run_variables_ref.as_ref())
            .await
            .map_err(|error| error.to_string())?;
        seeds.push(StartedReusedStep {
            seed: ReusedSeedStep {
                node_id: reused.node_id.clone(),
                output_lengths,
                record: ReusedStepRecord {
                    from: reused.reused_from.clone(),
                    input_ref: reused.input_ref.clone(),
                    output_ref: reused.output_ref.clone(),
                    run_variables_ref: reused.run_variables_ref.clone(),
                    run_variables,
                    pin_hash: reused.pin_hash.clone(),
                    outputs,
                },
            },
            session_id,
        });
    }
    Ok(seeds)
}

/// The run's execution as its newest Resume left it, 0 before any.
pub(super) fn replayed_epoch(events: &[ReplayedEvent]) -> WorkflowRunEpoch {
    events
        .iter()
        .rev()
        .find_map(|replayed| {
            if let SessionEvent::WorkflowRunResumed(resumed) = &replayed.event {
                Some(resumed.epoch)
            } else {
                None
            }
        })
        .unwrap_or(WorkflowRunEpoch(SafeInt::ZERO))
}

/// Walks `live`, a run before any step, through `events` in log order, each settled step's
/// outputs read back through `payloads`, and each Resume that moved it to another version onto
/// that version's entry in `repins`. Fails with the reason when the log names a step the walk
/// does not hold, a failure missing from `rows`, an ending that ended the run, a re-pin
/// whose version or kept step it cannot follow, or an output that does not read.
pub(super) async fn replay_run(
    live: LiveRun,
    events: &[ReplayedEvent],
    rows: &HashMap<u64, &ReloadedStep>,
    repins: Vec<ReloadedRepin>,
    payloads: &dyn StepPayloadArtifacts,
) -> Result<ReplayedRun, String> {
    let mut replay = Replay {
        run: ReplayedRun {
            live,
            parked_steps: Vec::new(),
            park_canceled: Vec::new(),
            waves: Vec::new(),
            merge_losers: HashSet::new(),
            last_hold_reports: HashMap::new(),
            retried_at: HashMap::new(),
            parked_records: HashMap::new(),
            asks: HashMap::new(),
            newest_sequence: SafeInt::ZERO,
        },
        rows,
        failing: None,
        output_lengths: HashMap::new(),
        repins: repins.into_iter(),
        events,
        payloads,
    };
    for replayed in events {
        replay.run.newest_sequence = replayed.sequence;
        // An automatic retry immediately follows its failure among the replayed events.
        // A question settlement can intervene in the session log but isn't replayed here.
        if !matches!(replayed.event, SessionEvent::WorkflowPhaseRetried(_)) {
            replay.keep_failure();
        }
        replay.apply(replayed).await?;
        replay.flush();
    }
    replay.keep_failure();
    Ok(replay.run)
}

impl Replay<'_> {
    /// A failure without pass-on or retry stays live. A wait can mask the park in the
    /// run's status, so there may be no run failure event before Resume or restart.
    fn keep_failure(&mut self) {
        if let Some(step) = self.failing.take() {
            self.park(step);
        }
    }

    /// Keep a failed or stopped attempt until Resume, respecting a decided ending.
    fn park(&mut self, step: WorkflowStepKey) {
        self.run.parked_steps.push(step);
        if self.run.live.ending.is_none() {
            self.run.live.stop = Some(RunStop::Park);
        }
    }

    /// Walks the run through `replayed`.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "the reload reads only the replayed event types, each handled here"
    )]
    async fn apply(&mut self, replayed: &ReplayedEvent) -> Result<(), String> {
        match &replayed.event {
            SessionEvent::WorkflowRunStarted(_) => {
                let started = self.run.live.walk.start();
                self.take(started);
            }
            SessionEvent::WorkflowRunCanceling(canceling) => {
                let live = &mut self.run.live;
                live.stop = Some(RunStop::End);
                live.ending = Some(RunEnding::Canceled {
                    reason: canceling.reason.clone(),
                    error: canceling.error.clone(),
                });
            }
            SessionEvent::WorkflowRunFailing(failing) => {
                let ending_step = WorkflowStepKey {
                    workflow_run_id: failing.workflow_run_id,
                    node_id: failing.ending_step.node_id.clone(),
                    attempt: failing.ending_step.attempt,
                    execution_index: failing.ending_step.execution_index,
                };
                let live = &mut self.run.live;
                live.stop = Some(RunStop::End);
                live.ending = Some(RunEnding::Failed {
                    step: ending_step,
                    error: failing.error.clone(),
                });
            }
            SessionEvent::WorkflowStepCompleted(completed) => {
                let step = step_key!(completed);
                let assignments =
                    read_run_variables(self.payloads, completed.run_variables_ref.as_ref())
                        .await
                        .map_err(|error| error.to_string())?;
                // Settling can immediately replay a later assignment to the same name.
                apply_run_variables(&mut self.run.live.run_variables, assignments);
                self.settle(&step, &completed.output_ref, &completed.output_item_counts)
                    .await?;
            }
            SessionEvent::WorkflowStepFailed(failed) => {
                let step = step_key!(failed);
                if let Some(passed_on) = &failed.passed_on {
                    self.settle(&step, &passed_on.output_ref, &passed_on.output_item_counts)
                        .await?;
                } else {
                    self.check_park(&step, WorkflowStepStatus::Failed)?;
                    self.failing = Some(step);
                }
            }
            SessionEvent::WorkflowPhaseRetried(retried) => {
                let next = step_key!(retried);
                let Some(failed) = self.failing.take() else {
                    return Err("a retry follows no failed step".to_owned());
                };
                if self.run.live.walk.retry(&failed).step != next {
                    return Err("a retry's attempt is not the one the walk readies".to_owned());
                }
                self.run
                    .retried_at
                    .insert(next.execution_index.get(), replayed.at.clone());
            }
            SessionEvent::WorkflowStepStopped(stopped) => {
                let step = step_key!(stopped);
                self.check_park(&step, WorkflowStepStatus::Stopped)?;
                self.park(step);
            }
            SessionEvent::WorkflowRunFailed(failed) => match failed.outcome {
                WorkflowRunFailedOutcome::Parked => {
                    if !self.run.parked_steps.iter().any(|step| {
                        self.rows[&step.execution_index.get()].status == WorkflowStepStatus::Failed
                    }) {
                        return Err("a failed park has no failed step".to_owned());
                    }
                }
                WorkflowRunFailedOutcome::Ended => {
                    return Err("an unfinished run's log holds its failed ending".to_owned());
                }
            },
            SessionEvent::WorkflowStepCanceled(canceled) => {
                let step = step_key!(canceled);
                self.forget(&step);
                let live = &mut self.run.live;
                // A step the walk canceled itself never stayed in it.
                if live.walk.is_unsettled(&step) {
                    if !live.canceled_by_park(canceled.cancellation_reason) {
                        live.walk.drop_step(&step);
                    } else if live.is_parked() {
                        self.run.park_canceled.push(step);
                    } else {
                        // Resume beat the park's cancel. Its next attempt rides this
                        // cancellation instead of the earlier Resume event.
                        let [next] = canceled.readied.as_slice() else {
                            return Err(
                                "a late park cancel did not ready its next attempt".to_owned()
                            );
                        };
                        replay_rerun(live, &step, next)?;
                    }
                }
            }
            SessionEvent::WorkflowRunResumed(resumed) => {
                // A run leaving a wait keeps its execution. Only a person's Resume opens one.
                if resumed.epoch == self.run.live.epoch
                    && resumed.repinned_to_workflow_version_id.is_none()
                {
                    return Ok(());
                }
                if !self.run.live.is_parked()
                    || resumed.epoch.0.get() != self.run.live.epoch.0.get() + 1
                {
                    return Err("a Resume does not open the parked run's next execution".to_owned());
                }
                if let Some(joined) = resumed.repinned_to_workflow_version_id {
                    return self.repin(resumed, joined).await;
                }
                let live = &mut self.run.live;
                live.epoch = resumed.epoch;
                live.approval_pauses = 0;
                self.run
                    .parked_steps
                    .sort_by_key(|step| step.execution_index.get());
                if resumed.readied.len()
                    != self.run.parked_steps.len() + self.run.park_canceled.len()
                {
                    return Err(
                        "a Resume readied a different number of attempts than its park".to_owned(),
                    );
                }
                let again = self
                    .run
                    .parked_steps
                    .drain(..)
                    .chain(self.run.park_canceled.drain(..));
                for (step, next) in again.zip(&resumed.readied) {
                    replay_rerun(live, &step, next)?;
                }
                live.stop = None;
            }
            SessionEvent::WorkflowPhaseSuspended(suspended) => {
                let index = suspended_step(suspended).execution_index.get();
                self.run.last_hold_reports.remove(&index);
                if let WorkflowPhaseSuspendedPayload::Account {
                    log_ref,
                    run_variables_ref,
                    ..
                } = suspended
                {
                    let records = read_parked_records(
                        self.payloads,
                        log_ref.as_ref(),
                        run_variables_ref.as_ref(),
                    )
                    .await?;
                    self.run.parked_records.insert(index, records);
                } else if let Some(ask) = suspended_ask(suspended) {
                    let asked = ReplayedAsk {
                        pause_number: self.run.live.number_pause(&ask),
                        ask,
                        started_at: replayed.at.clone(),
                    };
                    self.run.asks.insert(index, asked);
                }
            }
            SessionEvent::WorkflowPhaseWaitingOnMemory(held) => {
                self.run
                    .last_hold_reports
                    .insert(held.execution_index.get(), replayed.at.clone());
            }
            SessionEvent::WorkflowPhaseAdmitted(admitted) => {
                self.run
                    .last_hold_reports
                    .remove(&admitted.execution_index.get());
            }
            SessionEvent::WorkflowPhaseCanceling(canceling) => {
                let deciding = WorkflowStepKey {
                    workflow_run_id: canceling.workflow_run_id,
                    node_id: canceling.deciding_step.node_id.clone(),
                    attempt: canceling.deciding_step.attempt,
                    execution_index: canceling.deciding_step.execution_index,
                };
                let reason = canceling.cancellation_reason;
                let member = step_key!(canceling);
                let waves = &mut self.run.waves;
                match waves
                    .iter_mut()
                    .find(|wave| wave.deciding == deciding && wave.reason == reason)
                {
                    Some(wave) => wave.members.push(member),
                    None => waves.push(ReplayedWave {
                        deciding,
                        reason,
                        members: vec![member],
                    }),
                }
            }
            // The walk applied a reused step's outputs and assignments from its seed.
            SessionEvent::WorkflowStepSkipped(skipped) => {
                self.output_lengths.insert(
                    skipped.execution_index.get(),
                    stored_output_lengths(&skipped.output_item_counts),
                );
            }
            _ => unreachable!("the reload reads only the replayed event types"),
        }
        Ok(())
    }

    /// Moves the run to `joined` as the Resume `resumed` did: its next execution opened, its walk
    /// rebuilt on the version's graph over the steps the event kept, and its failed parks and the
    /// steps its park canceled run again. Fails when the re-pin's version was not read or a kept
    /// step's outputs are not the run's.
    async fn repin(
        &mut self,
        resumed: &WorkflowRunResumedPayload,
        joined: WorkflowVersionId,
    ) -> Result<(), String> {
        let target = self
            .repins
            .next()
            .filter(|repin| repin.workflow_version_id == joined)
            .ok_or_else(|| {
                "a Resume moved the run to a version the restart did not read".to_owned()
            })?;
        let live = &mut self.run.live;
        let kept = resumed
            .kept_steps
            .iter()
            .map(|kept| {
                let output_lengths = self
                    .output_lengths
                    .get(&kept.execution_index.get())
                    .cloned()
                    .ok_or_else(|| {
                        format!(
                            "a re-pin keeps a step of node {} the run never settled",
                            kept.node_id.as_str()
                        )
                    })?;
                Ok(KeptStep {
                    step: WorkflowStepKey {
                        workflow_run_id: live.scope.run_id,
                        node_id: kept.node_id.clone(),
                        attempt: kept.attempt,
                        execution_index: kept.execution_index,
                    },
                    output_lengths,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        live.approval_pauses = 0;
        live.epoch = resumed.epoch;
        let mut parked_steps = std::mem::take(&mut self.run.parked_steps);
        parked_steps.sort_by_key(|step| step.execution_index.get());
        let park_canceled = std::mem::take(&mut self.run.park_canceled);
        let ReloadedRepin {
            workflow_version_id,
            workflow_name,
            nodes,
            graph,
        } = target;
        let sealed = live.walk.repin_target(&graph).map_err(|node_id| {
            format!(
                "a repair cannot reach the run's target {}",
                node_id.as_str()
            )
        })?;
        let covered = covered_mask(&graph, sealed);
        for step in &kept {
            if !graph
                .find_place(&step.step.node_id)
                .is_some_and(|place| covered[place])
            {
                return Err("a repair keeps a step outside the run's target".to_owned());
            }
        }
        self.output_lengths.retain(|index, _| {
            kept.binary_search_by_key(index, |step| step.step.execution_index.get())
                .is_ok()
        });
        let variables = kept_variables(self.events, &kept, self.payloads)
            .await
            .map_err(|error| error.to_string())?;
        move_run(
            live,
            RepinTarget {
                workflow_version_id,
                workflow_name,
                nodes,
                graph,
                covered,
                sealed,
                variables,
                kept,
            },
            &parked_steps,
            park_canceled,
        );
        let started = live.walk.start();
        self.take(started);
        Ok(())
    }

    /// Check the exact row before a retry or Resume can replace the attempt in the walk.
    fn check_park(
        &mut self,
        step: &WorkflowStepKey,
        status: WorkflowStepStatus,
    ) -> Result<(), String> {
        self.unsettled(step)?;
        let index = step.execution_index.get();
        if self.run.parked_steps.contains(step)
            || !self
                .rows
                .get(&index)
                .is_some_and(|row| row.step == *step && row.status == status)
        {
            return Err(format!(
                "the park of node {} disagrees with its step row",
                step.node_id.as_str()
            ));
        }
        self.run.retried_at.remove(&index);
        Ok(())
    }

    /// Fails unless the walk holds `step` unsettled.
    fn unsettled(&self, step: &WorkflowStepKey) -> Result<(), String> {
        if self.run.live.walk.is_unsettled(step) {
            Ok(())
        } else {
            Err(format!(
                "the log settles a step of node {} the walk does not hold",
                step.node_id.as_str()
            ))
        }
    }

    /// Settles `step` in the walk on the outputs `output_ref` stores, split by `counts`, which move
    /// into the run's outputs beside its sources.
    async fn settle(
        &mut self,
        step: &WorkflowStepKey,
        output_ref: &WorkflowPayloadRef,
        counts: &[SafeInt<0>],
    ) -> Result<(), String> {
        self.unsettled(step)?;
        let output_lengths = stored_output_lengths(counts);
        let outputs = read_outputs(self.payloads, output_ref, &output_lengths).await?;
        let live = &mut self.run.live;
        let sources = live
            .walk
            .unsettled()
            .find(|ready| ready.step == *step)
            .map(|ready| ready.sources)
            .expect("the walk holds the step unsettled");
        let sources = live.walk.output_sources(step, &output_lengths, sources);
        let walked = live.walk.settle(step, &output_lengths);
        self.output_lengths
            .insert(step.execution_index.get(), output_lengths);
        live.outputs.record(
            StepKey {
                node_id: step.node_id.clone(),
                execution_index: step.execution_index.get(),
            },
            StepOutput { sources, outputs },
        );
        self.forget(step);
        self.take(walked);
        Ok(())
    }

    /// Forgets what the replay kept of `step`, which settled: its hold, its retry, its wait, its
    /// merge loss and its place in a wave, the wave dropped once it has no member left.
    fn forget(&mut self, step: &WorkflowStepKey) {
        let index = step.execution_index.get();
        self.run.last_hold_reports.remove(&index);
        self.run.retried_at.remove(&index);
        self.run.parked_records.remove(&index);
        self.run.asks.remove(&index);
        self.run.merge_losers.remove(&index);
        for wave in &mut self.run.waves {
            wave.members.retain(|member| member != step);
        }
        self.run.waves.retain(|wave| !wave.members.is_empty());
    }

    /// Keeps reused outputs and the losers of wins the run followed. A park can keep
    /// interrupted tools live, so they can still lose to a timer before Resume.
    fn take(&mut self, walked: WalkTurn) {
        let WalkTurn { skipped, wins, .. } = walked;
        let live = &mut self.run.live;
        for win in wins {
            let losers = win.losers.iter().filter(|step| {
                live.stop.is_none() || (live.is_parked() && live.scope.is_mcp_step(step))
            });
            self.run
                .merge_losers
                .extend(losers.map(|loser| loser.execution_index.get()));
        }
        for mut skip in skipped {
            if let WalkSkipReason::Reused(reused) = &mut skip.reason {
                live.record_reused_step(&skip.step, &skip.sources, reused);
            }
        }
    }

    /// Flushes the walk while no step is live in it, as a quiet run's turn does.
    fn flush(&mut self) {
        loop {
            let flushed = self.run.live.walk.flush();
            if flushed.ready.is_empty()
                && flushed.skipped.is_empty()
                && flushed.wins.is_empty()
                && flushed.canceled.is_empty()
            {
                return;
            }
            self.take(flushed);
        }
    }
}

/// Reopen a parked step in the recorded order, verifying its identity and source items
/// against the walk before a later settlement can use them.
fn replay_rerun(
    live: &mut LiveRun,
    step: &WorkflowStepKey,
    next: &WorkflowReadiedStep,
) -> Result<(), String> {
    if !live.walk.is_unsettled(step) {
        return Err("a Resume repeats a step the walk no longer holds".to_owned());
    }
    let ready = live.walk.retry(step);
    if ready.step.node_id != next.node_id
        || ready.step.attempt != next.attempt
        || ready.step.execution_index != next.execution_index
        || ready.sources != next.sources
    {
        return Err("a resumed attempt is not the one the walk readies".to_owned());
    }
    Ok(())
}

/// What a person wait asks, absent on timers, account waits and a chain's own question.
fn suspended_ask(suspended: &WorkflowPhaseSuspendedPayload) -> Option<PersonAsk> {
    match suspended {
        WorkflowPhaseSuspendedPayload::Approval {
            prompt,
            approval_purpose,
            ..
        } => Some(PersonAsk::Approval {
            purpose: *approval_purpose,
            prompt: prompt.clone(),
        }),
        WorkflowPhaseSuspendedPayload::Form {
            prompt,
            input_schema,
            ..
        } => Some(PersonAsk::Form {
            prompt: prompt.clone(),
            input_schema: input_schema.clone(),
        }),
        WorkflowPhaseSuspendedPayload::Reply { prompt, .. } => Some(PersonAsk::Reply {
            prompt: prompt.clone(),
        }),
        WorkflowPhaseSuspendedPayload::Account { .. }
        | WorkflowPhaseSuspendedPayload::Chain { .. }
        | WorkflowPhaseSuspendedPayload::Timer { .. } => None,
    }
}

/// The records a step parked on a spent account stored with its wait: the lines `log_ref` holds
/// and the run variables `run_variables_ref` holds, read through `payloads`. Fails with the reason
/// when either does not read.
async fn read_parked_records(
    payloads: &dyn StepPayloadArtifacts,
    log_ref: Option<&WorkflowPayloadRef>,
    run_variables_ref: Option<&WorkflowPayloadRef>,
) -> Result<StepRecords, String> {
    let mut records = StepRecords::default();
    if let Some(log_ref) = log_ref {
        let items = read_step_payload(payloads, log_ref)
            .await
            .map_err(|error| error.to_string())?;
        for item in items {
            let line = item
                .json
                .0
                .get("line")
                .and_then(Value::as_str)
                .ok_or_else(|| "a parked step's stored log line does not read".to_owned())?;
            records.log_lines.push(line.to_owned());
        }
    }
    records.run_variables = read_run_variables(payloads, run_variables_ref)
        .await
        .map_err(|error| error.to_string())?;
    Ok(records)
}

/// The outputs `output_ref` stores, read through `payloads` and split by `output_lengths`. Fails
/// with the reason when they do not read.
async fn read_outputs(
    payloads: &dyn StepPayloadArtifacts,
    output_ref: &WorkflowPayloadRef,
    output_lengths: &[usize],
) -> Result<Vec<Vec<WorkflowItem>>, String> {
    let items = read_step_payload(payloads, output_ref)
        .await
        .map_err(|error| error.to_string())?;
    split_step_outputs(items, output_lengths).map_err(|error| error.to_string())
}
