//! A chain's question and its `Keep going`: once a chain has started as many runs as the person
//! allows, the engine asks once, on the chain's first run and in that run's session, under the
//! first run's own id as its wait. `Keep going` marks the first run kept going, appends the
//! answer's row and resumes every step held behind the question, with each held run's status
//! move, in one write across every session those runs live in.

use std::borrow::Cow;
use std::sync::LazyLock;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::approval::{ApprovalDecision, ApprovalState};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::UuidTextForm;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowName, WorkflowVersionId,
};
use sidekicks_contracts::workflow::run::gate_resolution::WorkflowGateKind;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::status::{WorkflowStepStatus, WorkflowWaitCause};
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::HourField;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{safe_int_column, text_column};
use tokio::sync::oneshot;

use crate::engine::WorkflowEngine;
use crate::engine::event_record::{EngineFault, RunEngineRecord};
use crate::engine::ports::{ApprovalCardRaiser, PortError, WorkflowApprovalCardRequest};
use crate::engine::tick::commit::RunTurnCommit;
use crate::engine::waits::{PersonWaitRefusal, step_key};
use crate::runs::gate_resolution::{
    ApprovalCardAnswer, RunEventKeys, WorkflowGateAnswer, gate_resolution_statement,
};
use crate::runs::record::chain_question_waiting_condition;

static LAST_WAIT_CLOSED: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT root.id, root.session_id FROM workflow_runs AS run
       JOIN workflow_runs AS root ON root.id = run.chain_root_run_id
      WHERE run.id = ?1 AND root.chain_kept_going = 0 AND NOT {waiting}",
        waiting = chain_question_waiting_condition("root.id")
    )
});

/// Withdraws the shared card after a held step leaves. A parallel step or trigger can still
/// hold the same question in another session.
pub(super) async fn close_chain_card(
    pool: &DatabaseReadPool,
    cards: &dyn ApprovalCardRaiser,
    run: WorkflowRunId,
    record: &RunEngineRecord,
) {
    let card = pool
        .read(ReadLength::Short, move |connection| {
            Ok::<_, PortError>(
                connection
                    .prepare_cached(&LAST_WAIT_CLOSED)?
                    .query_row([run.text().as_str()], |row| {
                        Ok((
                            text_column(row, 0, |text| WorkflowRunId::new(&text))?,
                            text_column(row, 1, |text| SessionId::new(&text))?,
                        ))
                    })
                    .optional()?,
            )
        })
        .await;
    let result = match card {
        Ok(Some((root, session))) => withdraw_chain_card(cards, root, session).await,
        Ok(None) => return,
        Err(error) => Err(error),
    };
    if let Err(error) = result {
        record
            .fault(None, EngineFault::CardWithdrawFailed, error.as_ref())
            .await;
    }
}

async fn withdraw_chain_card(
    cards: &dyn ApprovalCardRaiser,
    root: WorkflowRunId,
    session: SessionId,
) -> Result<(), PortError> {
    for result in cards.withdraw(session, vec![chain_wait_id(&root)]).await? {
        result?;
    }
    Ok(())
}

impl WorkflowEngine {
    /// Raises the root's shared question once a held trigger has recorded its pending start.
    pub(crate) async fn hold_trigger(&self, root: WorkflowRunId) -> Result<(), HandlerError> {
        raise_chain_card(&self.reloader.pool, self.controls.cards.as_ref(), root)
            .await
            .map_err(HandlerError::Internal)
    }

