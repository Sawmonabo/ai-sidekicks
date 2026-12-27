//! Talking in a session. The daemon owns the session and its sleep hold, a driver owns
//! its connection, and every subscriber reads the same recording or call.

use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::voice::{VoiceCallStartResponse, VoiceDictationFailure};
use sidekicks_contracts::wire::text::NonEmptyText;

use crate::driver::contract::error::DriverError;
use call::CallRequest;
use recording::RecordingRequest;

pub mod call;
mod feed;
pub mod recording;
pub mod state;

/// Voice operations available on a driver, borrowed from that session's driver.
pub trait VoiceProvider {
    /// Dictates into the draft when the provider offers speech recognition.
    fn dictation(&self) -> Option<&dyn DictationLeg> {
        None
    }
    /// Makes a spoken call when the provider offers one.
    fn voice_call(&self) -> Option<&dyn VoiceCallLeg> {
        None
    }
}

#[cfg(any(test, feature = "test-support"))]
impl VoiceProvider for crate::driver::contract::MockProviderDriver {}

/// Transcribes the words spoken into one recording.
pub trait DictationLeg: Send + Sync {
    /// Checks the account before turning voice on or accepting a recording.
    fn entitled(&self, account: ProviderAccountId) -> BoxFuture<'_, Result<bool, DriverError>>;
    /// Drives one recording until the user, service or deadline ends it.
    fn record(&self, request: RecordingRequest) -> BoxFuture<'_, Option<VoiceDictationFailure>>;
}

/// The driver's spoken service on a single conversation.
pub trait VoiceCallLeg: Send + Sync {
    /// The published duration price in micro-dollars per minute, absent on token-only models.
    fn minute_rate(&self, model: &str) -> Option<u64>;
    /// Reads the next call's speaking voice from this account's live service, if known.
    fn speaking_voice(
        &self,
        account: ProviderAccountId,
        conversation: Option<(SessionId, String)>,
    ) -> BoxFuture<'_, Option<NonEmptyText>>;
    /// Opens the call, returning the service's answer or the refusal before it.
    fn start_call(
        &self,
        request: CallRequest,
    ) -> BoxFuture<'_, Result<VoiceCallStartResponse, DriverError>>;
    /// Closes this conversation's call. A closed call needs no further action.
    fn stop_call(&self, session: SessionId) -> BoxFuture<'_, Result<(), DriverError>>;
}
