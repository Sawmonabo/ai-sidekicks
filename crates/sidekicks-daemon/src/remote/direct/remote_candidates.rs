//! The offer never names candidates. Each trickled candidate belongs to one authenticated
//! signaling subscription, including a lookup still pending when that subscription ends.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use sidekicks_contracts::jsonrpc::streaming::SubscriptionId;
use str0m::{Candidate, CandidateKind};
use tokio_util::sync::CancellationToken;

use super::local_names::LocalNames;

// Bound remote work by the ICE agent's default candidate-pair budget.
const MAX_CANDIDATES: usize = 100;

#[derive(Default)]
pub(super) struct RemoteCandidates {
    subscription: Option<SubscriptionId>,
    end: CancellationToken,
    lookups: FuturesUnordered<BoxFuture<'static, Option<Candidate>>>,
    accepted: HashSet<(SocketAddr, CandidateKind)>,
}

impl RemoteCandidates {
    /// An ICE restart retires the old generation even when its data channel stays open.
    pub(super) async fn replace(&mut self, subscription: Option<SubscriptionId>) {
        self.end.cancel();
        while self.lookups.next().await.is_some() {}
        *self = Self {
            subscription,
            ..Self::default()
        };
    }

    pub(super) fn parse(
        &mut self,
        id: SubscriptionId,
        line: &str,
        names: &Arc<LocalNames>,
    ) -> Option<Candidate> {
        if Some(id) != self.subscription
            || self.lookups.len() + self.accepted.len() >= MAX_CANDIDATES
        {
            return None;
        }
        let mut fields = line.strip_prefix("candidate:")?.split_whitespace();
        if fields.nth(1)? != "1" || !fields.next()?.eq_ignore_ascii_case("udp") {
            return None;
        }
        let address = fields.nth(1)?;
        if address.parse::<IpAddr>().is_ok() {
            return Candidate::from_sdp_string(line).ok();
        }
        // Only browsers' host candidates can use multicast names. Never resolve another
        // domain or rewrite the related address, foundation, priority or credentials.
        if fields.nth(1)? != "typ" || fields.next()? != "host" {
            return None;
        }
        let name = address.to_owned();
        let names = Arc::clone(names);
        let end = self.end.clone();
        let line = line.to_owned();
        self.lookups.push(Box::pin(async move {
            let resolved = names.resolve(&name, &end).await?.to_string();
            let mut parts: Vec<_> = line.split_whitespace().collect();
            parts[4] = &resolved;
            Candidate::from_sdp_string(&parts.join(" ")).ok()
        }));
        None
    }

    pub(super) async fn next(&mut self) -> Option<(SubscriptionId, Candidate)> {
        while let Some(result) = self.lookups.next().await {
            if let Some(candidate) = result {
                return Some((self.subscription?, candidate));
            }
        }
        None
    }

    pub(super) fn pending(&self) -> bool {
        !self.lookups.is_empty()
    }

    pub(super) fn accepted(&mut self, kind: CandidateKind, addr: SocketAddr) {
        self.accepted.insert((addr, kind));
    }

    pub(super) fn is_host(&self, address: SocketAddr) -> bool {
        self.accepted.contains(&(address, CandidateKind::Host))
    }

    pub(super) fn public_ipv4(&self) -> impl Iterator<Item = Ipv4Addr> {
        self.accepted.iter().filter_map(|(address, kind)| {
            if let (IpAddr::V4(ip), CandidateKind::ServerReflexive) = (address.ip(), *kind) {
                Some(ip)
            } else {
                None
            }
        })
    }

    pub(super) fn contains(&self, candidate: &Candidate) -> bool {
        self.accepted
            .contains(&(candidate.addr(), candidate.kind()))
    }
}
