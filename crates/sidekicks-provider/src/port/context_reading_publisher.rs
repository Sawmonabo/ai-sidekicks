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

use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::SessionContextReading;

/// The context readings' intake, registered through a `PortRegistration`. It keeps only the
/// latest reading of each session, held and kept across a restart, stamps each with the session's
/// compacting state, and never blocks or fails back into the provider's stream.
pub trait ContextReadingPublisher: Send + Sync {
    /// The session's newest context reading, replacing the one held; its `is_compacting` is
    /// replaced by the state the intake holds.
    fn publish_context_reading(&self, provider: ProviderId, reading: SessionContextReading);

    /// The session's window and stops with no usage, sent as its provider's process opens it and
    /// as what they are composed from changes: the intake keeps the usage of the reading it holds,
    /// else of the one kept, where that reading's window is the same, and holds it fresh where
    /// there is none or the window changed.
    fn publish_settings_reading(&self, provider: ProviderId, reading: SessionContextReading);

    /// Sets whether a compaction of the session's conversation runs now.
    fn publish_compacting(&self, session_id: SessionId, is_compacting: bool);
}
