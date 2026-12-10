//! A queue's new order: the places waiting items take between them when they are put in a new
//! order, and the items as that order's write leaves them.

use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;

use crate::queue_store::QueueItemRecord;

/// The waiting items `ordered` as a person's new order of them, written at `now`, leaves them, in
/// that order: each in the place [`super::placement_statements`] gives it, each but the first
/// without a `Send now` mark, since the order puts it after another.
pub fn new_order_records(ordered: &[QueueItemRecord], now: &WireInstant) -> Vec<QueueItemRecord> {
    ordered
        .iter()
        .zip(places_in_order(ordered))
        .enumerate()
        .map(|(index, (item, position))| QueueItemRecord {
            position,
            sent_now_id: if index == 0 { item.sent_now_id } else { None },
            updated_at: now.clone(),
            ..item.clone()
        })
        .collect()
}

/// The places the waiting items `ordered` hold between them, lowest first, so the first of the
/// order takes the lowest.
pub(super) fn places_in_order(ordered: &[QueueItemRecord]) -> Vec<SafeInt<0>> {
    let mut positions: Vec<SafeInt<0>> = ordered.iter().map(|item| item.position).collect();
    positions.sort_unstable();
    positions
}
