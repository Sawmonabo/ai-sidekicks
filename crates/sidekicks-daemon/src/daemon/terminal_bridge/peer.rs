//! The stream owns delivery. A hook can only corroborate a frame, never create or suppress one.

use std::num::NonZeroUsize;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use lru::LruCache;
use schemars::JsonSchema;
use serde::Deserialize;
use sidekicks_contracts::jsonrpc::message::MAX_CALLS_IN_FLIGHT;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::port::session_message_reading_publisher::SessionMessageArrival;
use sidekicks_std::mutex_lock::lock;

type Hints = LruCache<(SessionId, blake3::Hash), Instant>;

static HINTS: LazyLock<Mutex<Hints>> = LazyLock::new(|| {
    Mutex::new(LruCache::new(
        NonZeroUsize::new(MAX_CALLS_IN_FLIGHT).expect("calls are admitted"),
    ))
});

/// A peer hand-off from the receiving session's hook.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub(super) struct Hint {
    session_id: SessionId,
    text: String,
}

/// Retains a digest only, without creating an arrival or a transcript row.
pub(super) fn receive(hint: &Hint) {
    let key = (hint.session_id, blake3::hash(hint.text.as_bytes()));
    lock(&HINTS).put(key, Instant::now());
}

/// Correlates a hook with the receiving driver's frame. Only the frame feeds the transcript.
pub(crate) fn verify_arrival(arrival: &SessionMessageArrival) {
    let Some(text) = &arrival.body else {
        return;
    };
    if let Some(hints) = LazyLock::get(&HINTS)
        && let Some(received) =
            lock(hints).pop(&(arrival.session_id, blake3::hash(text.as_bytes())))
        && received.elapsed() <= Duration::from_secs(30)
    {
        tracing::debug!(session = %arrival.session_id, "the stream confirmed a terminal delivery");
    }
}
