//! The settle of a mutation whose provider leg may or may not have landed: what the provider's
//! config is observed to hold, compared against the receipt's digests or a switch's wanted state.

use crate::mutation::receipts::McpReceiptDigest;

/// How a pending mutation settles against what the provider's config holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum McpIntentSettlement {
    /// The config holds what the mutation wrote.
    Landed,
    /// The config holds what it held before the mutation.
    Unlanded,
    /// The config holds neither: another writer changed the entry.
    ChangedByAnother,
    /// The binding a switch was meant for is gone.
    BindingGone,
    /// The config could not be read, so nothing is known yet.
    Unsettled,
    /// No registered driver reads the provider's config, so no later pass can settle it either.
    NoDriver,
}

/// What the provider's config is observed to hold for a binding's declaration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum McpDeclarationObservation {
    /// The config declares no such binding.
    Absent,
    /// The config declares the binding; the digest of its entry under the receipt key, the
    /// receipt's idempotency key and its binding key, as `McpReceiptKey::digest_declaration` takes
    /// it.
    Present(McpReceiptDigest),
    /// The config could not be read.
    Unread,
}

/// What the provider's config is observed to hold for a binding's switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum McpSwitchObservation {
    /// The config declares no such binding.
    Absent,
    /// The binding's switch as the config holds it.
    Switch(bool),
    /// The config could not be read.
    Unread,
}

/// How a declaration's write settles, given its `before` digest (`None` for an add), its `after`
/// digest (`None` for a remove) and what is `observed`. The after digest is compared first, since
/// a write that changes nothing has one digest for both.
pub(crate) fn settle_declaration(
    before: Option<&McpReceiptDigest>,
    after: Option<&McpReceiptDigest>,
    observed: &McpDeclarationObservation,
) -> McpIntentSettlement {
    match observed {
        McpDeclarationObservation::Absent => match (before, after) {
            (_, None) => McpIntentSettlement::Landed,
            (None, Some(_)) => McpIntentSettlement::Unlanded,
            (Some(_), Some(_)) => McpIntentSettlement::ChangedByAnother,
        },
        McpDeclarationObservation::Present(digest) => {
            if after == Some(digest) {
                McpIntentSettlement::Landed
            } else if before == Some(digest) {
                McpIntentSettlement::Unlanded
            } else {
                McpIntentSettlement::ChangedByAnother
            }
        }
        McpDeclarationObservation::Unread => McpIntentSettlement::Unsettled,
    }
}

/// How a switch to `wanted` settles against what is `observed`.
pub(crate) fn settle_switch(wanted: bool, observed: McpSwitchObservation) -> McpIntentSettlement {
    match observed {
        McpSwitchObservation::Switch(switch) if switch == wanted => McpIntentSettlement::Landed,
        McpSwitchObservation::Switch(_) => McpIntentSettlement::Unlanded,
        McpSwitchObservation::Absent => McpIntentSettlement::BindingGone,
        McpSwitchObservation::Unread => McpIntentSettlement::Unsettled,
    }
}
