//! Only a changed ICE generation of the same authenticated DTLS peer reuses a connection.

use std::io;

use sidekicks_contracts::channel::direct_path::{
    CHANNEL_SDP_MAX_LEN, ChannelDirectPathState, ChannelDirectPathSubscribeRequest,
};
use sidekicks_contracts::jsonrpc::streaming::SubscriptionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::NetworkReading;
use str0m::IceCreds;
use str0m::change::{SdpAnswer, SdpOffer};
use str0m::crypto::Fingerprint;

use super::progress::Progress;
use super::{Attempt, Discovery, Peer, Pending, Sockets};

/// The parsed offer and its transport identity, before the owner chooses a peer.
pub(in crate::remote::direct) struct Offer {
    description: SdpOffer,
    remote: Remote,
}

pub(super) struct Remote {
    fingerprint: Fingerprint,
    pub(super) creds: IceCreds,
}

#[derive(Clone, Copy)]
enum Description<'a> {
    Offer(&'a SdpOffer),
    Answer(&'a SdpAnswer),
}

/// Reject malformed or out-of-scope offers before the registry replaces a working peer.
pub(in crate::remote::direct) fn parse_offer(text: &str) -> io::Result<Offer> {
    let description = SdpOffer::from_sdp_string(text)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let remote = Remote::read(Description::Offer(&description))?;
    Ok(Offer {
        description,
        remote,
    })
}

impl Peer {
    /// Compare the actual fingerprint. A repeated ICE username fails admission in answer.
    pub(in crate::remote::direct) fn is_restart(&self, offer: &Offer) -> bool {
        self.remote
            .as_ref()
            .is_some_and(|old| old.fingerprint == offer.remote.fingerprint)
    }

    /// Answer a new or restarted offer. Invalid input leaves the prior peer intact. On an
    /// engine failure the owner must drop the partially negotiated peer.
    pub(in crate::remote::direct) fn answer(
        &mut self,
        id: SubscriptionId,
        offer: Offer,
        network: &NetworkReading,
    ) -> io::Result<ChannelDirectPathState> {
        self.check_remote(&offer.remote)?;
        self.begin()?;
        let answer = self
            .rtc
            .sdp_api()
            .accept_offer(offer.description)
            .map_err(io::Error::other)?;
        self.commit(id, offer.remote)?;
        self.hosts(network)?;
        Ok(ChannelDirectPathState {
            answer: separate_candidates(&answer.to_sdp_string())?,
            candidates: self.candidates(),
            restart_requests: SafeInt::ZERO,
        })
    }

    /// Offer one reliable ordered channel as the originating machine. A restart on a live
    /// channel keeps it. Failure requires dropping the peer.
    pub(in crate::remote::direct) fn offer(
        &mut self,
        network: &NetworkReading,
    ) -> io::Result<ChannelDirectPathSubscribeRequest> {
        if self.pending.is_some() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.begin()?;
        self.hosts(network)?;
        let attempt = self.attempt.as_mut().expect("begin opened the sockets");
        attempt.subscription = None;
        let mut changes = self.rtc.sdp_api();
        let restart_ufrag = self
            .remote
            .is_some()
            .then(|| changes.ice_restart(true).ufrag);
        if let Some(ufrag) = &restart_ufrag {
            for local in &mut attempt.local {
                local.candidate.set_ufrag(ufrag);
            }
        }
        if attempt.channel.is_none() && attempt.opening.is_none() {
            attempt.opening = Some(changes.add_channel("sidekicks".to_owned()));
        }
        let (offer, pending) = changes
            .apply()
            .ok_or_else(|| io::Error::other("no direct offer was produced"))?;
        self.pending = Some(Pending {
            offer: pending,
            restart_ufrag,
        });
        self.drain(None)?;
        Ok(ChannelDirectPathSubscribeRequest {
            offer: separate_candidates(&offer.to_sdp_string())?,
        })
    }

    /// Commit the answer to this peer's pending offer. The registry then delivers the
    /// candidates through its normal subscription-scoped resolver.
    pub(in crate::remote::direct) fn accept_answer(
        &mut self,
        id: SubscriptionId,
        state: &ChannelDirectPathState,
    ) -> io::Result<()> {
        let answer = SdpAnswer::from_sdp_string(state.answer.as_str())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let remote = Remote::read(Description::Answer(&answer))?;
        self.check_remote(&remote)?;
        let pending = self.pending.take().ok_or(io::ErrorKind::NotConnected)?;
        self.rtc
            .sdp_api()
            .accept_answer(pending.offer, answer)
            .map_err(io::Error::other)?;
        self.commit(id, remote)
    }

    fn check_remote(&self, remote: &Remote) -> io::Result<()> {
        if let Some(old) = &self.remote
            && (old.fingerprint != remote.fingerprint || old.creds.ufrag == remote.creds.ufrag)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid ICE restart",
            ));
        }
        Ok(())
    }

    fn begin(&mut self) -> io::Result<()> {
        if !self.rtc.is_alive() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        if self.attempt.is_none() {
            self.attempt = Some(Attempt {
                sockets: Sockets::bind()?,
                discovery: Discovery::new(self.stun.clone()),
                subscription: None,
                local: Vec::new(),
                channel: None,
                opening: None,
                progress: Progress::new(),
            });
        }
        Ok(())
    }

    fn commit(&mut self, id: SubscriptionId, remote: Remote) -> io::Result<()> {
        let attempt = self.attempt.as_mut().expect("negotiation owns an attempt");
        attempt.subscription = Some(id);
        self.remote = Some(remote);
        attempt.progress.restart(&mut self.events);
        let credentials = self.rtc.direct_api().local_ice_credentials();
        for local in &mut attempt.local {
            local.candidate.set_ufrag(&credentials.ufrag);
        }
        self.drain(None)
    }
}

