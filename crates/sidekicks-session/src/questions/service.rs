//! The question record's intake from the drivers: a question a provider asks is recorded open in
//! one write, which moves its run to `waitingForInput` when its agent waits, and a question the
//! provider withdraws is canceled in one write that moves its run back to `running`; one waiting
//! for its run is canceled with the run unmoved. Replies and withdrawals use the live delivery.
//! A driver's stable request id prioritizes matching pages after restart, so the new delivery
//! can take an unsettled card or an orphaned reply once. A workflow question opens once per wait.

use std::collections::HashMap;
use std::error::Error;
use std::sync::LazyLock;
use std::sync::{Arc, Mutex};

use super::answer_text::AnswerMessage;
use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::{Connection, named_params};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::question::{
    QuestionAskedPayload, QuestionAskedState, QuestionCanceledPayload, QuestionCanceledReason,
    QuestionClose, QuestionId, QuestionPrompt, QuestionResolveResponse, RunQuestionAskedPayload,
    WaitQuestionAskedPayload,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::{InterventionState, InterventionType};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::{UuidTextForm, mint_uuid_v7};
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_contracts::wire::text::{FreeFormText, TextError};
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::port::question::{
    ProviderQuestion, ProviderQuestionWithdrawal, QuestionPort, ToolServerQuestionAnswer,
    WaitingQuestionOpening, is_tool_server_request_id,
};
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
#[cfg(test)]
use sidekicks_std::pause_point::PausePoint;
use sidekicks_std::port_registration::{PortRegistration, PortRegistrationError};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::session::append_lock::SESSION_APPEND_LOCK;
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventAppender, SessionEventDraft, SessionEventDraftError,
    SessionEventLinkage,
};

use crate::driver_resolution::LiveRunDriverError;
use crate::questions::orphaned_answers::OrphanedSecretAnswers;
use crate::questions::schema::QuestionState;
use crate::questions::store::{
    QuestionRecovery, insert_question_statement, question_input_digest, read_open_wait_question,
    read_question, read_unsettled_among,
};
use crate::questions::waits::QuestionWaits;
use crate::run::engine::RunEngine;
use crate::run::engine::errors::RunEngineError;
use crate::run::state_change::{RunStateChange, RunWriteCompanions};

#[cfg(any(test, feature = "test-support"))]
pub mod test_fixture;

/// The statements [`QuestionsService`] prepares on a read connection: a record, its pages,
/// whether its run has an interrupt recorded, which held questions are still open, the unsettled
/// questions a request sent again returns to, the orphaned answers a question asked again takes,
/// the orphaned answers a session's continues owe, a session's open questions that came on a
/// request, a workflow wait's question and the session's current cards.
pub const QUESTION_STATEMENT_CAPACITY: usize = 10;

// Whether a person's or the daemon's interrupt of the run was asked for or carried out.
static RUN_INTERRUPTED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT EXISTS (SELECT 1 FROM interventions
   WHERE target_run_id = @runId AND type = '{interrupt}'
     AND state IN ('{requested}', '{accepted}', '{applied}', '{degraded}'))",
        interrupt = <&'static str>::from(InterventionType::Interrupt),
        requested = <&'static str>::from(InterventionState::Requested),
        accepted = <&'static str>::from(InterventionState::Accepted),
        applied = <&'static str>::from(InterventionState::Applied),
        degraded = <&'static str>::from(InterventionState::Degraded)
    )
});

/// The provider request a held question's answer goes back under.
#[derive(Clone)]
pub(super) struct HeldRequest {
    /// The session.
    pub(super) session_id: SessionId,
    /// The run that holds it.
    pub(super) run_id: RunId,
    /// The current delivery for the answer and withdrawal.
    pub(super) request_id: String,
    /// Who sends the answer on.
    pub(super) answered_by: HeldRequestAnswerer,
    /// Whether its question's record is written; until then a read of the settled questions
    /// keeps it.
    pub(super) is_recorded: bool,
    /// The reply a tool server kept for its next ask, until its settle.
    pub(super) kept_answer: Option<KeptAnswer>,
}