    /// A trigger replacement or removal can discard held starts across several chains. Walk
    /// only pending cards, in bounded pages, after the trigger rows commit.
    pub(crate) async fn close_unheld_chain_cards(&self) -> Result<(), PortError> {
        static ORPHANS: LazyLock<String> = LazyLock::new(|| {
            format!(
                "SELECT card.session_id, card.wait_id FROM approval_requests AS card
                 WHERE card.state = '{pending}' AND card.wait_id IS NOT NULL
                   AND card.node_id IS NULL AND (card.session_id, card.wait_id) > (?1, ?2)
                   AND NOT {waiting}
                 ORDER BY card.session_id, card.wait_id LIMIT 32",
                pending = <&'static str>::from(ApprovalState::Pending),
                waiting = chain_question_waiting_condition("card.workflow_run_id"),
            )
        });
        let mut cursor = [String::new(), String::new()];
        loop {
            let cards = self
                .reloader
                .pool
                .read(ReadLength::Short, move |connection| {
                    let mut statement = connection.prepare_cached(&ORPHANS)?;
                    let page = statement
                        .query_map(cursor, |row| {
                            Ok((
                                text_column(row, 0, |text| SessionId::new(&text))?,
                                text_column(row, 1, |text| WorkflowRunId::new(&text))?,
                            ))
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok::<_, PortError>(page)
                })
                .await?;
            let Some((session, root)) = cards.last() else {
                return Ok(());
            };
            cursor = [session.to_string(), root.to_string()];
            for (session, root) in cards {
                withdraw_chain_card(self.controls.cards.as_ref(), root, session).await?;
            }
        }
    }
}

/// Reuses the root's stable wait across steps, trigger fires and recovery. The card's write
/// checks again that someone is still waiting in case a decision raced this read.
pub(super) async fn raise_chain_card(
    pool: &DatabaseReadPool,
    cards: &dyn ApprovalCardRaiser,
    root: WorkflowRunId,
) -> Result<(), PortError> {
    if let Some(question) = pending_question(pool, root).await? {
        let card = tokio::task::spawn_blocking(move || {
            let prompt = chain_question_prompt(
                &question,
                &TimeZone::try_system()?,
                sidekicks_platforms::system_hour_field()?,
            );
            Ok::<_, PortError>(chain_card_request(&question, prompt))
        })
        .await??;
        if let Err(error) = cards.raise(card).await
            && pending_question(pool, root).await?.is_some()
        {
            return Err(error);
        }
    }
    Ok(())
}

static PENDING_QUESTION: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 WHERE {}",
        chain_question_waiting_condition("@root")
    )
});

async fn pending_question(
    pool: &DatabaseReadPool,
    root: WorkflowRunId,
) -> Result<Option<ChainQuestion>, PortError> {
    pool.read(ReadLength::Short, move |connection| {
        if !connection
            .prepare_cached(&PENDING_QUESTION)?
            .exists(named_params! { "@root": root.text().as_str() })?
        {
            return Ok(None);
        }
        Ok(read_chain_question(connection, &root)?)
    })
    .await
}

/// What a chain's question names, read from the chain's first run.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ChainQuestion {
    /// The chain's first run, which asks.
    pub(crate) root: WorkflowRunId,
    /// The first run's session, definition and version.
    pub(crate) keys: RunEventKeys,
    /// The name of the workflow the first run pins.
    pub(crate) workflow_name: WorkflowName,
    /// The runs the chain has started, the first run included.
    pub(crate) run_count: SafeInt<1>,
    /// When the first run started.
    pub(crate) started_at: Timestamp,
}

/// A step held behind its chain's question, and the session its run lives in.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ChainHeldStep {
    /// The session of the step's run.
    pub(crate) session_id: SessionId,
    /// The step.
    pub(crate) step: WorkflowStepKey,
}

/// An answer that keeps its chain going: an approval of the chain's question on the chain's first
/// run, the only answer [`keep_going_statements`] takes.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct KeepGoingAnswer(WorkflowGateAnswer);

/// Why an answer cannot keep its chain going.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum KeepGoingRefusal {
    /// The answer stops the chain rather than keeping it going.
    #[error("the answer does not approve the chain's question")]
    Rejected,
    /// The answer is on a run other than the chain's first.
    #[error("the answer is not on the chain's first run")]
    AnotherRun,
    /// The answer is to an approval step, not to the chain's question.
    #[error("the answer is not to the chain's question")]
    ApprovalStep,
}