impl Remote {
    fn read(description: Description<'_>) -> io::Result<Self> {
        let sdp = match description {
            Description::Offer(offer) => &**offer,
            Description::Answer(answer) => &**answer,
        };
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "expected a data channel");
        let [line] = sdp.media_lines.as_slice() else {
            return Err(invalid());
        };
        if line.disabled
            || !line.typ.is_channel()
            || sdp.session.ice_lite()
            || line.ice_candidates().next().is_some()
            || sdp.session.ice_candidates().next().is_some()
        {
            return Err(invalid());
        }
        let fingerprint = line
            .fingerprint()
            .or_else(|| sdp.session.fingerprint())
            .ok_or_else(invalid)?;
        // Either field may override the session default individually. The typed API exposes
        // complete pairs only, so use the engine's parsed attributes for split credentials.
        let creds = if let Some(creds) = line.ice_creds() {
            creds
        } else {
            let field = |name: &str| {
                line.attrs
                    .iter()
                    .map(ToString::to_string)
                    .chain(sdp.session.attrs.iter().map(ToString::to_string))
                    .find_map(|entry| {
                        entry
                            .trim_end_matches("\r\n")
                            .strip_prefix(name)
                            .map(str::to_owned)
                    })
            };
            IceCreds {
                ufrag: field("a=ice-ufrag:").ok_or_else(invalid)?,
                pass: field("a=ice-pwd:").ok_or_else(invalid)?,
            }
        };
        Ok(Self { fingerprint, creds })
    }
}

// The engine includes gathered candidates on restarts. Send them only under the subscription
// id, including when the same socket is reused.
fn separate_candidates(sdp: &str) -> io::Result<FreeFormText<CHANNEL_SDP_MAX_LEN>> {
    let mut body = String::with_capacity(sdp.len());
    for line in sdp.lines() {
        if !line.starts_with("a=candidate:") && line != "a=end-of-candidates" {
            body.push_str(line);
            body.push_str("\r\n");
        }
    }
    FreeFormText::new(body).map_err(io::Error::other)
}