/// A reply a tool server kept for its next ask: an answer, with the person's turn as it was
/// composed before the answer went out and the device that answered, or the form closed and the
/// device that closed it.
#[derive(Clone)]
pub(super) enum KeptAnswer {
    /// The person's answers.
    Answers {
        /// The person's turn.
        message: AnswerMessage,
        /// The device that answered.
        device_id: DeviceId,
    },
    /// The form closed unanswered, which settles the question canceled.
    Close {
        /// How the person closed it.
        close: QuestionClose,
        /// The device that closed it.
        device_id: DeviceId,
    },
}

/// Who sends a held question's answer to whoever asked it.
#[derive(Clone)]
pub(super) enum HeldRequestAnswerer {
    /// The run's driver, to its provider.
    Driver,
    /// The tool-server client, to the server whose task asked.
    ToolServerTask(Arc<dyn ToolServerQuestionAnswer>),
}

/// Why a question was not recorded, answered or withdrawn; nothing of the failed write is kept.
#[derive(Debug, thiserror::Error)]
pub enum QuestionError {
    /// A refusal with its code.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The run's move, with the record's write in it, was not written.
    #[error("the question's run move was not written")]
    Engine(#[from] RunEngineError),
    /// The record's write was not kept.
    #[error("the question's write was not kept")]
    Append(#[from] SessionEventAppendError),
    /// An event breaks a check of its type.
    #[error("the question's event could not be drafted")]
    Draft(#[from] SessionEventDraftError),
    /// The provider's request held no question.
    #[error("the provider's request {request_id} asks no question")]
    NoQuestions {
        /// The provider's request id.
        request_id: String,
    },
    /// The run's provider has no driver, or the run is bound to none.
    #[error(transparent)]
    NoDriver(#[from] LiveRunDriverError),
    /// The driver did not take the answer; nothing was written.
    #[error("the provider's driver did not take the answer")]
    Driver(#[from] DriverError),
    /// No provider request is held for an open question whose answer a tool server kept.
    #[error("no provider request is held for question {question_id}")]
    RequestNotHeld {
        /// The question.
        question_id: QuestionId,
    },
    /// A settle of a kept reply found none kept.
    #[error("no reply is kept for question {question_id}")]
    AnswerNotKept {
        /// The question.
        question_id: QuestionId,
    },
    /// The log holds no `question.asked` for a recorded question.
    #[error("the log holds no question.asked for question {question_id}")]
    AskedMissing {
        /// The question.
        question_id: QuestionId,
    },
    /// The person's turn could not be written as message text.
    #[error("the answer's words cannot be a message")]
    AnswerText(#[source] TextError),
    /// The workflow waits' port is not registered.
    #[error(transparent)]
    WaitsUnregistered(#[from] PortRegistrationError),
    /// The workflow wait did not take the answer.
    #[error("the workflow wait did not take the answer")]
    Wait(#[source] Box<dyn Error + Send + Sync>),
    /// The tool server whose task asked could not be sent the answer; nothing was written.
    #[error("the tool server's task did not take the answer")]
    ToolServerTask(#[source] Box<dyn Error + Send + Sync>),
    /// A read of the question rows did not reach a connection.
    #[error(transparent)]
    Read(#[from] DatabaseReadError),
    /// SQLite refused a read, or a stored column does not read as its type.
    #[error("a read of the question rows failed")]
    Database(#[from] rusqlite::Error),
    /// An orphaned answer's mark was not written.
    #[error("an orphaned answer's mark was not written")]
    Write(#[from] WriteError),
}

/// What `question.resolve` came to: its response, and, for an orphaned answer, kept because no
/// provider request held its question, the session and run whose continue owes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionResolution {
    /// The record's settled state, or `kept` for an answer a tool server kept for its next ask.
    pub response: QuestionResolveResponse,
    /// The session and run of an orphaned answer or close, kept because no provider request held
    /// its question, which the run's continue owes.
    pub orphaned: Option<(SessionId, RunId)>,
}

/// Records the questions the drivers hand, answers them and cancels the ones they withdraw.
pub struct QuestionsService {
    pub(super) appender: Arc<SessionEventAppender>,
    pub(super) reads: Arc<DatabaseReadPool>,
    pub(super) writer: Arc<DatabaseWriter>,
    pub(super) engine: Arc<RunEngine>,
    pub(super) providers: Arc<ProviderRegistry>,
    pub(super) waits: PortRegistration<Arc<dyn QuestionWaits>>,
    // Answers, withdrawals and takes of one question take turns.
    pub(super) question_lock: KeyedLock<QuestionId>,
    // Each open held question's provider request; never locked across an await.
    held_requests: Mutex<HashMap<QuestionId, HeldRequest>>,
    // The answers given with a secret while no request held their question, never written.
    pub(super) orphaned_secrets: OrphanedSecretAnswers,
    // Told each time a request is held or a question's record lands, so a test awaits either
    // instead of polling.
    #[cfg(test)]
    pub(super) held_or_recorded: tokio::sync::Notify,
    // Where a test holds a waiting question's take after its refused open, between its read of the
    // run and its read of the question.
    #[cfg(test)]
    pub(super) waiting_take_pause: PausePoint,
}

/// The three ways a question's record is written: open, waiting for its run, or open where its
/// run reads running and else waiting for it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum QuestionRecording {
    /// Open.
    Open,
    /// Waiting for its run.
    WaitingForRun,
    /// Open, else, where the run does not read running, waiting for it.
    OpenElseWaitingForRun,
}

impl QuestionsService {
    /// A service writing through `appender`, reading through `reads`, marking orphaned answers'
    /// hands through `writer`, moving runs through `engine` and reaching each run's provider
    /// through its driver in `providers`.
    pub fn new(
        appender: Arc<SessionEventAppender>,
        reads: Arc<DatabaseReadPool>,
        writer: Arc<DatabaseWriter>,
        engine: Arc<RunEngine>,
        providers: Arc<ProviderRegistry>,
    ) -> Self {
        Self {
            appender,
            reads,
            writer,
            engine,
            providers,
            waits: PortRegistration::new("question waits"),
            question_lock: KeyedLock::new(),
            held_requests: Mutex::new(HashMap::new()),
            orphaned_secrets: OrphanedSecretAnswers::default(),
            #[cfg(test)]
            held_or_recorded: tokio::sync::Notify::new(),
            #[cfg(test)]
            waiting_take_pause: PausePoint::default(),
        }
    }

    /// The workflow waits' port, which the workflow engine registers once.
    pub fn waits(&self) -> &PortRegistration<Arc<dyn QuestionWaits>> {
        &self.waits
    }

    /// Records `questions` open as the question the workflow wait `wait_id` holds in `session_id`,
    /// a form wait's execution and fields beside them, and answers its id. Under the
    /// session's append hold, a wait already holding an open question answers that one and
    /// nothing is written, so a wait asked again asks once. Fails as the read, the draft or the
    /// write fails.
    pub async fn ask_for_wait(
        &self,
        session_id: SessionId,
        wait_id: UuidTextForm,
        questions: BoundedVec<QuestionPrompt, 1, { usize::MAX }>,
        form: Option<(WorkflowStepKey, JsonRecord)>,
    ) -> Result<QuestionId, QuestionError> {
        let hold = SESSION_APPEND_LOCK.acquire(session_id).await;
        if let Some(question_id) = self.open_wait_question(session_id, wait_id).await? {
            return Ok(question_id);
        }
        let question_id =
            QuestionId::try_from(mint_uuid_v7()).expect("a minted UUID is in a question id's form");
        let (form_step, form_schema) = form.unzip();
        let asked = QuestionAskedPayload::Wait(WaitQuestionAskedPayload {
            question_id,
            session_id,
            run_id: None,
            answer_mapping_digest: None,
            wait_id,
            state: None,
            form_schema,
            form_step,
            is_tool_server_form: None,
            is_agent_waiting: true,
            questions,
        });
        let insert = insert_question_statement(&asked);
        let event = SessionEventDraft::of_session(session_id, &SessionEvent::QuestionAsked(asked))?;
        self.appender
            .append_held(
                &hold,
                event,
                SessionEventLinkage {
                    transactional_prelude: vec![insert],
                    ..SessionEventLinkage::default()
                },
            )
            .await?;
        Ok(question_id)
    }

    /// The open question the workflow wait `wait_id` holds in `session_id`, `None` where it holds
    /// none open. Fails as the read fails.
    pub async fn open_wait_question(
        &self,
        session_id: SessionId,
        wait_id: UuidTextForm,
    ) -> Result<Option<QuestionId>, QuestionError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QuestionError>(read_open_wait_question(reader, &session_id, &wait_id)?)
            })
            .await
    }

    /// Records `question` open under a minted id: when its agent waits, in the write that moves
    /// its run from `running` to `waitingForInput`, keeping its request for the answer, which
    /// `answered_by` sends on; else in a write of its own, the run unmoved. Fails as the draft,
    /// the move or the write fails.
    pub(super) async fn take_question(
        &self,
        question: ProviderQuestion,
        answered_by: HeldRequestAnswerer,
    ) -> Result<QuestionId, QuestionError> {
        let (question_id, _state) = self
            .record(question, answered_by, QuestionRecording::Open)
            .await?;
        Ok(question_id)
    }

    /// Records `question` under a minted id as `recording` names, holding its request, where its
    /// agent waits or it waits for its run, from before its record's write: a withdrawal that
    /// lands meanwhile finds the hold, waits on this question's lock for the record, and settles
    /// it. A refused open falls back to the waiting record under the same id and lock, its hold
    /// kept. The same pages and answer mapping can reattach an unheld open or waiting card.
    /// An orphaned answer needs no new card, even while another question waits in line.
    /// Returns the id and the state recorded. Fails as the
    /// read, the draft, the move, the write or the orphaned answer's hand fails, the hold let go.
    pub(super) async fn record(
        &self,
        question: ProviderQuestion,
        answered_by: HeldRequestAnswerer,
        recording: QuestionRecording,
    ) -> Result<(QuestionId, QuestionAskedState), QuestionError> {
        let ProviderQuestion {
            session_id,
            run_id,
            request_id,
            recovery_request_id,
            answer_mapping_digest,
            questions,
            is_agent_waiting,
            is_tool_server_form,
        } = question;
        let questions = BoundedVec::new(questions).ok_or_else(|| QuestionError::NoQuestions {
            request_id: request_id.clone(),
        })?;
        let mut state = match recording {
            QuestionRecording::Open | QuestionRecording::OpenElseWaitingForRun => {
                QuestionAskedState::Open
            }
            QuestionRecording::WaitingForRun => QuestionAskedState::WaitingForRun,
        };
        // Only the tool-server client can mint ids that restart cleanup withdraws.
        let provider_request_id = match &answered_by {
            HeldRequestAnswerer::Driver => {
                let id = recovery_request_id.unwrap_or_else(|| request_id.clone());
                FreeFormText::new(id)
                    .ok()
                    .filter(|id| !is_tool_server_request_id(id.as_str()))
            }
            HeldRequestAnswerer::ToolServerTask(_) => FreeFormText::new(request_id.clone()).ok(),
        };
        if is_agent_waiting
            && matches!(answered_by, HeldRequestAnswerer::Driver)
            && self.held_question_of(session_id, &request_id).is_none()
            && let Some(mapping) = &answer_mapping_digest
            && let Some(input_digest) = question_input_digest(questions.as_slice())
        {
            let recovery = QuestionRecovery {
                session_id,
                run_id,
                provider_request_id: provider_request_id.clone(),
                input_digest,
                answer_mapping_digest: mapping.clone(),
                is_tool_server_form,
            };
            if let Some(held) = self.recover_question(&request_id, recovery).await? {
                return Ok(held);
            }
        }
        let question_id =
            QuestionId::try_from(mint_uuid_v7()).expect("a minted UUID is in a question id's form");
        let asked = |state| {
            QuestionAskedPayload::Run(RunQuestionAskedPayload {
                question_id,
                session_id,
                run_id,
                state,
                provider_request_id: provider_request_id.clone(),
                answer_mapping_digest: answer_mapping_digest.clone(),
                wait_id: None,
                form_schema: None,
                is_tool_server_form,
                is_agent_waiting,
                questions: questions.clone(),
            })
        };
        let is_run_moved = |state| is_agent_waiting && state == QuestionAskedState::Open;
        let held = HeldRequest {
            session_id,
            run_id,
            request_id,
            answered_by,
            is_recorded: false,
            kept_answer: None,
        };
        let _question_hold = self.question_lock.acquire(question_id).await;
        // Taken before the read of settled holds, which keeps a hold whose record is unwritten.
        if is_agent_waiting || state == QuestionAskedState::WaitingForRun {
            self.hold_request(question_id, held);
        }
        let mut recorded = match self.forget_settled_requests().await {
            Ok(()) => {
                self.write_record(asked(state), session_id, run_id, is_run_moved(state))
                    .await
            }
            Err(failure) => Err(failure),
        };
        if recording == QuestionRecording::OpenElseWaitingForRun
            && matches!(
                recorded,
                Err(QuestionError::Engine(RunEngineError::Refused(_)))
            )
        {
            // The run does not read running, so the question waits for it.
            state = QuestionAskedState::WaitingForRun;
            recorded = self
                .write_record(asked(state), session_id, run_id, is_run_moved(state))
                .await;
        }
        if let Err(failure) = recorded {
            self.forget_held_request(&question_id);
            return Err(failure);
        }
        if let Some(held) = lock(&self.held_requests).get_mut(&question_id) {
            held.is_recorded = true;
        }
        #[cfg(test)]
        self.held_or_recorded.notify_waiters();
        Ok((question_id, state))
    }

    // Writes `asked`'s record, in session `session_id`: where `is_run_moved`, in the write that
    // moves run `run_id` from `running` to `waitingForInput`; else in a write of its own.
    async fn write_record(
        &self,
        asked: QuestionAskedPayload,
        session_id: SessionId,
        run_id: RunId,
        is_run_moved: bool,
    ) -> Result<(), QuestionError> {
        let insert = insert_question_statement(&asked);
        let event = SessionEventDraft::of_session(session_id, &SessionEvent::QuestionAsked(asked))?;
        if is_run_moved {
            self.engine
                .transition(
                    RunStateChange {
                        expected_state: Some(RunState::Running),
                        ..RunStateChange::new(run_id, RunStateEntry::WaitingForInput)
                    },
                    RunWriteCompanions {
                        statements: vec![insert],
                        preceding_events: vec![event],
                        ..RunWriteCompanions::default()
                    },
                )
                .await
                .map(drop)
                .map_err(Into::into)
        } else {
            self.appender
                .append(
                    event,
                    SessionEventLinkage {
                        transactional_prelude: vec![insert],
                        ..SessionEventLinkage::default()
                    },
                )
                .await
                .map(drop)
                .map_err(Into::into)
        }
    }

    // Try the original card or answer before a different request with identical
    // pages and mapping. A delivered answer ends its turn without opening a card.
    async fn recover_question(
        &self,
        request_id: &str,
        recovery: QuestionRecovery,
    ) -> Result<Option<(QuestionId, QuestionAskedState)>, QuestionError> {
        let lookup = recovery.clone();
        let cards = self
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QuestionError>(lookup.read_unsettled(reader)?)
            })
            .await?;
        if let Some(held) = self
            .reattach_question(request_id, &recovery, cards.original)
            .await?
        {
            return Ok(Some(held));
        }
        let (replies, mut rows) = self.read_orphaned_replies(recovery.clone()).await?;
        if let Some(id) = self
            .hand_orphaned_answer(request_id, recovery.run_id, replies.original, &mut rows)
            .await?
        {
            return Ok(Some((id, QuestionAskedState::Open)));
        }
        if let Some(held) = self
            .reattach_question(request_id, &recovery, cards.other)
            .await?
        {
            return Ok(Some(held));
        }
        let sent = self
            .hand_orphaned_answer(request_id, recovery.run_id, replies.other, &mut rows)
            .await?;
        Ok(sent.map(|id| (id, QuestionAskedState::Open)))
    }

    // A reissued question keeps its card and state. A waiting card still takes its
    // turn through the run's question line under the new live delivery.
    async fn reattach_question(
        &self,
        request_id: &str,
        recovery: &QuestionRecovery,
        candidates: Vec<QuestionId>,
    ) -> Result<Option<(QuestionId, QuestionAskedState)>, QuestionError> {
        for question_id in candidates {
            let _question_hold = self.question_lock.acquire(question_id).await;
            if self.held_request(&question_id).is_some() {
                continue;
            }
            let state = match self.read_state(question_id).await? {
                Some(QuestionState::Open) => QuestionAskedState::Open,
                Some(QuestionState::WaitingForRun) => QuestionAskedState::WaitingForRun,
                Some(QuestionState::Answered | QuestionState::Canceled) | None => continue,
            };
            self.hold_request(
                question_id,
                HeldRequest {
                    session_id: recovery.session_id,
                    run_id: recovery.run_id,
                    request_id: request_id.to_owned(),
                    answered_by: HeldRequestAnswerer::Driver,
                    is_recorded: true,
                    kept_answer: None,
                },
            );
            return Ok(Some((question_id, state)));
        }
        Ok(None)
    }

    /// Cancels the open question the provider asked under `withdrawal`'s request, in the write
    /// that moves its run back to `running`, or in a write of its own while it waits for its run:
    /// `interrupted` when the run has an interrupt recorded, else `withdrawn`. A question whose
    /// record is still being written is canceled once it lands. A request no open or waiting
    /// question holds, its question answered or settled by its run's end, or its record's write
    /// failed, is left as it is. Fails as the read or the move fails, the question left as it was.
    pub(crate) async fn withdraw_question(
        &self,
        withdrawal: ProviderQuestionWithdrawal,
    ) -> Result<(), QuestionError> {
        let Some(question_id) =
            self.held_question_of(withdrawal.session_id, &withdrawal.request_id)
        else {
            return Ok(());
        };
        let _question_hold = self.question_lock.acquire(question_id).await;
        let Some(held) = self.held_request(&question_id) else {
            return Ok(());
        };
        self.cancel_withdrawn_question(question_id, held.session_id, held.run_id)
            .await
    }

    /// Cancels `question_id` of `session_id`, which `run_id` holds, as [`Self::withdraw_question`]
    /// says, and lets its request go; the caller holds the question's lock. Fails as the read or
    /// the move fails, the question left as it was.
    pub(super) async fn cancel_withdrawn_question(
        &self,
        question_id: QuestionId,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<(), QuestionError> {
        let (is_interrupted, state) = self
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QuestionError>((
                    has_interrupt(reader, &run_id)?,
                    read_question(reader, &question_id)?.map(|stored| stored.state),
                ))
            })
            .await?;
        let reason = if is_interrupted {
            QuestionCanceledReason::Interrupted
        } else {
            QuestionCanceledReason::Withdrawn
        };
        if state == Some(QuestionState::WaitingForRun) {
            let canceled = self
                .cancel_waiting_question(question_id, session_id, reason)
                .await;
            // One its run's end canceled meanwhile stays as that end settled it.
            if let Err(failure) = canceled {
                match self.read_state(question_id).await {
                    Ok(Some(QuestionState::WaitingForRun)) => return Err(failure),
                    Ok(_settled) => {}
                    // The cancel's failure is the one the caller acts on; the read's is logged.
                    Err(read) => {
                        tracing::warn!(
                            error = &read as &(dyn Error + 'static),
                            "a waiting question's state was not read after its cancel failed"
                        );
                        return Err(failure);
                    }
                }
            }
            self.forget_held_request(&question_id);
            // Its take, waiting for the run, reads it settled and lets the run's line move on.
            self.engine.wake_running_waiters(&run_id);
            return Ok(());
        }
        self.settle_canceled(question_id, session_id, run_id, reason, None, Vec::new())
            .await
            .map(drop)
    }

    // Lets go every held request whose question a run's end settled with no word from its driver,
    // so the map holds only open questions. A request taken after the read, or whose question's
    // record is still being written, is kept.
    async fn forget_settled_requests(&self) -> Result<(), QuestionError> {
        let held: Vec<QuestionId> = lock(&self.held_requests)
            .iter()
            .filter(|(_, held)| held.is_recorded)
            .map(|(question_id, _)| *question_id)
            .collect();
        if held.is_empty() {
            return Ok(());
        }
        let read_ids = held.clone();
        let open = self
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QuestionError>(read_unsettled_among(reader, &read_ids)?)
            })
            .await?;
        lock(&self.held_requests)
            .retain(|question_id, _| !held.contains(question_id) || open.contains(question_id));
        Ok(())
    }

    /// The question `session_id`'s provider asked under `request_id`, while its request is held.
    pub(super) fn held_question_of(
        &self,
        session_id: SessionId,
        request_id: &str,
    ) -> Option<QuestionId> {
        self.held_delivery(session_id, request_id).map(|(id, _)| id)
    }

    fn held_delivery(
        &self,
        session_id: SessionId,
        request_id: &str,
    ) -> Option<(QuestionId, RunId)> {
        lock(&self.held_requests)
            .iter()
            .find(|(_, held)| held.session_id == session_id && held.request_id == request_id)
            .map(|(id, held)| (*id, held.run_id))
    }

    /// Keeps `held`, the request `question_id`'s answer goes back under, until it settles.
    fn hold_request(&self, question_id: QuestionId, held: HeldRequest) {
        lock(&self.held_requests).insert(question_id, held);
        #[cfg(test)]
        self.held_or_recorded.notify_waiters();
    }

    /// The request `question_id`'s answer goes back under, while it is held.
    pub(super) fn held_request(&self, question_id: &QuestionId) -> Option<HeldRequest> {
        lock(&self.held_requests).get(question_id).cloned()
    }

    /// Keeps `kept`, the reply a tool server kept for its next ask, with `question_id`'s held
    /// request until its settle; false when the request is no longer held, as once its run's end
    /// settled the question and another question's take let the request go.
    pub(super) fn keep_answer(&self, question_id: &QuestionId, kept: KeptAnswer) -> bool {
        let mut held_requests = lock(&self.held_requests);
        let Some(held) = held_requests.get_mut(question_id) else {
            return false;
        };
        held.kept_answer = Some(kept);
        true
    }

    /// Lets go the request `question_id` was held under, once the question is settled.
    pub(super) fn forget_held_request(&self, question_id: &QuestionId) {
        lock(&self.held_requests).remove(question_id);
    }

    /// The state `question_id`'s row holds, or `None` when no row holds it.
    pub(super) async fn read_state(
        &self,
        question_id: QuestionId,
    ) -> Result<Option<QuestionState>, QuestionError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QuestionError>(
                    read_question(reader, &question_id)?.map(|stored| stored.state),
                )
            })
            .await
    }
}

