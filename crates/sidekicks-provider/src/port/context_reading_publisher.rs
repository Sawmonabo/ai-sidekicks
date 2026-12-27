//! Where a driver reports a session's context reading: the window, where the session compacts and
//! the provider's own usage figures, one latest reading per session that the ring and the
//! inspector's `Context` section both read, and whether a compaction of the session's
//! conversation runs now. A reading made before the publisher is registered is dropped. The intake
//! also keeps each session's latest reading, as published, until the session closes, so a restart
//! serves it until the driver publishes again.
//!
//! The intake stamps the compacting state on every reading it sends and sends the held reading
//! again when that state changes, so a driver's reading never sets or clears it: a driver builds
//! its reading with `is_compacting: false`, which the intake replaces. The compacting state is
//! never kept.

use std::collections::HashMap;

use futures::future::BoxFuture;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::{SessionContextReading, UsageFileName};

use crate::pricing::receiver::bearers::TelemetryHolderId;

/// The session's latest reading, kept across a restart and stamped with the live compacting
/// state. Drivers that cannot read back a cut also keep each turn's last report.
pub trait ContextReadingPublisher: Send + Sync {
    /// The session's newest context reading, replacing the one held; its `is_compacting` is
    /// replaced by the state the intake holds. A one-based position also saves this turn for undo.
    fn publish_context_reading(&self, reading: SessionContextReading, turn_position: Option<usize>);

    /// Restore the report at the last turn kept after a cut, before accepting any new reports.
    fn restore_after_cut(&self, session_id: SessionId, kept_turns: usize) -> BoxFuture<'_, ()>;

    /// The session's window and stops with no usage, sent as its provider's process opens it and
    /// as they change. The intake carries usage forward only for the same provider and window.
    fn publish_settings_reading(&self, reading: SessionContextReading);

    /// Replace this launch's live file warnings. An empty map clears them.
    fn publish_usage_files(
        &self,
        provider: ProviderId,
        holder: TelemetryHolderId,
        files: HashMap<SessionId, UsageFileName>,
    );

    /// Sets whether a compaction of the session's conversation runs now.
    fn publish_compacting(&self, session_id: SessionId, is_compacting: bool);
}
