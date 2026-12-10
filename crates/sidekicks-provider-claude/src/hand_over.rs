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
use sidekicks_provider::hand_over::brief::HANDOVER_SUMMARY_TEMPLATE;

use crate::DESCRIPTOR;
use crate::compaction::CLAUDE_COMPACTION_COMMAND_NAME;
use crate::compaction::summary::strip_claude_framing;
use crate::lifecycle::ClaudeDriver;

/// The instruction the copy's `/compact` carries, asking Claude Code's own compaction to add the
/// decision list, which the copy's summary may quote back.
const CLAUDE_HANDOVER_COMPACT_INSTRUCTION: &str = "list every decision the person made that \
     still holds, each once, with what it applies to and its current value; list withdrawn \
     values under 'Withdrawn, do not use'";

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
                format!("/{CLAUDE_COMPACTION_COMMAND_NAME} {CLAUDE_HANDOVER_COMPACT_INSTRUCTION}"),
                &params.binding_id,
            )
            .await?;
        if let Some(summary) = compacted
            .compaction_summary
            .as_deref()
            .map(strip_handover_summary)
            .filter(|summary| !summary.is_empty())
        {
            return Ok(DriverHandoverBriefResult::summarized(
                summary,
                HandoverSummaryKind::ProviderSummary,
            ));
        }
        let answered = parts
            .session_controls
            .run_copy_turn(
                &copy,
                HANDOVER_SUMMARY_TEMPLATE.to_owned(),
                &params.binding_id,
            )
            .await?;
        if answered.refusal.is_some() || answered.text.trim().is_empty() {
            return Err(DriverError::from(provider_failure_refusal(
                &DESCRIPTOR.provider_id(),
                "Claude Code gave the hand-over summary no answer",
                RefusalCode::ProviderUnavailable,
                None,
                TemplateUnanswered,
            )));
        }
        Ok(DriverHandoverBriefResult::summarized(
            answered.text,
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
    let Some(start) = line.rfind(CLAUDE_HANDOVER_COMPACT_INSTRUCTION) else {
        return line.to_owned();
    };
    let rest = &line[start + CLAUDE_HANDOVER_COMPACT_INSTRUCTION.len()..];
    if !rest.trim_matches(QUOTE_CLOSERS).is_empty() {
        return line.to_owned();
    }
    let head = line[..start].trim_end();
    let head = head
        .strip_suffix(CLAUDE_COMPACTION_COMMAND_NAME)
        .and_then(|before| before.strip_suffix('/'))
        .unwrap_or(head)
        .trim_end();
    format!("{head}{rest}")
}
