//! Candidate lifetimes follow their interface, the current network reading and any router
//! lease. A public address can be confirmed independently by a binding reply and a lease.

use std::collections::BTreeSet;
use std::io;
use std::net::SocketAddr;

use sidekicks_contracts::channel::direct_path::CHANNEL_ICE_CANDIDATE_MAX_LEN;
use sidekicks_contracts::jsonrpc::streaming::SubscriptionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::NetworkReading;
use str0m::net::Protocol;
use str0m::{Candidate, CandidateKind};

use super::{Discovery, Peer, PeerEvent};

#[derive(Clone, Copy, Eq, PartialEq)]
enum Origin {
    Host,
    Binding,
    Lease,
    Both,
}

pub(super) struct Local {
    pub(super) candidate: Candidate,
    origin: Origin,
}

impl Peer {
    /// Add a resolved, single-component remote candidate only to the subscription it named.
    /// Return false for obsolete or unusable candidates and propagate engine failures.
    pub(in crate::remote::direct) fn add_remote(
        &mut self,
        id: SubscriptionId,
        candidate: Candidate,
    ) -> io::Result<bool> {
        let (Some(attempt), Some(remote)) = (&self.attempt, &self.remote) else {
            return Ok(false);
        };
        if attempt.subscription != Some(id)
            || candidate.proto() != Protocol::Udp
            || candidate.kind() == CandidateKind::Relayed
            || candidate.addr().port() == 0
            || candidate.addr().ip().to_canonical().is_unspecified()
            || candidate
                .ufrag()
                .is_some_and(|value| value != remote.creds.ufrag)
        {
            return Ok(false);
        }
        self.rtc.add_remote_candidate(candidate);
        self.drain(None)?;
        Ok(true)
    }

    /// All candidates still valid on this peer, including their current ICE usernames.
    pub(in crate::remote::direct) fn candidates(
        &self,
    ) -> Vec<FreeFormText<CHANNEL_ICE_CANDIDATE_MAX_LEN>> {
        self.attempt
            .iter()
            .flat_map(|attempt| &attempt.local)
            .map(|local| {
                FreeFormText::new(local.candidate.to_sdp_string())
                    .expect("an engine-generated UDP address and username fit one candidate line")
            })
            .collect()
    }

    /// Retire old routes before gathering from the new reading. No work on a kept peer.
    pub(in crate::remote::direct) fn network_changed(
        &mut self,
        network: &NetworkReading,
    ) -> io::Result<()> {
        let Some(attempt) = &mut self.attempt else {
            return Ok(());
        };
        attempt.discovery = Discovery::new(self.stun.clone());
        attempt.progress.restart(&mut self.events);
        self.events
            .retain(|event| !matches!(event, PeerEvent::PublicAddress { .. }));
        self.retire(|local| local.origin != Origin::Host)?;
        self.hosts(network)?;
        self.candidates_changed();
        Ok(())
    }

    /// Replace or withdraw the lease for this exact base without retiring an identical
    /// binding observation. Propagate engine errors while changing the candidate set.
    pub(in crate::remote::direct) fn mapped(
        &mut self,
        base: SocketAddr,
        mapped: Option<SocketAddr>,
    ) -> io::Result<()> {
        let Some(attempt) = &mut self.attempt else {
            return Ok(());
        };
        if !has_host(&attempt.local, base) {
            return Ok(());
        }
        if let Some(old) = attempt.local.iter_mut().find(|local| {
            local.candidate.local() == base && matches!(local.origin, Origin::Lease | Origin::Both)
        }) {
            if Some(old.candidate.addr()) == mapped {
                return Ok(());
            }
            if old.origin == Origin::Both {
                old.origin = Origin::Binding;
            } else {
                self.retire(|local| {
                    local.origin == Origin::Lease && local.candidate.local() == base
                })?;
                self.candidates_changed();
            }
        }
        if let Some(address) = mapped {
            self.reflexive(base, address, Origin::Lease)?;
        }
        Ok(())
    }

    pub(super) fn public_address(
        &mut self,
        base: SocketAddr,
        mapped: SocketAddr,
    ) -> io::Result<()> {
        self.reflexive(base, mapped, Origin::Binding)?;
        self.events
            .push_back(PeerEvent::PublicAddress { base, mapped });
        Ok(())
    }

    pub(super) fn hosts(&mut self, network: &NetworkReading) -> io::Result<()> {
        let Some(attempt) = &self.attempt else {
            return Ok(());
        };
        let hosts: BTreeSet<_> = network
            .addresses
            .iter()
            .filter_map(|record| attempt.sockets.address(record.ip))
            .collect();
        self.retire(|local| !hosts.contains(&local.candidate.local()))?;
        for host in hosts {
            if !self
                .attempt
                .as_ref()
                .is_some_and(|attempt| has_host(&attempt.local, host))
            {
                let candidate = Candidate::host(host, Protocol::Udp).map_err(io::Error::other)?;
                self.add_local(candidate, Origin::Host)?;
            }
        }
        Ok(())
    }

    fn reflexive(
        &mut self,
        base: SocketAddr,
        address: SocketAddr,
        origin: Origin,
    ) -> io::Result<()> {
        let Some(attempt) = &mut self.attempt else {
            return Ok(());
        };
        if address == base {
            return Ok(());
        }
        if let Some(local) = attempt
            .local
            .iter_mut()
            .find(|local| local.candidate.local() == base && local.candidate.addr() == address)
        {
            if local.origin != origin {
                local.origin = Origin::Both;
            }
            return Ok(());
        }
        let candidate =
            Candidate::server_reflexive(address, base, Protocol::Udp).map_err(io::Error::other)?;
        self.add_local(candidate, origin)?;
        self.candidates_changed();
        Ok(())
    }

    fn add_local(&mut self, candidate: Candidate, origin: Origin) -> io::Result<()> {
        let attempt = self
            .attempt
            .as_mut()
            .expect("only a live attempt gathers candidates");
        if let Some(mut candidate) = self.rtc.add_local_candidate(candidate).cloned() {
            // During a restart the engine still has the old username until accept_answer.
            if let Some(ufrag) = self
                .pending
                .as_ref()
                .and_then(|pending| pending.restart_ufrag.as_ref())
            {
                candidate.set_ufrag(ufrag);
            }
            attempt.local.push(Local { candidate, origin });
        }
        self.drain(None)
    }

    fn retire(&mut self, remove: impl Fn(&Local) -> bool) -> io::Result<()> {
        while let Some(attempt) = &mut self.attempt {
            let Some(index) = attempt.local.iter().position(&remove) else {
                break;
            };
            let old = attempt.local.remove(index);
            self.rtc.direct_api().invalidate_candidate(&old.candidate);
            self.drain(None)?;
        }
        Ok(())
    }

    fn candidates_changed(&mut self) {
        if !self
            .events
            .iter()
            .any(|event| matches!(event, PeerEvent::CandidatesChanged))
        {
            self.events.push_back(PeerEvent::CandidatesChanged);
        }
    }
}

pub(super) fn has_host(locals: &[Local], address: SocketAddr) -> bool {
    locals
        .iter()
        .any(|local| local.origin == Origin::Host && local.candidate.addr() == address)
}
