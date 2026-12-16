//! A plan handed to a fresh session, once its verdict's pivot is written: the steps that follow,
//! run under the plan's lock within one bound, and the daemon's side of the create's seeding port.
//!
//! Before the birth the steps read the hand-off's record and the plan again and answer the
//! planning driver's held request; then the create births the fresh session and finishes it, which
//! writes the planning transcript's file and the seed plan through this port; last the seed goes
//! through the queue under the hand-off's key. Past the bound the step under way reads failed and
//! the lock is let go; every step's write is guarded, so a late one changes nothing.

use std::collections::HashMap;
use std::convert::Infallible;
use std::error::Error;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_artifact::plans::verdict::PlanVerdicts;
use sidekicks_contracts::plan::{PlanHandOffStep, PlanId};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::queue::{MessageContent, PlanMessage, PlanMessageKind};
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::plan_verdict::{
    AnswerPlanParams, PlanVerdict, PlanVerdictAnswer,
};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_queue::service::RunQueue;
use sidekicks_session::create::SessionCreation;
use sidekicks_session::create::hand_off::{HandOffSeeding, SessionHandOff, read_hand_off};
use sidekicks_session::driver_resolution::read_session_driver;
use sidekicks_session::queue_store::QueueItemReader;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use tokio::time::Instant;

use crate::hand_over::TranscriptFileWriter;
use crate::plan_verdict::seed::compose_seed;
use crate::plan_verdict::seed::writer_vocabulary::WriterVocabularyReader;

/// How long a hand-off's steps may hold the plan's lock, from the first step to the seed.
const HAND_OFF_STEPS_BOUND: Duration = Duration::from_secs(60);

/// What a plan's hand-off reads and writes through.
pub(crate) struct PlanHandOffDeps {
    /// The plans' verdicts: the plan's lock, its row, its text and its seed copy.
    pub(crate) verdicts: Arc<PlanVerdicts>,
    /// The create, which births and finishes the fresh session.
    pub(crate) creation: Arc<SessionCreation>,
    /// The run queue, which sends the seed.
    pub(crate) queue: Arc<RunQueue>,
    /// Writes the planning transcript's file into the fresh session.
    pub(crate) transcripts: TranscriptFileWriter,
    /// Gathers the planning session's names for a seed that crosses to another provider.
    pub(crate) names: WriterVocabularyReader,
    /// The database's reads.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// The table of providers, which resolves the planning session's driver.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// Where a damaged session's reads stop.
    pub(crate) read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
}

/// Runs a handed-off plan's steps under the plan's lock and is the create's seeding port.
pub(crate) struct PlanHandOff {
    verdicts: Arc<PlanVerdicts>,
    creation: Arc<SessionCreation>,
    queue: Arc<RunQueue>,
    transcripts: TranscriptFileWriter,
    names: WriterVocabularyReader,
    reads: Arc<DatabaseReadPool>,
    providers: Arc<ProviderRegistry>,
    read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    /// The step under way of each plan whose steps run, removed as they end.
    steps_under_way: Mutex<HashMap<PlanId, PlanHandOffStep>>,
}

/// A hand-off step that did not finish, with why: its own failure, or the bound passing.
#[derive(Debug, thiserror::Error)]
#[error("the hand-off's {} step did not finish", <&'static str>::from(.step))]
pub(crate) struct HandOffStepFailed {
    /// The step under way when the steps stopped.
    pub(crate) step: PlanHandOffStep,
    /// Why it did not finish.
    #[source]
    pub(crate) cause: Box<dyn Error + Send + Sync>,
}

/// The bound on a hand-off's steps passed while a step was under way.
#[derive(Debug, thiserror::Error)]
#[error("the step did not finish within {} seconds", HAND_OFF_STEPS_BOUND.as_secs())]
struct StepsBoundPassed;

/// The plan stands while its hand-off's record does, yet no longer reads handed to this fresh
/// session: a broken record.
#[derive(Debug, thiserror::Error)]
#[error("the plan does not read handed off to the fresh session its hand-off names")]
struct PlanNotHandedOff;

/// A hand-off's plan whose own artifact no longer reads.
#[derive(Debug, thiserror::Error)]
#[error("the plan's text is no longer stored")]
struct PlanTextGone;

