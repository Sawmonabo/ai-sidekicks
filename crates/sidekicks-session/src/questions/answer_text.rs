//! The answer text delivered on a run's continue and the person's turn it records.
//! A masked value is replaced before counting lines or storing the message.

use sidekicks_contracts::question::QuestionPrompt;
use sidekicks_contracts::question::{QuestionAnswer, QuestionClose};
use sidekicks_contracts::run::queue::{MessageContent, QuestionAnswerPage};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::wire::text::TextError;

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
        .map(answer_text)
        .collect::<Vec<_>>()
        .join("\n")
}

fn answer_text(answer: &QuestionAnswer) -> String {
    match answer {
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
    }
}

/// The safe message and its page boundaries travel together while a tool server holds its reply.
#[derive(Clone)]
pub(super) struct AnswerMessage {
    pub(super) text: MessageContent,
    pub(super) pages: Vec<QuestionAnswerPage>,
}

impl AnswerMessage {
    /// Compose one line group per question. Fails when the message cannot be stored.
    pub(super) fn new(
        pages: &[QuestionPrompt],
        answers: &[QuestionAnswer],
    ) -> Result<Self, TextError> {
        let parts: Vec<_> = answers.iter().map(answer_text).collect();
        let pages = pages
            .iter()
            .zip(&parts)
            .map(|(page, part)| QuestionAnswerPage {
                prompt: page.text.clone(),
                line_breaks: SafeInt::from_usize(part.matches('\n').count()),
            })
            .collect();
        Ok(Self {
            text: MessageContent::new(parts.join("\n"))?,
            pages,
        })
    }
}
