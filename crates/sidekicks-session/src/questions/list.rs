//! The open records use the question table for current state and the log for the pages
//! and last receipt. A single read keeps those facts together even during an answer.

use std::sync::LazyLock;

use rusqlite::{Connection, Row};
use sidekicks_contracts::question::{
    AnswerCard, CardAnswer, QuestionAskedPayload, QuestionAskedState, QuestionListRequest,
    QuestionListResponse, QuestionReceipt,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};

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
        json_extract(latest.payload,'$.outcome'), json_extract(latest.payload,'$.workflowRunId'),
        json_extract(latest.payload,'$.waitId')
    FROM sessions LEFT JOIN current ON TRUE LEFT JOIN latest ON TRUE
    WHERE sessions.id = ?1 ORDER BY current.position",
    open=<&'static str>::from(QuestionState::Open),
    waiting=<&'static str>::from(QuestionState::WaitingForRun)
)
});

// Only a lost window needs this read. A returned plan can be answered again under the same
// id, so select its latest terminal event before dropping withdrawals without a device.
const DISPLAYED_ANSWERS: &str = "WITH replies AS (
    SELECT sequence,
        CASE type
            WHEN 'approval.approved' THEN 'approval'
            WHEN 'approval.rejected' THEN 'approval'
            WHEN 'user.message.sent' THEN 'question'
            WHEN 'question.canceled' THEN 'question'
            WHEN 'question.wait.settled' THEN 'wait'
            ELSE 'plan'
        END AS kind,
        coalesce(json_extract(payload, '$.approvalRequestId'),
                 json_extract(payload, '$.answersQuestionId'),
                 json_extract(payload, '$.questionId'),
                 json_extract(payload, '$.waitId'),
                 json_extract(payload, '$.planId')) AS card_id,
        json_extract(payload, '$.deviceId') AS device_id,
        json_extract(payload, '$.clientResolutionId') AS press
    FROM session_events WHERE session_id = ?1 AND type IN (
        'approval.approved','approval.rejected','user.message.sent','question.canceled',
        'question.wait.settled','plan.accepted','plan.kept','plan.handedOff','plan.hold.ended')
), latest AS (
    SELECT kind,card_id,device_id,press,max(sequence) AS position
    FROM replies WHERE (kind,card_id) IN (
        SELECT json_extract(value,'$.kind'),json_extract(value,'$.id') FROM json_each(?2))
    GROUP BY kind,card_id
) SELECT kind,card_id,device_id,press FROM latest WHERE device_id IS NOT NULL ORDER BY position";

impl QuestionsService {
    /// Reads the cards that remain open in the session. Fails on a missing session or a
    /// database read error.
    pub async fn list(
        &self,
        request: QuestionListRequest,
    ) -> Result<QuestionListResponse, QuestionError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                read(connection, request)
            })
            .await
    }
}

fn read(
    reader: &Connection,
    request: QuestionListRequest,
) -> Result<QuestionListResponse, QuestionError> {
    let session_id = request.session_id;
    let mut statement = reader.prepare_cached(&LIST_SQL)?;
    let mut rows = statement.query([session_id.text().as_str()])?;
    let Some(first) = rows.next()? else {
        return Err(session_not_found(&session_id).into());
    };
    let receipt = match first.get::<_, Option<String>>(2)?.as_deref() {
        Some("question.wait.settled") => Some(QuestionReceipt::Wait {
            wait_id: text_column(first, 6, closed_word)?,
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
    let answers = match request.displayed {
        None => Vec::new(),
        Some(cards) => reader
            .prepare_cached(DISPLAYED_ANSWERS)?
            .query_map(
                [
                    session_id.text().as_str(),
                    &serde_json::to_string(&cards).expect("card ids are JSON"),
                ],
                |row| {
                    Ok(CardAnswer {
                        card: AnswerCard {
                            kind: text_column(row, 0, closed_word)?,
                            id: text_column(row, 1, closed_word)?,
                        },
                        device_id: text_column(row, 2, closed_word)?,
                        client_resolution_id: optional_text_column(row, 3, closed_word)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<_>>()?,
    };
    Ok(QuestionListResponse {
        questions,
        receipt,
        answers,
    })
}

fn open_question(row: &Row<'_>) -> rusqlite::Result<QuestionAskedPayload> {
    let mut asked = text_column(row, 0, |value| serde_json::from_str(&value))?;
    if let QuestionAskedPayload::Run(record) = &mut asked {
        record.state = text_column(row, 1, closed_word::<QuestionAskedState>)?;
    }
    Ok(asked)
}
