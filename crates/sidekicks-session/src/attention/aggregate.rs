//! The session-level item chosen from the run-level items under it.

use std::borrow::Borrow;

use jiff::Timestamp;
use sidekicks_contracts::attention::{AttentionId, AttentionSeverity};

/// The members of a run-level item the session-level choice reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AttentionContributor {
    /// The item's id.
    pub(crate) id: AttentionId,
    /// Whether it blocks on the person.
    pub(crate) severity: AttentionSeverity,
    /// When it was raised.
    pub(crate) created_at: Timestamp,
}

/// The session-level item's representative and severity, `None` when no run item exists. The
/// severity is actionable while any contributor is; the representative, whose trigger, source
/// event and time the session item carries, is the one of highest severity, then earliest
/// `created_at`, then smallest id, a total order so two readers never name different ones.
pub(crate) fn derive_session_aggregate<Contributor: Borrow<AttentionContributor>>(
    contributors: &[Contributor],
) -> Option<(&Contributor, AttentionSeverity)> {
    let is_actionable =
        |item: &AttentionContributor| item.severity == AttentionSeverity::Actionable;
    let representative = contributors.iter().min_by(|left, right| {
        let left: &AttentionContributor = (*left).borrow();
        let right: &AttentionContributor = (*right).borrow();
        is_actionable(right)
            .cmp(&is_actionable(left))
            .then_with(|| left.created_at.cmp(&right.created_at))
            // Ids are daemon-minted ASCII, so their text order is JavaScript's.
            .then_with(|| left.id.cmp(&right.id))
    })?;
    // Actionable sorts first, so the representative is actionable whenever any contributor is.
    let chosen: &AttentionContributor = representative.borrow();
    Some((representative, chosen.severity))
}
