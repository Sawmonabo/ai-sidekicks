//! The two suffixes left by a record comparison, and their order in the session's log.

use std::collections::HashSet;

use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::control::{
    AgentRunRecoveryStepsAddedPayload, AgentRunRecoveryStepsUnseenPayload, RunRecoveryQuestion,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::event_cursor::{START_OF_LOG_POSITION, encode_event_cursor};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::record_reading::{
    ConversationAnchor, ProviderStep, ReadRecordParams, RecordReading, ReorderItemId, StepEffect,
};
use sidekicks_session::run::conversation_anchors::RecoveryPrefix;
use sidekicks_session::run::state_change::RunWriteCompanions;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventDraftError};

/// Preserve the local suffix, marking only the steps not in the chosen context.
pub(super) fn unseen_ranges(
    anchors: &[ConversationAnchor],
    imported: &RecoveryPrefix,
) -> Vec<(RunId, i64)> {
    let mut unseen_runs = HashSet::new();
    anchors
        .iter()
        .filter(|anchor| !imported.marked(anchor.run_id, anchor.sequence))
        .filter(|anchor| unseen_runs.insert(anchor.run_id))
        .map(|anchor| (anchor.run_id, anchor.sequence))
        .collect()
}

/// Only the prefix that could not change anything can be added without an answer.
pub(super) struct Outcome {
    /// Live summary blocks already compared. Suppress their held echoes without
    /// counting empty steps or making the fragments anchors of execution.
    pub(super) covered: HashSet<ReorderItemId>,
    pub(super) question: Option<RunRecoveryQuestion>,
    pub(super) surplus: Vec<ProviderStep>,
    pub(super) missing_turns: Option<SafeInt<1>>,
    pub(super) unseen: Vec<(RunId, i64)>,
    pub(super) read_only: Vec<ProviderStep>,
}

impl Outcome {
    /// Compares within turns, but cuts only at the opening of a turn.
    pub(super) fn compare(
        anchors: &[ConversationAnchor],
        reading: RecordReading,
        imported: &RecoveryPrefix,
        covered: HashSet<ReorderItemId>,
    ) -> Self {
        let through = reading
            .agreed_anchor
            .as_ref()
            .and_then(|agreed| anchors.iter().position(|anchor| anchor == agreed))
            .map_or(0, |index| index + 1);
        let mut read_only = reading.provider_steps;
        // Every imported step needs at least one row to identify it after a restart.
        let automatic =
            |step: &ProviderStep| step.effect == StepEffect::ReadOnly && !step.rows.is_empty();
        let prefix = read_only.iter().take_while(|step| automatic(step)).count();
        let surplus = read_only.split_off(prefix);
        let missing_turns = SafeInt::<1>::new(reading.missing_turn_openings.len() as u64);
        // Keep follows native order. For Undo, use the earliest affected local
        // message. Its own call can return after a later provider-only prompt,
        // so a cut before that message wins a tie with a cut after its turn.
        let earliest = surplus
            .iter()
            .filter(|step| !automatic(step))
            .map(|step| step.boundary)
            .min_by_key(|point| (point.opening.or(point.previous), point.opening.is_none()));
        let question = if let Some(boundary) = earliest {
            let cut_before_cursor = boundary
                .opening
                .map(|sequence| encode_event_cursor(sequence).expect("a stored sequence"));
            let anchor_cursor =
                encode_event_cursor(boundary.previous.unwrap_or(START_OF_LOG_POSITION))
                    .expect("a stored sequence or the start of the log");
            Some(RunRecoveryQuestion::ProviderAhead {
                anchor_cursor,
                cut_before_cursor,
            })
        } else {
            missing_turns.map(|missing_turns| RunRecoveryQuestion::DaemonAhead { missing_turns })
        };
        let unseen = unseen_ranges(&anchors[through..], imported);
        Self {
            covered,
            question,
            surplus,
            missing_turns,
            unseen,
            read_only,
        }
    }
}

/// Each affected run needs its own marker. The range ends before the new transcript rows.
pub(super) fn append_unseen(
    session_id: sidekicks_contracts::session::id::SessionId,
    provider: &ProviderId,
    unseen: &[(RunId, i64)],
    write: &mut RunWriteCompanions,
) -> Result<(), SessionEventDraftError> {
    for &(run_id, from) in unseen {
        write.preceding_events.push(SessionEventDraft::of_session(
            session_id,
            &SessionEvent::AgentRunRecoveryStepsUnseen(AgentRunRecoveryStepsUnseenPayload {
                session_id,
                run_id,
                provider: provider.clone(),
                from_sequence: u64::try_from(from)
                    .ok()
                    .and_then(SafeInt::new)
                    .expect("the anchor names a stored event sequence"),
            }),
        )?);
    }
    Ok(())
}

impl Outcome {
    /// Only resolve the daemon's suffix after the provider's when both need a decision.
    pub(super) fn append_rows(
        &mut self,
        params: &ReadRecordParams,
        provider: &ProviderId,
        write: &mut RunWriteCompanions,
    ) -> Result<(), SessionEventDraftError> {
        let session_id = params.session_id;
        let run_id = params.run_id;
        // A marker ends at its own sequence. Emit it before importing any rows so
        // Keep cannot later mark the already imported prefix outside the context.
        if self.surplus.is_empty() || !self.read_only.is_empty() {
            append_unseen(session_id, provider, &self.unseen, write)?;
        }
        if let Some(count) = SafeInt::<1>::new(self.read_only.len() as u64) {
            write
                .preceding_events
                .extend(self.read_only.drain(..).flat_map(|step| step.rows));
            write.preceding_events.push(SessionEventDraft::of_session(
                session_id,
                &SessionEvent::AgentRunRecoveryStepsAdded(AgentRunRecoveryStepsAddedPayload {
                    session_id,
                    run_id,
                    provider: provider.clone(),
                    count,
                    terminal: None,
                }),
            )?);
        }
        Ok(())
    }
}