impl KeepGoingAnswer {
    /// `answer` as the `Keep going` of the chain whose first run is `root`. Refused unless it is
    /// on `root`, answers the chain's question and approves it.
    pub(crate) fn new(
        root: &WorkflowRunId,
        answer: WorkflowGateAnswer,
    ) -> Result<Self, KeepGoingRefusal> {
        if answer.workflow_run_id != *root {
            return Err(KeepGoingRefusal::AnotherRun);
        }
        if answer.gate != WorkflowGateKind::Chain {
            return Err(KeepGoingRefusal::ApprovalStep);
        }
        if answer.outcome != ApprovalDecision::Approved {
            return Err(KeepGoingRefusal::Rejected);
        }
        Ok(Self(answer))
    }

    /// The chain's first run, which the answer is on.
    pub(crate) fn root(&self) -> WorkflowRunId {
        self.0.workflow_run_id
    }
}

/// A `Keep going` as the tick's inbox takes it: the answer, the approval card's own answer, when
/// it was given, and where the tick replies once its write commits, or refused because the chain
/// has no question left to answer.
pub(crate) struct KeepGoingIntake {
    /// The answer that keeps the chain going.
    pub(crate) answer: KeepGoingAnswer,
    /// The chain card's own answer, settled in the same write.
    pub(crate) card: ApprovalCardAnswer,
    /// When the person answered.
    pub(crate) at: WireInstant,
    /// Where the tick replies.
    pub(crate) reply: oneshot::Sender<Result<(), PersonWaitRefusal>>,
}

/// Where the live question is checked in [`keep_going_statements`]. Its refusal answers
/// `workflow.step.notWaiting`.
pub(crate) const KEEP_GOING_STATEMENT_INDEX: usize = 0;

// Only a first run holds a count, so another run's id matches nothing.
const CHAIN_QUESTION_SQL: &str = "SELECT run.session_id, version.definition_id,
    run.workflow_version_id, json_extract(version.definition_body, '$.name'),
    run.chain_run_count, run.started_at
  FROM workflow_runs AS run
  JOIN workflow_versions AS version ON version.id = run.workflow_version_id
  WHERE run.id = @root AND run.chain_run_count IS NOT NULL";

// A chain answered once is not answered again: the second answer matches no row.
const KEEP_GOING_SQL: &str = "UPDATE workflow_runs SET chain_kept_going = 1
  WHERE id = @root AND chain_run_count IS NOT NULL AND chain_kept_going = 0";

// Execution indexes count per run, so the run's id breaks a tie between runs started together.
static CHAIN_HELD_STEPS_SQL: LazyLock<String> = LazyLock::new(|| {
    let waiting = <&'static str>::from(WorkflowStepStatus::Waiting);
    let chain = <&'static str>::from(WorkflowWaitCause::Chain);
    format!(
        "SELECT step.workflow_run_id, step.node_id, step.attempt, step.execution_index,
    run.session_id
  FROM workflow_runs AS run
  JOIN workflow_steps AS step ON step.workflow_run_id = run.id
  WHERE run.chain_root_run_id = @root
    AND step.status = '{waiting}' AND step.wait_cause = '{chain}'
  ORDER BY run.started_at, run.id, step.execution_index"
    )
});

/// The wait a chain's question is asked under: its first run's own id, so a card raised again
/// after a restart is the same card.
pub(crate) fn chain_wait_id(root: &WorkflowRunId) -> UuidTextForm {
    UuidTextForm::new(root.text().as_str()).expect("a run id is a UUID in its text form")
}