impl QuestionPort for QuestionsService {
    fn held_question(&self, session: SessionId, run: RunId, delivery: &str) -> Option<QuestionId> {
        let (question, owner) = self.held_delivery(session, delivery)?;
        (owner == run).then_some(question)
    }

    fn take_tool_server_question(
        &self,
        question: ProviderQuestion,
        answer: Arc<dyn ToolServerQuestionAnswer>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        QuestionsService::take_question(self, question, HeldRequestAnswerer::ToolServerTask(answer))
            .map(|taken| taken.map(drop).map_err(Into::into))
            .boxed()
    }

    fn record_question_in_turn(
        &self,
        question: ProviderQuestion,
        answer: Option<Arc<dyn ToolServerQuestionAnswer>>,
        may_open: bool,
    ) -> BoxFuture<'_, Result<QuestionAskedState, Box<dyn Error + Send + Sync>>> {
        let answered_by = answer.map_or(
            HeldRequestAnswerer::Driver,
            HeldRequestAnswerer::ToolServerTask,
        );
        QuestionsService::record_question_in_turn(self, question, answered_by, may_open)
            .map(|taken| taken.map_err(Into::into))
            .boxed()
    }

    fn open_waiting_question(
        &self,
        session_id: SessionId,
        request_id: String,
    ) -> BoxFuture<'_, Result<WaitingQuestionOpening, Box<dyn Error + Send + Sync>>> {
        async move {
            QuestionsService::open_waiting_question(self, session_id, &request_id)
                .await
                .map_err(Into::into)
        }
        .boxed()
    }

    fn wait_for_running_wake(
        &self,
        run_id: RunId,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            self.engine
                .wait_for_running_wake(run_id)
                .await
                .map_err(Into::into)
        }
        .boxed()
    }

    fn wait_while_question_waits(
        &self,
        session_id: SessionId,
        request_id: String,
        run_id: RunId,
    ) -> BoxFuture<'_, Result<bool, Box<dyn Error + Send + Sync>>> {
        async move {
            QuestionsService::wait_while_question_waits(self, session_id, &request_id, run_id)
                .await
                .map_err(Into::into)
        }
        .boxed()
    }

    fn withdraw_question(
        &self,
        withdrawal: ProviderQuestionWithdrawal,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        QuestionsService::withdraw_question(self, withdrawal)
            .map(|withdrawn| withdrawn.map_err(Into::into))
            .boxed()
    }

    fn settle_kept_answer(
        &self,
        session_id: SessionId,
        request_id: String,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            QuestionsService::settle_kept_answer(self, session_id, &request_id)
                .await
                .map_err(Into::into)
        }
        .boxed()
    }
}

/// Whether `run_id` has an interrupt asked for or carried out, so a question it withdraws was cut
/// by that interrupt. Fails as SQLite does.
pub(crate) fn has_interrupt(reader: &Connection, run_id: &RunId) -> rusqlite::Result<bool> {
    reader
        .prepare_cached(&RUN_INTERRUPTED_SQL)?
        .query_row(named_params! { "@runId": run_id.text().as_str() }, |row| {
            row.get(0)
        })
}

/// The `question.canceled` of `question_id` in `session_id`, for `reason`, naming the device that
/// closed a tool server's form. Fails as the draft does.
pub(super) fn canceled_event(
    session_id: SessionId,
    question_id: QuestionId,
    reason: QuestionCanceledReason,
    device_id: Option<DeviceId>,
) -> Result<SessionEventDraft, SessionEventDraftError> {
    SessionEventDraft::of_session(
        session_id,
        &SessionEvent::QuestionCanceled(QuestionCanceledPayload {
            session_id,
            question_id,
            reason,
            device_id,
        }),
    )
}

#[cfg(test)]
mod tests;
