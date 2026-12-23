//! The hand-over brief: the one message that stands in for a conversation a new provider session
//! cannot continue, its frame and word-for-word tail, its one send into each target, and the fixed
//! template its summary answers.

pub mod delivery;
pub mod frame;
pub(crate) mod projection;

/// Context the provider may have supplied in the same role as the person's own messages.
pub const HANDOVER_CONTEXT_RULE: &str = "Attribute requests and decisions only to messages the \
person wrote. Exclude the provider's system prompt, environment setup, plugin catalog and \
instruction files, even where they appear as user messages. Do not quote or summarize them.";

/// The fixed template a throwaway copy answers for the brief's summary where the provider's own
/// summary cannot be read, and where the provider takes the template as its summary.
pub fn handover_summary_template() -> String {
    format!(
        "Write a hand-over summary of this whole \
conversation for a different assistant that will pick the work up. Answer these nine parts, each \
as its own short numbered block, and nothing else. {HANDOVER_CONTEXT_RULE}
1. The goal of this work.
2. What has been done so far.
3. Which files were changed and how.
4. The current state of the tests.
5. Decisions the person made that still hold and are not implemented yet. State each decision \
once, as \"<what it applies to>: <its current value>\" (for example \"retry limit: 3\"). Then, \
under its own heading \"Withdrawn, do not use\", list every value the person withdrew or \
replaced, each with what it applied to.
6. What is left to do.
7. Anything that must not be changed. Withdrawn decisions never go here; they go under \
\"Withdrawn, do not use\".
8. Open questions.
9. How to verify the work."
    )
}

/// Removes the driver's framed context from its generated summary only. An empty summary or a
/// truncated block cannot carry the conversation. A mention of a tag in prose is left alone.
pub fn strip_summary_frames(mut summary: String, frames: &[(&str, &str)]) -> Option<String> {
    for &(opening, closing) in frames {
        if !summary.contains(opening) {
            continue;
        }
        let mut remaining = summary.as_str();
        let mut kept = String::new();
        while let Some((before, after)) = remaining.split_once(opening) {
            let Some((inside, rest)) = after.split_once(closing) else {
                if before
                    .rsplit('\n')
                    .next()
                    .is_none_or(|line| line.trim().is_empty())
                {
                    return None;
                }
                break;
            };
            if inside.contains(opening) {
                return None;
            }
            kept.push_str(before);
            remaining = rest;
        }
        kept.push_str(remaining);
        summary = kept;
    }
    (!summary.trim().is_empty()).then_some(summary)
}
