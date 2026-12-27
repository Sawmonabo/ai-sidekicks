//! An ICE success reveals the source address as the other peer saw it. Match the same
//! authenticated transaction to the nominated socket pair before using that observation.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::time::Duration;

use lru::LruCache;
use str0m::crypto::Sha1HmacProvider;
use str0m::ice::{StunMessage, TransId};
use str0m::net::Transmit;
use tokio::time::Instant;

use super::PeerEvent;
use crate::remote::direct::sockets::Datagram;

const LOSS: Duration = Duration::from_secs(5);
// Mirror the ICE agent's bounds. An evicted observation cannot establish a local path.
const PAIRS: NonZeroUsize = NonZeroUsize::new(100).expect("a positive ICE pair count");
const ATTEMPTS: usize = 9;

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct Pair {
    local: SocketAddr,
    remote: SocketAddr,
}

#[derive(Default)]
struct Checks {
    attempts: VecDeque<TransId>,
    host: Option<bool>,
}

/// Per-generation progress. No packet merely matching the selected UDP source proves liveness.
pub(super) struct Progress {
    checks: LruCache<Pair, Checks>,
    selected: Option<Pair>,
    announced: Option<(Pair, Option<bool>)>,
    pub(super) deadline: Option<Instant>,
}

impl Progress {
    pub(super) fn new() -> Self {
        Self {
            checks: LruCache::new(PAIRS),
            selected: None,
            announced: None,
            deadline: None,
        }
    }

    pub(super) fn connected(&mut self) {
        self.deadline.get_or_insert_with(|| Instant::now() + LOSS);
    }

    pub(super) fn restart(&mut self, events: &mut VecDeque<PeerEvent>) {
        // A restart can travel over the still-working data channel. Keep its loss deadline.
        self.checks.clear();
        self.announced = None;
        events.retain(|event| !matches!(event, PeerEvent::Selected { .. }));
    }

    pub(super) fn sent(&mut self, packet: &Transmit) {
        let pair = Pair {
            local: packet.source,
            remote: packet.destination,
        };
        if matches!(packet.contents.first(), Some(20..=63)) {
            self.selected = Some(pair);
        } else if let Ok(message) = StunMessage::parse(&packet.contents)
            && message.is_binding_request()
        {
            let checks = self.checks.get_or_insert_mut(pair, Checks::default);
            if checks.attempts.len() == ATTEMPTS {
                checks.attempts.pop_front();
            }
            checks.attempts.push_back(message.trans_id());
        }
    }

    pub(super) fn binding(
        &mut self,
        packet: &Datagram<'_>,
        password: &str,
        hmac: &dyn Sha1HmacProvider,
        now: Instant,
    ) {
        let pair = Pair {
            local: packet.local,
            remote: packet.remote,
        };
        let Some(checks) = self.checks.get_mut(&pair) else {
            return;
        };
        let Ok(message) = StunMessage::parse(packet.data) else {
            return;
        };
        let Some(index) = checks
            .attempts
            .iter()
            .position(|id| *id == message.trans_id())
        else {
            return;
        };
        // Rtc::accepts has a source-address fast path. Verify the actual matched reply too.
        if !message.is_successful_binding_response()
            || !message.verify(password.as_bytes(), |key, parts| hmac.sha1_hmac(key, parts))
        {
            return;
        }
        checks.attempts.remove(index);
        checks.host = message
            .mapped_address()
            .map(|address| address == pair.local);
        self.accepted(packet.local, packet.remote, now);
    }

    pub(super) fn accepted(&mut self, local: SocketAddr, remote: SocketAddr, now: Instant) {
        if self.selected == Some(Pair { local, remote }) && self.deadline.is_some() {
            self.deadline = Some(now + LOSS);
        }
    }

    pub(super) fn selection(&mut self) -> Option<PeerEvent> {
        let pair = self.selected?;
        let local_host = self.checks.peek(&pair).and_then(|checks| checks.host);
        if self.announced == Some((pair, local_host)) {
            return None;
        }
        self.announced = Some((pair, local_host));
        Some(PeerEvent::Selected {
            local: pair.local,
            remote: pair.remote,
            local_host,
        })
    }
}
