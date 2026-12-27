//! A plan handed to a fresh session, once its verdict's pivot is written: the steps that follow,
//! run under the plan's lock within one bound, and the daemon's side of the create's seeding port.
//!
//! Before the birth the steps read the hand-off's record and the plan again and answer the
//! planning driver's held request; then the create births the fresh session and finishes it, which
//! writes the planning transcript's file and the seed plan through this port; last the seed goes
//! through the queue under the hand-off's key. A timeout reports this attempt's current step
//! and releases the plan lock. A finish already holding the create key may still complete.

use std::convert::Infallible;
use std::error::Error;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_artifact::plans::verdict::PlanVerdicts;
use sidekicks_contracts::plan::{PlanHandOffStep, PlanState};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::queue::{PlanMessage, PlanMessageKind};
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_platforms::Spawner;
use sidekicks_provider::driver::contract::plan_verdict::{
    AnswerPlanParams, PlanVerdict, PlanVerdictAnswer,
};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_queue::service::RunQueue;
use sidekicks_session::checkpoints::copies::COPIES_LOCK;
use sidekicks_session::create::SessionCreation;
use sidekicks_session::create::hand_off::{HandOffSeeding, SessionHandOff};
use sidekicks_session::queue_store::plan_message::require_seed_destination;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::run_statement;
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, session_read_bound};
use tokio::time::Instant;

use crate::hand_over::TranscriptFileWriter;
use crate::plan_verdict::owner::PlanningDriver;
use crate::plan_verdict::seed::compose_seed;
use crate::plan_verdict::seed::writer_vocabulary::WriterVocabularyReader;

mod resume;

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
    /// Resolves the receiving distribution's existing mount for the transcript.
    pub(crate) spawner: Spawner,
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
    /// Creates sessions and validates new hand-off destinations.
    pub(super) creation: Arc<SessionCreation>,
    queue: Arc<RunQueue>,
    spawner: Spawner,
    transcripts: TranscriptFileWriter,
    names: WriterVocabularyReader,
    reads: Arc<DatabaseReadPool>,
    providers: Arc<ProviderRegistry>,
    read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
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

impl PlanHandOff {
    /// A hand-off over `deps`.
    pub(crate) fn new(deps: PlanHandOffDeps) -> Self {
        let PlanHandOffDeps {
            verdicts,
            creation,
            queue,
            spawner,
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
            spawner,
            transcripts,
            names,
            reads,
            providers,
            read_damaged_from_sequence,
        }
    }

    // The steps `run_steps` describes, each bounded by `deadline`.
    async fn run_steps_within(
        &self,
        deadline: Instant,
        hand_off: &SessionHandOff,
    ) -> Result<(), HandOffStepFailed> {
        let (planning, binding) = within_bound(
            deadline,
            || PlanHandOffStep::Birth,
            self.answer_planning_driver(hand_off),
        )
        .await?;
        let key = &hand_off.client_idempotency_key;
        within_bound(
            deadline,
            || PlanHandOffStep::Birth,
            self.creation.create_handed_off(key.clone()),
        )
        .await?;
        // A finish keeps the create key even if this wait times out. Only this
        // attempt can see its progress, so a late step cannot relabel a retry.
        let step = Arc::new(Mutex::new(PlanHandOffStep::Bind));
        let progress = Arc::clone(&step);
        let finish = self.creation.finish_handed_off(key.clone(), move |next| {
            *lock(&progress) = next;
        });
        let finished = within_bound(deadline, || *lock(&step), async {
            Ok::<_, Infallible>(finish.await)
        })
        .await?
        .map_err(|failure| HandOffStepFailed {
            step: failure.step,
            cause: Box::new(failure.failure),
        })?;
        if finished != SessionState::Active {
            return Ok(());
        }
        within_bound(
            deadline,
            || PlanHandOffStep::SeedMessage,
            Box::pin(self.send_seed(hand_off, &planning, binding)),
        )
        .await
    }