/// What the question of the chain whose first run is `root` names; `None` when `root` is not a
/// stored first run. Fails when the read fails or a stored value does not read as its type.
pub(crate) fn read_chain_question(
    connection: &Connection,
    root: &WorkflowRunId,
) -> rusqlite::Result<Option<ChainQuestion>> {
    connection
        .prepare_cached(CHAIN_QUESTION_SQL)?
        .query_row(named_params! { "@root": root.text().as_str() }, |row| {
            Ok(ChainQuestion {
                root: *root,
                keys: RunEventKeys {
                    session_id: text_column(row, 0, |text| SessionId::new(&text))?,
                    definition_id: text_column(row, 1, |text| WorkflowDefinitionId::new(&text))?,
                    workflow_version_id: text_column(row, 2, |text| WorkflowVersionId::new(&text))?,
                },
                workflow_name: text_column(row, 3, |text| {
                    WorkflowName::new(text).ok_or(StoredNameOutOfBounds)
                })?,
                run_count: safe_int_column(row, 4)?,
                started_at: text_column(row, 5, |text| text.parse::<Timestamp>())?,
            })
        })
        .optional()
}

/// A stored workflow name that is empty or longer than a name may be.
#[derive(Debug, thiserror::Error)]
#[error("a stored workflow name is empty or longer than a name may be")]
struct StoredNameOutOfBounds;

/// The question's words: the workflow's name, the runs counted with thousands separators and the
/// first run's start in `time_zone`, its hour written as `hour_field` says, both the machine's.
pub(crate) fn chain_question_prompt(
    question: &ChainQuestion,
    time_zone: &TimeZone,
    hour_field: HourField,
) -> ComposedText {
    let started_at = question.started_at.to_zoned(time_zone.clone());
    let start = hour_field.time_of_day(started_at.hour(), started_at.minute());
    ComposedText::new(format!(
        "{name} has started {count} runs from its {start} start. Keep going?",
        name = question.workflow_name.as_str(),
        count = grouped_thousands(question.run_count.get()),
    ))
    .expect("the question holds its fixed words")
}

// `count` with a comma between each group of three digits: 2,000.
fn grouped_thousands(count: u64) -> String {
    let digits = count.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (position, digit) in digits.chars().enumerate() {
        if position > 0 && (digits.len() - position).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// The card that asks `question` as `prompt`, raised on the chain's first run, in its session,
/// under [`chain_wait_id`] and the workflow's name; it names no step, since the question belongs to
/// the run.
pub(crate) fn chain_card_request(
    question: &ChainQuestion,
    prompt: ComposedText,
) -> WorkflowApprovalCardRequest {
    WorkflowApprovalCardRequest {
        session_id: question.keys.session_id,
        run_id: question.root,
        workflow_name: question.workflow_name.clone(),
        step: None,
        wait_id: chain_wait_id(&question.root),
        prompt,
    }
}

/// Checks either answer in the same write as the card. The final held step or trigger may
/// disappear after the card is read. A rebuild already has the decision and skips this check.
pub(super) fn chain_question_guard(root: &WorkflowRunId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(PENDING_QUESTION.as_str()),
        bindings: StatementBindings::Named(vec![text_binding("@root", root.text().as_str())]),
        expected_row_count: Some(1),
    }
}

/// Checks the question, marks the first run kept going and records the answer.
pub(crate) fn keep_going_statements(answer: &KeepGoingAnswer) -> Vec<WriteStatement> {
    let KeepGoingAnswer(answer) = answer;
    vec![
        chain_question_guard(&answer.workflow_run_id),
        kept_going_statement(&answer.workflow_run_id),
        gate_resolution_statement(answer),
    ]
}

/// Marks the chain's first run `root` kept going, expecting
/// one row, so a run that is no first run or a chain already answered refuses the write. A rebuild
/// applies it from the answer's `workflow.gate.resolved` alone, since the answer's row is no
/// projection.
pub(crate) fn kept_going_statement(root: &WorkflowRunId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(KEEP_GOING_SQL),
        bindings: StatementBindings::Named(vec![text_binding("@root", root.text().as_str())]),
        expected_row_count: Some(1),
    }
}

