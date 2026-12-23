//! A session's inbox address in one place, answered by the driver of the provider whose sessions
//! must answer that inbox, so no code outside that driver names the provider's socket rules.

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::session::id::SessionId;

/// The inbox addresses the daemon holds, per place, in each place's own form, so the provider's
/// sessions there answer a message sent from them.
pub trait SessionInboxAddresser: Send + Sync {
    /// Live guest addresses read together with their distribution so a disappearing listener
    /// cannot be replaced by a guessed path.
    fn distribution_inboxes(&self, session_id: &SessionId) -> Vec<(WslPlace, FilesystemPath)>;

    /// `session_id`'s inbox in `place` (`None`: the computer's own system on macOS or Linux);
    /// answered for every place, a place the daemon's start did not list included.
    fn session_inbox_address(
        &self,
        session_id: &SessionId,
        place: Option<&Place>,
    ) -> FilesystemPath;

    /// The daemon's own inbox in `place`, the one it sends each message from there.
    fn daemon_inbox_address(&self, place: Option<&Place>) -> FilesystemPath;
}
