//! The person's turn a held question's answer writes: one line per question, in the record's order,
//! each the answer's own words. The question's text is not repeated, since the transcript draws it
//! from the turn's `answersQuestionId`, and a secret reads only as answered. A tool server's form
//! closed unanswered writes no turn; a run's continue reads it as one line.

use sidekicks_contracts::question::{QuestionAnswer, QuestionClose};
use sidekicks_contracts::wire::text::NonEmptyText;

/// The line a secret answer writes, its value never stored.
const SECRET_ANSWER_LINE: &str = "Answered (secret)";

/// The line a skipped question writes.
const SKIPPED_ANSWER_LINE: &str = "Skipped";

/// The line a run's continue reads for a tool server's form the person declined.
const DECLINED_REPLY_LINE: &str = "Declined";

/// The line a run's continue reads for a tool server's form the person canceled.
const CANCELED_REPLY_LINE: &str = "Canceled";

/// The one line a run's continue reads for a tool server's form `close` ended: `Declined` or
/// `Canceled`.
pub(crate) fn compose_close_text(close: QuestionClose) -> String {
    match close {
        QuestionClose::Declined => DECLINED_REPLY_LINE,
        QuestionClose::Canceled => CANCELED_REPLY_LINE,
    }
    .to_owned()
}

/// The person's turn for `answers`: the picked labels joined with `", "`, the typed text, the
/// picked folder's path, `Skipped` or `Answered (secret)`, one line each.
pub(crate) fn compose_answer_text(answers: &[QuestionAnswer]) -> String {
    answers
        .iter()
        .map(|answer| match answer {
            QuestionAnswer::Picked { labels } => labels
                .as_slice()
                .iter()
                .map(NonEmptyText::as_str)
                .collect::<Vec<_>>()
                .join(", "),
            QuestionAnswer::Typed { text } => text.as_str().to_owned(),
            QuestionAnswer::Path { path } => path.as_str().to_owned(),
            QuestionAnswer::Secret { .. } => SECRET_ANSWER_LINE.to_owned(),
            QuestionAnswer::Skipped {} => SKIPPED_ANSWER_LINE.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}