    // A planning request no longer held needs no second answer.
    async fn answer_planning_driver(
        &self,
        hand_off: &SessionHandOff,
    ) -> Result<(PlanningDriver, RuntimeBindingId), Box<dyn Error + Send + Sync>> {
        let plan = self
            .verdicts
            .read_plan(hand_off.plan_id)
            .await?
            .filter(|plan| {
                plan.state == PlanState::HandedOff
                    && plan.session_id == hand_off.planning_session_id
                    && plan.fresh_session_id == Some(hand_off.session_id)
            })
            .ok_or(PlanNotHandedOff)?;
        let (owner, binding) = PlanningDriver::proposer(
            &plan,
            &self.reads,
            &self.providers,
            &*self.read_damaged_from_sequence,
        )
        .await?;
        if !plan.holds_request {
            return Ok((owner, binding));
        }
        let answer = owner
            .driver
            .answer_plan(AnswerPlanParams {
                session_id: plan.session_id,
                plan_id: hand_off.plan_id,
                holds_request: plan.holds_request,
                verdict: PlanVerdict::HandOff {},
            })
            .await?;
        match answer {
            PlanVerdictAnswer::Answered { .. } | PlanVerdictAnswer::NotHeld {} => {}
        }
        Ok((owner, binding))
    }

    // Sends `hand_off`'s seed into its fresh session under the hand-off's key, unless an item is
    // already queued under it: the plan's text, cleaned of the planning provider's words when the
    // fresh session runs on another, and the pointer at the planning transcript's file.
    async fn send_seed(
        &self,
        hand_off: &SessionHandOff,
        planning: &PlanningDriver,
        binding: RuntimeBindingId,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let fresh_session_id = hand_off.session_id;
        let key = hand_off.client_idempotency_key.clone();
        let Some((artifact, text)) = self.verdicts.seed_for_delivery(hand_off).await? else {
            return Ok(());
        };
        let message = PlanMessage {
            plan_id: hand_off.plan_id,
            kind: PlanMessageKind::Seed,
            seed_artifact_id: Some(artifact),
            source_session_id: Some(hand_off.planning_session_id),
        };
        let bound = session_read_bound(
            self.read_damaged_from_sequence.as_ref(),
            &fresh_session_id,
            None,
        );
        let destination = self
            .creation
            .seed_destination(fresh_session_id, bound)
            .await?;
        require_seed_destination(Some(hand_off), &message, &destination.provider)?;
        let transcript = self
            .transcripts
            .planning_transcript_path(
                fresh_session_id,
                &self.spawner,
                self.providers.descriptor(&destination.provider)?,
                destination.place.as_ref(),
            )
            .await?;
        let crossing = if destination.provider == planning.provider {
            None
        } else {
            Some(
                self.names
                    .read(
                        hand_off.planning_session_id,
                        binding,
                        &planning.provider,
                        planning.bound_account.clone(),
                        planning.independent,
                        planning.driver.as_ref(),
                    )
                    .await?,
            )
        };
        let seed = compose_seed(&text, &transcript, crossing.as_ref())?;
        let (completion, mut linkage) = PlanVerdicts::hand_off_completion(hand_off);
        linkage.transactional_prelude.extend(destination.guards);
        self.queue
            .send_plan_message(
                fresh_session_id,
                message,
                seed,
                key,
                hand_off.device_id.clone(),
                (completion, linkage),
            )
            .await?;
        Ok(())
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
            // A timed-out finish still holds the create key. Serialize its actual
            // file publication with purge and check the destination after taking the hold.
            let copies = COPIES_LOCK.read(hand_off.session_id).await;
            let guard = hand_off.provisioning_guard();
            let current = self
                .reads
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, Box<dyn Error + Send + Sync>>(
                        run_statement(reader, &guard)?.row_count == 1,
                    )
                })
                .await?;
            if !current {
                return Err(PlanNotHandedOff.into());
            }
            self.transcripts
                .write_planning_transcript(
                    hand_off.planning_session_id,
                    hand_off.session_id,
                    copies,
                )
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
            if let Some(text) = self.verdicts.read_seed_source(hand_off).await? {
                Box::pin(self.verdicts.write_seed_manifest(hand_off, text)).await?;
            }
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
            self.run_steps(&hold, hand_off.planning_session_id, hand_off.session_id)
                .await?;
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