/// The steps held behind the question of the chain whose first run is `root`, by their run's start
/// and then their execution index, through the chain's index. The caller writes one
/// `workflow.phase.resumed` per step, and the event of each run's new status, in the write that
/// answers `Keep going`. Fails when the read fails or a stored value does not read as its type.
pub(crate) fn read_chain_held_steps(
    connection: &Connection,
    root: &WorkflowRunId,
) -> rusqlite::Result<Vec<ChainHeldStep>> {
    connection
        .prepare_cached(&CHAIN_HELD_STEPS_SQL)?
        .query_map(named_params! { "@root": root.text().as_str() }, |row| {
            Ok(ChainHeldStep {
                session_id: text_column(row, 4, |text| SessionId::new(&text))?,
                step: step_key(row)?,
            })
        })?
        .collect()
}

/// Keep going's write of `answer` at `at` over `commits`, one fresh turn of each run it touches,
/// the chain's first run's among them. The first run checks the question, marks it kept going
/// and records its answer, then settles `card` and emits its answer event and
/// `workflow.gate.resolved` with no node, then each of `held` resumed in its run's turn. Each
/// turn's status move is drafted as it commits; the caller commits them together with
/// [`RunTurnCommit::append_together`], whose refusal at [`KEEP_GOING_STATEMENT_INDEX`] means the
/// chain has no question left to answer.
pub(crate) fn keep_going_write(
    answer: &KeepGoingAnswer,
    card: ApprovalCardAnswer,
    mut commits: Vec<RunTurnCommit>,
    held: &[ChainHeldStep],
    at: &WireInstant,
) -> Vec<RunTurnCommit> {
    let KeepGoingAnswer(gate) = answer;
    let root = commits
        .iter()
        .position(|commit| commit.run_id() == gate.workflow_run_id)
        .expect("the chain's first run has its turn");
    commits[..=root].rotate_right(1);
    commits[0].answer_gate(gate, card, keep_going_statements(answer), at);
    for held_step in held {
        commits
            .iter_mut()
            .find(|commit| commit.run_id() == held_step.step.workflow_run_id)
            .expect("each held step's run has its turn")
            .resume_step(&held_step.step, None, WorkflowWaitCause::Chain, at);
    }
    commits
}

#[cfg(test)]
mod tests {
    use super::{KeepGoingAnswer, KeepGoingRefusal};
    use crate::runs::gate_resolution::tests::gate_answer;
    use rstest::rstest;
    use sidekicks_contracts::approval::ApprovalDecision;
    use sidekicks_contracts::workflow::run::gate_resolution::WorkflowGateKind;
    use sidekicks_contracts::workflow::run::id::WorkflowRunId;

    const ROOT_RUN_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e82";
    const FIRST_JOINED_RUN_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e83";
    fn run_id(text: &str) -> WorkflowRunId {
        WorkflowRunId::new(text).expect("the test's run id")
    }

    /// Mutation: drop the outcome check, so `Stop them all` marks the chain kept going; or drop
    /// either of the other two checks, so another run's or an approval step's answer does.
    #[rstest]
    #[case::a_rejection(
        ROOT_RUN_ID,
        WorkflowGateKind::Chain,
        ApprovalDecision::Rejected,
        KeepGoingRefusal::Rejected
    )]
    #[case::another_run(
        FIRST_JOINED_RUN_ID,
        WorkflowGateKind::Chain,
        ApprovalDecision::Approved,
        KeepGoingRefusal::AnotherRun
    )]
    #[case::an_approval_step(
        ROOT_RUN_ID,
        WorkflowGateKind::HumanApproval,
        ApprovalDecision::Approved,
        KeepGoingRefusal::ApprovalStep
    )]
    fn only_the_first_runs_approval_of_its_question_keeps_a_chain_going(
        #[case] answer_run_id: &str,
        #[case] gate: WorkflowGateKind,
        #[case] outcome: ApprovalDecision,
        #[case] expected: KeepGoingRefusal,
    ) {
        assert_eq!(
            KeepGoingAnswer::new(
                &run_id(ROOT_RUN_ID),
                gate_answer(answer_run_id, 1, gate, outcome)
            ),
            Err(expected)
        );
    }
}