/// Why a read of the hand-off's rows, or of the planning session's driver, failed.
#[derive(Debug, thiserror::Error)]
enum HandOffReadError {
    /// The read did not reach a connection.
    #[error(transparent)]
    Read(#[from] DatabaseReadError),
    /// SQLite refused the read, or a stored column does not read as its type.
    #[error("a read of the hand-off's rows or the planning session's lead failed")]
    Database(#[from] rusqlite::Error),
    /// The planning session's provider is not one the daemon runs.
    #[error(transparent)]
    Refused(#[from] DomainError),
}

/// A plan's entry among the steps under way, removed as its steps end, a dropped run included.
struct StepsUnderWayEntry<'steps> {
    steps_under_way: &'steps Mutex<HashMap<PlanId, PlanHandOffStep>>,
    plan_id: PlanId,
}

/// The planning session's provider, its bound account and its driver, read before the birth.
struct PlanningDriver {
    provider: ProviderId,
    bound_account: Option<ProviderAccountId>,
    driver: Arc<dyn ProviderDriver>,
}

impl PlanHandOff {
    /// A hand-off over `deps`, with no steps under way.
    pub(crate) fn new(deps: PlanHandOffDeps) -> Self {
        let PlanHandOffDeps {
            verdicts,
            creation,
            queue,
            transcripts,
            names,
            reads,
            providers,
            read_damaged_from_sequence,
        } = deps;
        Self {
            verdicts,
            creation,
            queue,
            transcripts,
            names,
            reads,
            providers,
            read_damaged_from_sequence,
            steps_under_way: Mutex::new(HashMap::new()),
        }
    }

    /// Runs `hand_off`'s steps after its pivot, holding the plan's lock `_hold` proves, within 60
    /// seconds: the planning driver's answer to its held request, the birth, the finish, then the
    /// seed. A record gone under the lock means its end ran, and a fresh session that does not
    /// read `active` after the finish ends the steps; both with nothing more done. Fails with the
    /// step under way and its cause: a failure before the birth as the birth's, a finish's own
    /// failure at its own step, and the bound passing at the step under way then.
    pub(crate) async fn run_steps(
        &self,
        _hold: &KeyHold<'_, PlanId>,
        hand_off: &SessionHandOff,
    ) -> Result<(), HandOffStepFailed> {
        let plan_id = hand_off.plan_id;
        let deadline = Instant::now() + HAND_OFF_STEPS_BOUND;
        lock(&self.steps_under_way).insert(plan_id, PlanHandOffStep::Birth);
        let _entry = StepsUnderWayEntry {
            steps_under_way: &self.steps_under_way,
            plan_id,
        };
        self.run_steps_within(deadline, hand_off).await
    }

    // The steps `run_steps` describes, each bounded by `deadline`.
    async fn run_steps_within(
        &self,
        deadline: Instant,
        hand_off: &SessionHandOff,
    ) -> Result<(), HandOffStepFailed> {
        let plan_id = hand_off.plan_id;
        let step_under_way = || self.step_under_way(plan_id);
        let Some(planning) = within_bound(
            deadline,
            step_under_way,
            self.answer_planning_driver(hand_off),
        )
        .await?
        else {
            return Ok(());
        };
        let key = &hand_off.client_idempotency_key;
        within_bound(
            deadline,
            step_under_way,
            self.creation.create_handed_off(key.clone()),
        )
        .await?;
        self.record_step(plan_id, PlanHandOffStep::Bind);
        // The finish's own failure names the step it stopped at.
        let finished = within_bound(deadline, step_under_way, async {
            Ok::<_, Infallible>(self.creation.finish_handed_off(key.clone()).await)
        })
        .await?
        .map_err(|failure| HandOffStepFailed {
            step: failure.step,
            cause: Box::new(failure.failure),
        })?;
        if finished != SessionState::Active {
            return Ok(());
        }
        self.record_step(plan_id, PlanHandOffStep::SeedMessage);
        within_bound(
            deadline,
            step_under_way,
            Box::pin(self.send_seed(hand_off, &planning)),
        )
        .await
    }

    // Reads `hand_off`'s record and plan again under the lock and has the planning driver answer
    // the plan's held request as handed off; `None` once the record is gone. A request no longer
    // held is no failure.
    async fn answer_planning_driver(
        &self,
        hand_off: &SessionHandOff,
    ) -> Result<Option<PlanningDriver>, Box<dyn Error + Send + Sync>> {
        let key = hand_off.client_idempotency_key.clone();
        let recorded = self
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, HandOffReadError>(read_hand_off(reader, &key)?)
            })
            .await?;
        if recorded.is_none() {
            return Ok(None);
        }
        let plan = self
            .verdicts
            .read_plan(hand_off.plan_id)
            .await?
            .filter(|plan| plan.fresh_session_id == Some(hand_off.session_id))
            .ok_or(PlanNotHandedOff)?;
        let planning_session_id = hand_off.planning_session_id;
        let (provider, bound_account, driver) = read_session_driver::<HandOffReadError>(
            &self.reads,
            &self.providers,
            &*self.read_damaged_from_sequence,
            planning_session_id,
        )
        .await?;
        let answer = driver
            .answer_plan(AnswerPlanParams {
                session_id: planning_session_id,
                plan_id: hand_off.plan_id,
                holds_request: plan.holds_request,
                verdict: PlanVerdict::HandOff {},
            })
            .await?;
        match answer {
            PlanVerdictAnswer::Answered { .. } | PlanVerdictAnswer::NotHeld {} => {}
        }
        Ok(Some(PlanningDriver {
            provider,
            bound_account,
            driver,
        }))
    }

