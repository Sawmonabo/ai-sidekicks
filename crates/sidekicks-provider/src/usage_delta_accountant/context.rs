//! Keeps the provider's request counts separate from billing deltas.

use sidekicks_contracts::context_window::ContextWindowSource;
use sidekicks_contracts::event::usage::ContextRequest;
use sidekicks_contracts::wire::integer::SafeInt;

use super::UsageAxisCounts;

/// A window reading for a conversation that reports both counts together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowTelemetry {
    /// The provider reported both counts.
    Counted {
        /// Where the figures came from.
        window_source: ContextWindowSource,
        /// Whether the used count reached the window.
        exceeded: bool,
        /// The tokens the conversation fills, as the provider reports them.
        window_used_tokens: u64,
        /// The window's ceiling.
        window_max_tokens: u64,
    },
    /// The frame carried at most one of the counts, so neither travels.
    CountsAbsent {
        /// Where the figures came from.
        window_source: ContextWindowSource,
        /// The wire's own limit signal.
        exceeded: bool,
    },
}

/// Derives one window-telemetry update. The used count is carried as reported, with nothing
/// subtracted. A frame with only half the pair yields the counts-absent arm, whose `exceeded` is
/// the caller's reading of the wire's own limit signal, since a fixed `false` would claim an
/// unmeasured window is not exceeded.
pub fn derive_window_telemetry(
    window_source: ContextWindowSource,
    window_used_tokens: Option<u64>,
    window_max_tokens: Option<u64>,
    exceeded_when_counts_absent: bool,
) -> WindowTelemetry {
    if let (Some(window_used_tokens), Some(window_max_tokens)) =
        (window_used_tokens, window_max_tokens)
    {
        WindowTelemetry::Counted {
            window_source,
            exceeded: window_used_tokens >= window_max_tokens,
            window_used_tokens,
            window_max_tokens,
        }
    } else {
        WindowTelemetry::CountsAbsent {
            window_source,
            exceeded: exceeded_when_counts_absent,
        }
    }
}

impl From<UsageAxisCounts> for ContextRequest {
    fn from(counts: UsageAxisCounts) -> Self {
        Self {
            input_tokens: counts.input.and_then(SafeInt::new),
            cached_input_tokens: counts.cached_input.and_then(SafeInt::new),
            cache_write_tokens: counts.cache_write_input.and_then(SafeInt::new),
            output_tokens: counts.output.and_then(SafeInt::new),
            reasoning_tokens: counts.reasoning_output.and_then(SafeInt::new),
        }
    }
}
