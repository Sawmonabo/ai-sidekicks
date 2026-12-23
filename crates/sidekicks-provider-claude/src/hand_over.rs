//! The hand-over brief's summary on Claude Code: a one-turn process on a copy of the session's
//! conversation that keeps nothing runs Claude Code's own `/compact` with the decision list's
//! instruction, and the summary it writes travels with Claude Code's own framing taken out. Where
//! no summary can be read, a second copy answers the fixed template instead. The session's own
//! conversation is never touched, and each copy's own spend is recorded on the session's binding.

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::provider_failure_refusal;
use sidekicks_provider::driver::session_control::{
    DriverHandoverBriefResult, ExportHandoverBriefParams, HandoverSummaryKind,
};
use sidekicks_provider::hand_over::brief::{
    HANDOVER_CONTEXT_RULE, handover_summary_template, strip_summary_frames,
};

use crate::DESCRIPTOR;
use crate::compaction::CLAUDE_COMPACTION_COMMAND_NAME;
use crate::compaction::summary::{
    CLAUDE_REMINDER_CLOSING, CLAUDE_REMINDER_OPENING, strip_claude_framing,
};
use crate::lifecycle::ClaudeDriver;

/// The instruction the copy's `/compact` carries, asking Claude Code's own compaction to add the
/// decision list, which the copy's summary may quote back.
const CLAUDE_HANDOVER_COMPACT_INSTRUCTION: &str = "list every decision the person made that \
     still holds, each once, with what it applies to and its current value; list withdrawn \
     values under 'Withdrawn, do not use'.";

/// The suffix Claude Code can add to its quote of the person's last message.
const COMPACTION_SUFFIX: &str = "CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.";

/// The context Claude Code supplies to its copy between user messages.
const CONTEXT_FRAMES: &[(&str, &str)] = &[(CLAUDE_REMINDER_OPENING, CLAUDE_REMINDER_CLOSING)];

/// What closes a quote around the person's last message.
const QUOTE_CLOSERS: &[char] = &['"', '\'', '`', '\u{201D}', '\u{2019}', ' ', '\t'];

/// The copy refused the template or answered it with nothing.
#[derive(Debug, thiserror::Error)]
#[error("The copy answered the hand-over template with nothing.")]
struct TemplateUnanswered;

impl ClaudeDriver {
    /// The session's hand-over summary: Claude Code's own `/compact` summary on a copy of its
    /// conversation, its framing taken out, or where none can be read a second copy's answer to
    /// the fixed template; each copy's own spend recorded on the session's binding. Refused
    /// `provider.unavailable` where the template got no answer; fails as a copy cannot be composed
    /// or its turn fails.
    pub(crate) async fn export_handover_brief(
        &self,
        params: ExportHandoverBriefParams,
    ) -> Result<DriverHandoverBriefResult, DriverError> {
        let parts = self.parts()?;
        let copy = self
            .compose_copy(parts, params.session_id, Some(params.resume))?
            .await
            .map_err(DriverError::Internal)?;
        // Holds the session awake until the summary is taken.
        let _hold = parts
            .establishment
            .task_services
            .idle_sleep
            .hold_side_question(params.session_id);
        let compacted = parts
            .session_controls
            .run_copy_turn(
                &copy,
                format!(
                    "/{CLAUDE_COMPACTION_COMMAND_NAME} {CLAUDE_HANDOVER_COMPACT_INSTRUCTION} \
                     {HANDOVER_CONTEXT_RULE}"
                ),
                &params.binding_id,
            )
            .await?;
        if let Some(summary) = compacted
            .compaction_summary
            .as_deref()
            .map(strip_handover_summary)
            .and_then(|text| strip_summary_frames(text, CONTEXT_FRAMES))
        {
            return Ok(DriverHandoverBriefResult::summarized(
                summary,
                HandoverSummaryKind::ProviderSummary,
            ));
        }
        let answered = parts
            .session_controls
            .run_copy_turn(&copy, handover_summary_template(), &params.binding_id)
            .await?;
        let Some(summary) = strip_summary_frames(answered.text, CONTEXT_FRAMES)
            .filter(|_| answered.refusal.is_none())
        else {
            return Err(DriverError::from(provider_failure_refusal(
                &DESCRIPTOR.provider_id(),
                "Claude Code gave the hand-over summary no answer",
                RefusalCode::ProviderUnavailable,
                None,
                TemplateUnanswered,
            )));
        };
        Ok(DriverHandoverBriefResult::summarized(
            summary,
            HandoverSummaryKind::Template,
        ))
    }
}

// `summary` with Claude Code's own framing taken out, then the compaction's instruction where a
// quoted line ends with it; trimmed, so a summary of nothing else reads empty.
fn strip_handover_summary(summary: &str) -> String {
    strip_claude_framing(summary)
        .lines()
        .map(without_compaction_instruction)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

// `line` without the compaction's instruction where the line, a closing quote aside, ends with
// it, the command before it taken too.
fn without_compaction_instruction(line: &str) -> String {
    let mut head = line;
    let mut tail = None;
    for instruction in [
        COMPACTION_SUFFIX,
        HANDOVER_CONTEXT_RULE,
        CLAUDE_HANDOVER_COMPACT_INSTRUCTION,
    ] {
        if let Some((before, after)) = head.rsplit_once(instruction)
            && after.trim_matches(QUOTE_CLOSERS).is_empty()
        {
            tail.get_or_insert(after);
            head = before.trim_end();
            if instruction == CLAUDE_HANDOVER_COMPACT_INSTRUCTION
                && let Some(request) = head
                    .strip_suffix(CLAUDE_COMPACTION_COMMAND_NAME)
                    .and_then(|prefix| prefix.strip_suffix('/'))
            {
                head = request.trim_end();
            }
        }
    }
    let Some(tail) = tail else {
        return line.to_owned();
    };
    format!("{head}{tail}")
}

#[cfg(test)]
mod tests {
    use sidekicks_provider::hand_over::brief::HANDOVER_CONTEXT_RULE;

    use super::{CLAUDE_HANDOVER_COMPACT_INSTRUCTION, COMPACTION_SUFFIX, strip_handover_summary};

    #[test]
    fn a_compaction_keeps_the_quoted_request_without_its_generated_suffix() {
        let summary = format!(
            "The person said “Acknowledge only. {COMPACTION_SUFFIX}”\n\
             The phrase {COMPACTION_SUFFIX} occurs in the parser.\n\
             “Keep the limit. /compact {CLAUDE_HANDOVER_COMPACT_INSTRUCTION} \
             {HANDOVER_CONTEXT_RULE}”"
        );
        assert_eq!(
            strip_handover_summary(&summary),
            format!(
                "The person said “Acknowledge only.”\n\
                 The phrase {COMPACTION_SUFFIX} occurs in the parser.\n\
                 “Keep the limit.”"
            )
        );
    }
}
