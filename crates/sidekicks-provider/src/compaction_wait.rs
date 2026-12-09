//! The pending-compaction wait both drivers share. Both providers answer a compaction request
//! before the work is done, so `applied` is admitted only by the provider's typed compaction frame:
//! arm, dispatch, then wait for it.
//!
//! - The wait has no time limit of its own: it ends when the frame arrives, when the provider ends
//!   the compaction's turn or command without one, or when the session's process ends.
//! - A late frame still becomes `session.context.compacted` on its ordinary route, waited on or
//!   not.
//! - Settlement is per key; withdrawal is per waiter and settles no one.

use sidekicks_contracts::provider::driver::compaction::{
    CompactionFailure, SessionContextCompactResponse,
};
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_std::keyed_wait::{ArmedWait, KeyedWaits};

/// The driver's reading of how the provider ended a compaction's turn without compacting: the
/// provider's words with its framing taken off. The default is no reading.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompactionTurnEnd {
    /// Whether the provider found nothing to compact.
    pub is_nothing_to_compact: bool,
    /// The provider's own words where it gave a reason.
    pub detail: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
}

/// How a compaction wait ended; only `Observed` admits `applied`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompactionWaitTerminal {
    /// The provider's typed compaction frame arrived.
    Observed,
    /// The provider ended the compaction's turn without a compaction frame, as the driver read it.
    NotCompacted(CompactionTurnEnd),
    /// The session's process ended before a compaction frame arrived.
    BindingLost,
}

/// The pending compactions of one driver, keyed by the driver's address for a live binding. The
/// key names the binding a wait was dispatched under, so a path that replaces the binding can
/// release its stranded waits; clones share the same waits.
#[derive(Clone, Default)]
pub struct PendingCompactionRegistry {
    /// The waits every clone shares.
    waits: KeyedWaits<String, CompactionWaitTerminal>,
}

/// One armed compaction wait. Dropping it before it settles withdraws it without settling any
/// other waiter, so a caller drops it on a failed dispatch and awaits its `settled` on a
/// successful one.
pub(crate) type ArmedCompactionWait = ArmedWait<String, CompactionWaitTerminal>;

impl PendingCompactionRegistry {
    /// Arms a wait for `key`. Arm before dispatching: a frame delivered before the registration
    /// would find no waiter, and the wait would never see it.
    pub fn arm(&self, key: &str) -> ArmedCompactionWait {
        self.waits.arm(key.to_owned())
    }

    /// A typed compaction frame arrived on `key`: settles every waiter; a no-op with none armed.
    pub fn observe_boundary(&self, key: &str) {
        self.waits.settle_all(key, CompactionWaitTerminal::Observed);
    }

    /// The provider ended the turn that ran the compaction on `key`, which delivers its frame
    /// before that end, as `end` reads it: settles every waiter still armed. A no-op with none.
    pub fn observe_turn_end(&self, key: &str, end: CompactionTurnEnd) {
        self.waits
            .settle_all(key, CompactionWaitTerminal::NotCompacted(end));
    }

    /// The binding behind `key` is gone (teardown, quarantine): settles every waiter. A no-op
    /// with none.
    pub fn release_binding(&self, key: &str) {
        self.waits
            .settle_all(key, CompactionWaitTerminal::BindingLost);
    }
}

impl CompactionWaitTerminal {
    /// Why a wait settled with no compaction, in words for the driver's diagnostic; `None` for
    /// `Observed`.
    pub const fn failure_detail(&self) -> Option<&'static str> {
        match self {
            Self::Observed => None,
            Self::NotCompacted(_) => {
                Some("the provider ended the compaction's turn without a compaction frame")
            }
            Self::BindingLost => {
                Some("the binding stopped being live before a compaction frame arrived")
            }
        }
    }

    /// The answer to the person's compaction this end gives: `applied` on the provider's frame,
    /// `failed` with nothing to compact or not compacted and the provider's words otherwise, and
    /// `failed` with `bindingLost` when the session's process ended.
    pub fn into_response(self) -> SessionContextCompactResponse {
        match self {
            Self::Observed => SessionContextCompactResponse::Applied {},
            Self::NotCompacted(end) => SessionContextCompactResponse::Failed {
                reason: if end.is_nothing_to_compact {
                    CompactionFailure::NothingToCompact
                } else {
                    CompactionFailure::NotCompacted
                },
                detail: end.detail,
            },
            Self::BindingLost => SessionContextCompactResponse::Failed {
                reason: CompactionFailure::BindingLost,
                detail: None,
            },
        }
    }
}
