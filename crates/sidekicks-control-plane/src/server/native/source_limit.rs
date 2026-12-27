//! Bound unauthenticated DNS and STUN replies before spending a database read or
//! reflecting any bytes. Each protocol has its own budget, shared by its listeners.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::rate_limit::layer::source_group;

/// Replies per source address (or IPv6 /64) per second.
const PER_SOURCE: u16 = 30;

/// A rotating set of sources cannot grow the table or the total reply rate without bound.
const TOTAL: u16 = 512;

/// Admission for one public service, shared across its sockets.
pub(super) struct SourceLimit(Mutex<Window>);

struct Window {
    start: Instant,
    replies: u16,
    sources: HashMap<String, u16>,
}

impl Default for SourceLimit {
    fn default() -> Self {
        Self(Mutex::new(Window {
            start: Instant::now(),
            replies: 0,
            sources: HashMap::new(),
        }))
    }
}

impl SourceLimit {
    /// Drop excess traffic silently. An address may use the next window as soon as it opens.
    pub(super) fn admit(&self, ip: IpAddr) -> bool {
        let Ok(mut window) = self.0.lock() else {
            return false;
        };
        let now = Instant::now();
        if now.duration_since(window.start) >= Duration::from_secs(1) {
            window.sources.clear();
            window.start = now;
            window.replies = 0;
        }
        if window.replies >= TOTAL {
            return false;
        }
        let count = window.sources.entry(source_group(ip)).or_default();
        if *count >= PER_SOURCE {
            return false;
        }
        *count += 1;
        window.replies += 1;
        true
    }
}
