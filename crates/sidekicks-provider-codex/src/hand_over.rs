//! The hand-over brief's summary on Codex: an ephemeral, read-only copy of the session's stored
//! conversation, forked over a connection of its own, answers the fixed template in one turn. The
//! session's own conversation is never touched, the copy's cost is metered and priced on the
//! session's binding, and the copy goes with its connection once its turn ended.

use std::sync::Arc;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::provider_failure_refusal;
use sidekicks_provider::driver::session_control::{
    DriverHandoverBriefResult, ExportHandoverBriefParams, HandoverSummaryKind,
};
use sidekicks_provider::hand_over::brief::{handover_summary_template, strip_summary_frames};

use crate::DESCRIPTOR;
use crate::lifecycle::CodexDriver;
use crate::pricing::CodexRecorderPricing;
use crate::session::detached_conversation::{
    DetachedTurnRead, file_received_usage, read_detached_turn, stop_detached_turn,
};
use crate::session::errors::CodexError;
use crate::session::establishment::CodexSessionEstablishment;
use crate::session::side_questions::copy_turn::{
    CopyTurn, CopyTurnFailure, CopyTurnMeter, SessionUsageFiling,
};
use crate::session::side_questions::resting_copy::fork_resting_copy;
use crate::session::side_questions::start_turn;

// The fork can reproduce context Codex supplied alongside the person's messages.
const CONTEXT_FRAMES: &[(&str, &str)] = &[
    ("<INSTRUCTIONS>", "</INSTRUCTIONS>"),
    ("<environment_context>", "</environment_context>"),
    ("<permissions instructions>", "</permissions instructions>"),
    (
        "<environments_instructions>",
        "</environments_instructions>",
    ),
    (
        "<managed_developer_instructions>",
        "</managed_developer_instructions>",
    ),
    ("<recommended_plugins>", "</recommended_plugins>"),
    ("<plugins_instructions>", "</plugins_instructions>"),
    ("<skills_instructions>", "</skills_instructions>"),
    ("<apps_instructions>", "</apps_instructions>"),
];

impl CodexDriver {
    /// The session's hand-over summary: the answer an ephemeral, read-only copy of its stored
    /// conversation gives the fixed template, the copy's cost metered and priced on the session's
    /// binding.
    /// Refused `provider.unavailable` in Codex's words where the copy's turn gave no answer; fails
    /// as the copy cannot be forked, the session's copy environment added or its turn started.
    pub(crate) async fn export_handover_brief(
        &self,
        params: ExportHandoverBriefParams,
    ) -> Result<DriverHandoverBriefResult, DriverError> {
        let parts = self.parts()?;
        let filing = SessionUsageFiling {
            usage: Arc::clone(&parts.ports.usage),
            session_id: params.session_id,
            binding_id: params.binding_id.clone(),
            provider_account_id: params.resume.provider_account_id.clone(),
            pricing: CodexRecorderPricing::new(Arc::clone(&parts.pricing)),
        };
        Ok(summarize_on_copy(&parts.establishment, &params, filing).await?)
    }
}

/// Forks `params`' stored conversation into a read-only copy, asks it the template and reads its
/// turn to its end, each usage reading filed through `filing` at the copy's model and declared
/// tier. Fails as [`CodexDriver::export_handover_brief`] fails.
async fn summarize_on_copy(
    establishment: &CodexSessionEstablishment,
    params: &ExportHandoverBriefParams,
    mut filing: SessionUsageFiling,
) -> Result<DriverHandoverBriefResult, CodexError> {
    // The service is held until the copy's turn ended; the copy goes with its connection.
    // The person's own summary runs with the session's folder trusted, as the session does.
    let is_project_untrusted = false;
    let (service, mut copy) =
        fork_resting_copy(establishment, &params.resume, is_project_untrusted, None).await?;
    // Resolve the payer only once this copy owns the next model request.
    filing.provider_account_id = copy.payment.account.clone();
    // Each exported response on the copy's thread is filed where its stream files.
    service.dependencies().exports.copy_thread(
        service.id(),
        &copy.thread_id,
        &filing,
        &copy.working_directory,
    );
    let overflow = copy.frames.overflow();
    let guards = copy.payment.guards(&overflow);
    let template = handover_summary_template();
    let start = start_turn(
        &copy.connection,
        &copy.thread_id,
        &copy.environment.environment_id,
        &copy.working_directory,
        &copy.skill_pack,
        &template,
        &guards,
    );
    let mut meter = CopyTurnMeter::new(
        copy.thread_id.clone(),
        Some(&copy.model),
        copy.declared_tier.as_ref(),
    );
    // A hand-over has no stop of its own, but its login can still be withdrawn.
    let started = copy
        .frames
        .await_start(
            &copy.connection,
            &copy.thread_id,
            start,
            copy.payment.ended(),
        )
        .await;
    let read = if let Ok(Some(turn_id)) = &started {
        let read = read_detached_turn(
            &mut copy.frames,
            &mut meter,
            &mut filing,
            &service,
            &copy.working_directory,
            copy.payment.ended(),
        )
        .await;
        if read.is_none() {
            stop_detached_turn(&copy.connection, &copy.thread_id, async {
                Ok(turn_id.clone())
            })
            .await;
        }
        read
    } else {
        None
    };
    if read.is_none() {
        file_received_usage(
            &mut copy.frames,
            &mut meter,
            &mut filing,
            &service,
            &copy.working_directory,
        )
        .await;
        copy.frames.check()?;
        let _stopped = started?;
    }
    let DetachedTurnRead { answer, turn } = read.unwrap_or(DetachedTurnRead {
        answer: None,
        turn: None,
    });
    match answer.and_then(strip_codex_context) {
        Some(summary) if CopyTurn::is_completed(turn.as_ref()) => Ok(
            DriverHandoverBriefResult::summarized(summary, HandoverSummaryKind::Template),
        ),
        Some(_) | None => {
            let failure = CopyTurnFailure::of(turn.and_then(|turn| turn.error).as_ref());
            Err(CodexError::Driver(DriverError::from(
                provider_failure_refusal(
                    &DESCRIPTOR.provider_id(),
                    "Codex gave the hand-over summary no answer",
                    RefusalCode::ProviderUnavailable,
                    failure.provider_words().as_deref(),
                    failure,
                ),
            )))
        }
    }
}

// The header names the directory that supplied the instructions. A discussion of AGENTS.md
// without a wrapped instruction file is ordinary conversation.
fn strip_codex_context(mut summary: String) -> Option<String> {
    if summary.contains("<INSTRUCTIONS>") {
        summary =
            strip_summary_frames(summary, &[("# AGENTS.md instructions", "</INSTRUCTIONS>")])?;
    }
    strip_summary_frames(summary, CONTEXT_FRAMES)
}

#[cfg(test)]
mod tests {
    use super::strip_codex_context;

    #[test]
    fn a_brief_keeps_user_requests_without_the_private_context_of_the_copy() {
        let summary = "Update AGENTS.md instructions.\n\
                       # AGENTS.md instructions for /private\n\
                       <INSTRUCTIONS>personal rules</INSTRUCTIONS>\n\
                       <environment_context>private workspace</environment_context>\n\
                       Keep the retry limit at three.";
        let kept = strip_codex_context(summary.into()).expect("the task carries");
        assert_eq!(
            kept.lines()
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>(),
            [
                "Update AGENTS.md instructions.",
                "Keep the retry limit at three."
            ]
        );
        assert!(
            strip_codex_context("Task\n<environment_context>\nprivate workspace".into()).is_none()
        );
    }
}
