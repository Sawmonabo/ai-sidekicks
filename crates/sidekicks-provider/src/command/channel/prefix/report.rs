//! Match a failed connection to a refused start on this launch only. Neither the
//! command nor this diagnostic reaches authorization. Keep no command text here.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;
use std::io::ErrorKind;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use sidekicks_platforms::PinnedProcess;
use sidekicks_std::mutex_lock::lock;
use uuid::Uuid;

use crate::command::channel::endpoint::CommandEndpoint;

/// A reported program and its ordered arguments, including empty ones.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProgramKey([u8; 32]);

impl ProgramKey {
    /// Compare only complete argument vectors. No shell interpretation or environment.
    pub fn for_argv<'a>(words: impl IntoIterator<Item = &'a str>) -> Self {
        let mut key = blake3::Hasher::new();
        for word in words {
            key.update(&(word.len() as u64).to_le_bytes());
            key.update(word.as_bytes());
        }
        Self(*key.finalize().as_bytes())
    }
}

/// A protocol greeting can wait for settings even if the launch cannot be named.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Negotiation {
    pub(super) has_greeting: bool,
    key: Option<ProgramKey>,
}

impl fmt::Debug for Negotiation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Negotiation")
    }
}

impl Negotiation {
    /// Decode the provider's quoted command for display matching only.
    pub(crate) fn for_line(line: &OsStr, has_greeting: bool) -> Self {
        let key = line
            .to_str()
            .and_then(shlex::split)
            .filter(|words| !words.is_empty())
            .map(|words| ProgramKey::for_argv(words.iter().map(String::as_str)));
        Self { key, has_greeting }
    }
}

// Refuse attribution while any attempt is unresolved, after a successful
// handoff, or when retries disagree. Never evict an earlier success.
#[derive(Default)]
struct Attempts {
    pending: usize,
    cause: Option<ErrorKind>,
    ambiguous: bool,
}

#[derive(Default)]
pub(super) struct Launches(Mutex<HashMap<ProgramKey, Attempts>>);

impl Launches {
    pub(super) fn begin(&self, negotiation: Negotiation) -> Option<ProgramKey> {
        let key = negotiation.key?;
        let mut launches = lock(&self.0);
        // Bound diagnostics independently of how often the provider retries.
        if launches.len() >= 1024 && !launches.contains_key(&key) {
            return None;
        }
        let attempt = launches.entry(key).or_default();
        if !negotiation.has_greeting {
            // Even a retry without a recognizable greeting keeps an earlier
            // refusal from being attributed to a later failure.
            attempt.ambiguous = true;
            return None;
        }
        attempt.pending += 1;
        Some(key)
    }

    pub(super) fn complete(&self, key: ProgramKey, cause: Option<ErrorKind>) {
        let mut launches = lock(&self.0);
        let attempt = launches.get_mut(&key).expect("a recorded start");
        attempt.pending -= 1;
        attempt.ambiguous |= cause.is_none() || attempt.cause.is_some() && attempt.cause != cause;
        attempt.cause = cause;
    }
}

impl CommandEndpoint {
    /// Only an original launch whose known attempts all failed for the same reason
    /// may explain a generic connection failure on the corresponding status row.
    pub fn program_failures(
        &self,
        pin: Option<PinnedProcess>,
        key: Option<Uuid>,
    ) -> HashMap<ProgramKey, ErrorKind> {
        let Some((_, policy)) = self.original_policy(pin, key) else {
            return HashMap::new();
        };
        lock(&policy.programs().launches.0)
            .iter()
            .filter(|(_, attempt)| attempt.pending == 0 && !attempt.ambiguous)
            .filter_map(|(key, attempt)| Some((*key, attempt.cause?)))
            .collect()
    }
}
