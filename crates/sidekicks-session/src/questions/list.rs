//! The open records use the question table for current state and the log for the pages
//! and last receipt. A single read keeps those facts together even during an answer.

use std::sync::LazyLock;

use rusqlite::{Connection, Row};
use sidekicks_contracts::question::{
    QuestionAskedPayload, QuestionAskedState, QuestionListResponse, QuestionReceipt,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::{closed_word, text_column};

use super::schema::QuestionState;
use super::service::{QuestionError, QuestionsService};

// A request can predate the transcript window. Only still-open records need their
// original pages. A settlement stays visible until a new card or message displaces it.
static LIST_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
    "WITH current AS (
        SELECT question.rowid AS position,question.state,asked.payload
        FROM questions question
        JOIN session_events asked ON asked.session_id = question.session_id
            AND asked.type = 'question.asked'
            AND json_extract(asked.payload,'$.questionId') = question.id
        WHERE question.session_id = ?1 AND question.state IN ('{open}', '{waiting}')
          AND NOT EXISTS (SELECT 1 FROM question_answer_items WHERE question_id = question.id)
    ), latest AS (
        SELECT type,occurred_at,payload
        FROM session_events WHERE session_id = ?1
        AND (type IN ('question.asked','question.wait.settled','user.message.sent','approval.requested')
            OR (type = 'workflow.gate.resolved' AND json_extract(payload,'$.nodeId') IS NULL))
        ORDER BY sequence DESC LIMIT 1
    )
    SELECT current.payload,current.state,latest.type,latest.occurred_at,
        json_extract(latest.payload,'$.outcome'), json_extract(latest.payload,'$.workflowRunId')
    FROM sessions LEFT JOIN current ON TRUE LEFT JOIN latest ON TRUE
    WHERE sessions.id = ?1 ORDER BY current.position",
    open=<&'static str>::from(QuestionState::Open),
    waiting=<&'static str>::from(QuestionState::WaitingForRun)
)
});

impl QuestionsService {
    /// Reads the cards that remain open in the session. Fails on a missing session or a
    /// database read error.
    pub async fn list(&self, session_id: SessionId) -> Result<QuestionListResponse, QuestionError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                read(connection, session_id)
            })
            .await
    }
}

fn read(reader: &Connection, session_id: SessionId) -> Result<QuestionListResponse, QuestionError> {
    let mut statement = reader.prepare_cached(&LIST_SQL)?;
    let mut rows = statement.query([session_id.text().as_str()])?;
    let Some(first) = rows.next()? else {
        return Err(session_not_found(&session_id).into());
    };
    let receipt = match first.get::<_, Option<String>>(2)?.as_deref() {
        Some("question.wait.settled") => Some(QuestionReceipt::Wait {
            outcome: text_column(first, 4, closed_word)?,
            at: text_column(first, 3, WireInstant::try_from)?,
        }),
        Some("workflow.gate.resolved") => Some(QuestionReceipt::Chain {
            workflow_run_id: text_column(first, 5, |value| WorkflowRunId::new(&value))?,
        }),
        _ => None,
    };
    let mut questions = Vec::new();
    if first.get_ref(0)? != rusqlite::types::ValueRef::Null {
        questions.push(open_question(first)?);
        while let Some(row) = rows.next()? {
            questions.push(open_question(row)?);
        }
    }
    Ok(QuestionListResponse { questions, receipt })
}

fn open_question(row: &Row<'_>) -> rusqlite::Result<QuestionAskedPayload> {
    let mut asked = text_column(row, 0, |value| serde_json::from_str(&value))?;
    if let QuestionAskedPayload::Run(record) = &mut asked {
        record.state = text_column(row, 1, closed_word::<QuestionAskedState>)?;
    }
    Ok(asked)
}
