//! The texts a questions card's answer gives, which every driver composes into its provider's own
//! answer shape, and the reason a driver refuses a question the card could not put to the person.

use sidekicks_contracts::question::QuestionAnswer;
use sidekicks_contracts::wire::text::NonEmptyText;

/// Why a question the questions card could not put to the person is refused at its provider, which
/// the agent reads in place of an answer.
pub const QUESTION_UNSHOWN_REASON: &str =
    "The question could not be put to the person, so it was not answered.";

/// Read picks in order followed by any typed answer. A secret or path travels alone.
/// A skipped or absent answer has no text.
pub fn read_question_answer_texts(answer: Option<&QuestionAnswer>) -> Vec<&str> {
    match answer {
        Some(QuestionAnswer::Picked { labels, text }) => labels
            .as_slice()
            .iter()
            .chain(text)
            .map(NonEmptyText::as_str)
            .collect(),
        Some(QuestionAnswer::Typed { text }) => vec![text.as_str()],
        Some(QuestionAnswer::Secret { value }) => vec![value.as_str()],
        Some(QuestionAnswer::Path { path }) => vec![path.as_str()],
        Some(QuestionAnswer::Skipped {}) | None => Vec::new(),
    }
}