    // Sends `hand_off`'s seed into its fresh session under the hand-off's key, unless an item is
    // already queued under it: the plan's text, cleaned of the planning provider's words when the
    // fresh session runs on another, and the pointer at the planning transcript's file.
    async fn send_seed(
        &self,
        hand_off: &SessionHandOff,
        planning: &PlanningDriver,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let fresh_session_id = hand_off.session_id;
        let key = hand_off.client_idempotency_key.clone();
        let read_key = key.clone();
        let queued = self
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, HandOffReadError>(
                    QueueItemReader::new(reader)
                        .get_by_idempotency_key(&fresh_session_id, &read_key)?,
                )
            })
            .await?;
        if queued.is_some() {
            return Ok(());
        }
        let text = self
            .verdicts
            .read_plan_text(hand_off.plan_id)
            .await?
            .ok_or(PlanTextGone)?;
        let crossing = if hand_off.lead.provider_name == planning.provider {
            None
        } else {
            Some(
                self.names
                    .read(
                        hand_off.planning_session_id,
                        &planning.provider,
                        planning.bound_account.clone(),
                        planning.driver.as_ref(),
                    )
                    .await?,
            )
        };
        let seed = compose_seed(
            &text,
            &self.transcripts.planning_transcript_path(fresh_session_id),
            crossing.as_ref(),
        );
        self.queue
            .send_plan_message(
                fresh_session_id,
                PlanMessage {
                    plan_id: hand_off.plan_id,
                    kind: PlanMessageKind::Seed,
                    source_session_id: Some(hand_off.planning_session_id),
                },
                // The plan's own bytes may hold what a message refuses, a NUL among them.
                MessageContent::new(seed)?,
                key,
                hand_off.device_id.clone(),
            )
            .await?;
        Ok(())
    }

    // Marks `step` under way for `plan_id` while its steps run; a write a timed-out run left
    // going records nothing once they ended.
    fn record_step(&self, plan_id: PlanId, step: PlanHandOffStep) {
        if let Some(under_way) = lock(&self.steps_under_way).get_mut(&plan_id) {
            *under_way = step;
        }
    }

    // The step under way for `plan_id`, whose steps are running.
    fn step_under_way(&self, plan_id: PlanId) -> PlanHandOffStep {
        *lock(&self.steps_under_way)
            .get(&plan_id)
            .expect("a plan's steps keep their entry until they end")
    }
}

impl Drop for StepsUnderWayEntry<'_> {
    fn drop(&mut self) {
        lock(self.steps_under_way).remove(&self.plan_id);
    }
}

impl HandOffSeeding for PlanHandOff {
    /// Writes the planning transcript's file into the fresh session, leaving a file already
    /// there. Takes no plan lock: the steps calling it already hold it. Fails as the log's read
    /// or the file's write fails.
    fn write_transcript_file<'a>(
        &'a self,
        hand_off: &'a SessionHandOff,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            self.record_step(hand_off.plan_id, PlanHandOffStep::TranscriptFile);
            self.transcripts
                .write_planning_transcript(hand_off.planning_session_id, hand_off.session_id)
                .await?;
            Ok(())
        }
        .boxed()
    }

    /// Writes the plan's text into the fresh session as its seed plan, leaving a copy already
    /// there. Takes no plan lock: the steps calling it already hold it. Fails as the plan's text
    /// cannot be read or is gone, and as the copy's write fails.
    fn write_seed_plan<'a>(
        &'a self,
        hand_off: &'a SessionHandOff,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            let plan_id = hand_off.plan_id;
            self.record_step(plan_id, PlanHandOffStep::SeedPlan);
            let text = self
                .verdicts
                .read_plan_text(plan_id)
                .await?
                .ok_or(PlanTextGone)?;
            self.verdicts
                .write_seed_manifest(hand_off.session_id, plan_id, text)
                .await?;
            self.record_step(plan_id, PlanHandOffStep::Activation);
            Ok(())
        }
        .boxed()
    }

    /// Takes the plan's lock, then runs the steps the hand-off has not done; the lock is let go
    /// as they end, the bound's path included. Fails as a step fails.
    fn finish_hand_off(
        &self,
        hand_off: SessionHandOff,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            let hold = self.verdicts.plan_lock().acquire(hand_off.plan_id).await;
            self.run_steps(&hold, &hand_off).await?;
            Ok(())
        }
        .boxed()
    }
}

/// Runs `work` until `deadline`. Fails naming the step `step_under_way` reads when it stops: with
/// the work's own failure as the cause, or with [`StepsBoundPassed`] once the deadline passes.
async fn within_bound<T, E: Into<Box<dyn Error + Send + Sync>>>(
    deadline: Instant,
    step_under_way: impl Fn() -> PlanHandOffStep,
    work: impl Future<Output = Result<T, E>>,
) -> Result<T, HandOffStepFailed> {
    match tokio::time::timeout_at(deadline, work).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(failure)) => Err(HandOffStepFailed {
            step: step_under_way(),
            cause: failure.into(),
        }),
        Err(_elapsed) => Err(HandOffStepFailed {
            step: step_under_way(),
            cause: Box::new(StepsBoundPassed),
        }),
    }
}

#[cfg(test)]
mod tests;
