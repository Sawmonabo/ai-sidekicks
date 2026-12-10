//! The effort a session's provider is asked to run at, read from the stored token where it enters
//! the driver contract: code matches on the type, and only `from_token` reads the word.

use sidekicks_contracts::agent::definition::binding::{AUTO_EFFORT, ProviderToken};

/// The effort a provider is asked to run a session at: the model's own default level, which the
/// effort control calls `auto`, or one level in the provider's own word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestedEffort {
    /// The model's own default level.
    ModelDefault,
    /// One level, in the provider's word.
    Level(ProviderToken),
}

impl RequestedEffort {
    /// Reads a stored effort token: `auto` is the model's default, any other word a level.
    pub fn from_token(token: ProviderToken) -> Self {
        if token.as_str() == AUTO_EFFORT {
            Self::ModelDefault
        } else {
            Self::Level(token)
        }
    }

    /// The word stored and sent on the wire for this effort.
    pub fn as_str(&self) -> &str {
        match self {
            Self::ModelDefault => AUTO_EFFORT,
            Self::Level(level) => level.as_str(),
        }
    }
}
