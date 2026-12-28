//! A person's answer to a step waiting on them: the engine's door that sends it to the tick, with
//! an approval card's own answer or a chain card's `Keep going`, and the tick's intake, which
//! checks it against the wait the step holds in the tick's live record, then makes it the step's
//! resume and its settlement, which the step's turn writes in one write with the card's answer.

use sidekicks_contracts::question::QuestionWaitOutcome;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::UuidTextForm;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use tokio::sync::{mpsc, oneshot};

use super::{PersonWaitAnswer, PersonWaitRefusal, WaitingPersonStep, settle_person_wait};
use crate::engine::chain::{KeepGoingAnswer, KeepGoingIntake};
use crate::engine::tick::commit::RunTurnCommit;
use crate::engine::tick::{EngineTickInput, StepReport, StepReportKind, StepSettlement};
use crate::runs::gate_resolution::{
    ApprovalCardAnswer, WorkflowGateAnswer, gate_resolution_statement,
};

/// The engine's door for a person's answer to a step waiting on them, from the session's question
/// or approval card or the run's step panel, and for a chain card's `Keep going`: the tick settles
/// the wait in one write and replies once it commits, so the first answer through either door
/// settles it.
#[derive(Clone)]
pub struct EngineAnswers {
    inbox: mpsc::Sender<EngineTickInput>,
}

/// Why an answer did not settle its wait; nothing was written.
#[derive(Debug, thiserror::Error)]
pub enum WaitAnswerError {
    /// The step no longer waits on this answer.
    #[error(transparent)]
    Refused(#[from] PersonWaitRefusal),
    /// The engine did not take the answer: its tick has stopped, or dropped the reply when the
    /// answer's write failed.
    #[error("the workflow engine did not take the answer")]
    Closed,
}

/// A form or reply takes its device from the answering connection. An approval already has
/// that device on its gate and card.
#[derive(Clone)]
pub(crate) enum AnswerSource {
    /// The device answering a form or reply.
    Question(DeviceId),
    /// The gate answer and the approval card it settles.
    Gate(Box<(WorkflowGateAnswer, ApprovalCardAnswer)>),
}

/// A person's answer as the tick's inbox takes it: the wait it names, the answer, an approval
/// card's gate answer and the card's own, when it was given and where the tick replies once the
/// answer is settled.
pub(crate) struct PersonWaitIntake {
    /// The wait the answer names.
    pub(crate) wait_id: UuidTextForm,
    /// The answer.
    pub(crate) answer: PersonWaitAnswer,
    /// The authenticated device or the approval carrying it.
    pub(crate) source: AnswerSource,
    /// When the person answered.
    pub(crate) at: WireInstant,
    /// Where the tick replies: settled, or refused because the step no longer waits on it.
    pub(crate) reply: oneshot::Sender<Result<(), PersonWaitRefusal>>,
}

/// An answer that settles its step: the step's resume, an approval's card and gate answers before
/// it, and the step's `Completed` settlement after.
pub(crate) struct AnsweredStep {
    /// The waiting step the answer resumes.
    waiting: WaitingPersonStep,
    /// Only the winning answer's source goes into the settlement.
    source: AnswerSource,
    /// When the person answered.
    at: WireInstant,
    /// The step's settlement on the answer.
    settlement: StepSettlement,
}

impl EngineAnswers {
    /// The door over the tick's `inbox`.
    pub(crate) fn new(inbox: mpsc::Sender<EngineTickInput>) -> Self {
        Self { inbox }
    }

    /// Answers the form or reply wait `wait_id` with `answer`, given now, and returns once the
    /// write that settles it commits. Refused [`PersonWaitRefusal::NotHeld`] when a step still
    /// waits under it but no live run holds it, [`PersonWaitRefusal::NotWaiting`] when no step
    /// waits on it as this answer's kind, and [`WaitAnswerError::Closed`] when the tick did not
    /// take it.
    pub async fn answer_wait(
        &self,
        wait_id: UuidTextForm,
        answer: PersonWaitAnswer,
        device: DeviceId,
    ) -> Result<(), WaitAnswerError> {
        self.send_answer(
            wait_id,
            answer,
            AnswerSource::Question(device),
            WireInstant::now(),
        )
        .await
    }

    /// Answers the approval wait `wait_id` with `gate`'s decision at its `resolved_at`, writing
    /// `card`, the approval card's own answer, and `gate`'s row in the step's write, and returns
    /// once that write commits. Refused and closed as [`EngineAnswers::answer_wait`] is.
    pub async fn answer_gate(
        &self,
        wait_id: UuidTextForm,
        gate: WorkflowGateAnswer,
        card: ApprovalCardAnswer,
    ) -> Result<(), WaitAnswerError> {
        let answer = PersonWaitAnswer::Approval(gate.outcome);
        let at = gate.resolved_at.clone();
        self.send_answer(
            wait_id,
            answer,
            AnswerSource::Gate(Box::new((gate, card))),
            at,
        )
        .await
    }

