//! Questions: the record of each question an agent, a tool server or a workflow step asks the
//! person, its turn when its run waits on something else, its answer, its cancellation, a tool
//! server's form the person closed unanswered, the queued messages that answer one its agent does
//! not wait for, and the reply kept while no provider request held its question.

use sidekicks_contracts::question::{QuestionId, QuestionResolveState};
use sidekicks_contracts::session::id::SessionId;

pub(crate) mod answer_text;
pub(crate) mod close;
mod list;
pub mod orphaned_answers;
pub mod projection;
pub(crate) mod resolve;
pub(crate) mod restart;
pub(crate) mod run_end;
pub mod schema;
pub mod service;
pub(crate) mod store;
pub(crate) mod waiting_for_run;
pub mod waits;

pub use resolve::check_queued_answer;

/// A failed delivery may have happened before or after admission. The retry can
/// answer only a still-open asynchronous question in this session.
pub fn takes_queued_answer(
    reader: &rusqlite::Connection,
    session: SessionId,
    id: QuestionId,
) -> rusqlite::Result<bool> {
    Ok(store::read_question(reader, &id)?.is_some_and(|question| {
        question.session_id == session
            && !question.is_agent_waiting
            && question.state == schema::QuestionState::Open
    }))
}

/// A settled question's state as the store writes it: answered, or ended unanswered: closed by the
/// person, or canceled with the turn or the wait that held it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuestionSettledState {
    /// Answered.
    Answered,
    /// Ended unanswered: closed by the person, or canceled with the turn or the wait that held it.
    Canceled,
}

impl From<QuestionSettledState> for QuestionResolveState {
    fn from(state: QuestionSettledState) -> Self {
        match state {
            QuestionSettledState::Answered => Self::Answered,
            QuestionSettledState::Canceled => Self::Canceled,
        }
    }
}
