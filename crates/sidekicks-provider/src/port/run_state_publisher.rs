//! Live safety holds and message deliveries for subscribers to a session's run state.

use sidekicks_contracts::run::control::RunSessionSend;
use sidekicks_contracts::session::controls::events::RunSafetyBufferingUpdatedPayload;

/// The run state stream's live intake, registered through a `PortRegistration`. It never blocks or
/// fails back into the provider's stream. Active holds and open sends replay on subscribe.
pub trait RunStatePublisher: Send + Sync {
    /// Publishes a turn's safety hold, on or off.
    fn publish(&self, hold: RunSafetyBufferingUpdatedPayload);

    /// Publishes one message's current state, keeping the latest per open call for replay.
    fn publish_session_send(&self, send: RunSessionSend, open: bool);
}