    /// Keeps going the chain whose question `gate` approves on its first run, writing `card`, the
    /// approval card's own answer, and `gate`'s row in the write that resumes its held steps, and
    /// returns once that write commits. Refused [`PersonWaitRefusal::NotWaiting`] when `gate` does
    /// not approve a chain's question or the chain has no question left to answer, and
    /// [`WaitAnswerError::Closed`] when the tick did not take it.
    pub async fn keep_going(
        &self,
        gate: WorkflowGateAnswer,
        card: ApprovalCardAnswer,
    ) -> Result<(), WaitAnswerError> {
        let at = gate.resolved_at.clone();
        let root = gate.workflow_run_id;
        let answer =
            KeepGoingAnswer::new(&root, gate).map_err(|_refusal| PersonWaitRefusal::NotWaiting)?;
        let (reply, replied) = oneshot::channel();
        let intake = KeepGoingIntake {
            answer,
            card,
            at,
            reply,
        };
        self.ask(EngineTickInput::KeepGoing(Box::new(intake)), replied)
            .await
    }

    // Sends `answer` to the wait `wait_id`, with an approval's gate and card answers, given at
    // `at`, and waits for the tick's reply.
    pub(super) async fn send_answer(
        &self,
        wait_id: UuidTextForm,
        answer: PersonWaitAnswer,
        source: AnswerSource,
        at: WireInstant,
    ) -> Result<(), WaitAnswerError> {
        let (reply, replied) = oneshot::channel();
        let intake = PersonWaitIntake {
            wait_id,
            answer,
            source,
            at,
            reply,
        };
        self.ask(EngineTickInput::Answer(intake), replied).await
    }

    // Sends `input` to the tick and waits for its reply on `replied`.
    async fn ask(
        &self,
        input: EngineTickInput,
        replied: oneshot::Receiver<Result<(), PersonWaitRefusal>>,
    ) -> Result<(), WaitAnswerError> {
        self.inbox
            .send(input)
            .await
            .map_err(|_closed| WaitAnswerError::Closed)?;
        replied
            .await
            .map_err(|_dropped| WaitAnswerError::Closed)??;
        Ok(())
    }
}

/// The answer of `intake` to `waiting`, the step its wait id names, on the step's `input`, made
/// the step's resume and settlement. Refused `NotWaiting`, nothing written, as
/// [`settle_person_wait`] refuses, and also when an approval comes without its gate and card
/// answers or with a gate answer whose outcome differs from its decision, or a form or a reply
/// comes with them.
pub(crate) fn answered_step(
    waiting: &WaitingPersonStep,
    intake: &PersonWaitIntake,
    input: Vec<WorkflowItem>,
) -> Result<AnsweredStep, PersonWaitRefusal> {
    let is_gate_answer_its_own = match (&intake.answer, &intake.source) {
        (PersonWaitAnswer::Approval(decision), AnswerSource::Gate(pair)) => {
            pair.0.outcome == *decision
        }
        (PersonWaitAnswer::Form(_) | PersonWaitAnswer::Reply(_), AnswerSource::Question(_)) => true,
        (PersonWaitAnswer::Approval(_), AnswerSource::Question(_))
        | (PersonWaitAnswer::Form(_) | PersonWaitAnswer::Reply(_), AnswerSource::Gate(_)) => false,
    };
    if !is_gate_answer_its_own {
        return Err(PersonWaitRefusal::NotWaiting);
    }
    let settlement = settle_person_wait(waiting, intake.answer.clone(), &intake.at, input)?;
    Ok(AnsweredStep {
        waiting: waiting.clone(),
        source: intake.source.clone(),
        at: intake.at.clone(),
        settlement,
    })
}

impl AnsweredStep {
    /// Writes the answer into `commit` in its order: an approval's card settled with its answer
    /// event, then its gate answer row and `workflow.gate.resolved`, then the step's resume keyed
    /// on its wait id, then for a form or a reply its question settled `answered`; answers the
    /// step's settlement as its report, which the tick hands to the commit's `report` in the same
    /// turn.
    pub(crate) fn resume(self, commit: &mut RunTurnCommit) -> StepReport {
        let Self {
            waiting,
            source,
            at,
            settlement,
        } = self;
        let question_device = match source {
            AnswerSource::Gate(pair) => {
                let (gate, card) = *pair;
                let row = gate_resolution_statement(&gate);
                commit.answer_gate(&gate, card, vec![row], &at);
                None
            }
            AnswerSource::Question(device) => Some(device),
        };
        commit.resume_step(&waiting.step, Some(&waiting.wait_id), waiting.cause, &at);
        if let Some(device) = question_device {
            commit.settle_wait_question(
                &waiting.wait_id,
                QuestionWaitOutcome::Answered,
                Some(device),
                &at,
            );
        }
        StepReport {
            step: waiting.step,
            at,
            kind: StepReportKind::Settled(settlement),
        }
    }
}
