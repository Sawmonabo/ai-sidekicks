//! One peer, driven in the device owner's task. Every mutation drains the engine through
//! its next timeout, so selecting against commands never cancels partially processed input.
//! Only the sealed carrier consumes or produces data-channel messages here.

use std::collections::VecDeque;
use std::error::Error;
use std::future::pending;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use sidekicks_contracts::jsonrpc::streaming::SubscriptionId;
use str0m::change::SdpPendingOffer;
use str0m::channel::{ChannelId, Reliability};
use str0m::crypto::Sha1HmacProvider;
use str0m::net::{Protocol, Receive};
use str0m::{Event, Input, Output, Rtc};
use tokio::time::{Instant, sleep_until};

use self::progress::Progress;
use super::public_address::Discovery;
use super::sockets::Sockets;

mod candidates;
mod progress;
mod signaling;

pub(super) use signaling::parse_offer;

const BUFFER: usize = 128 * 1024;
const MAX_MESSAGE: usize = BUFFER / 2;

/// Ordered notifications for one peer. Only an ended attempt may reuse its RTC on a restart.
pub(super) enum PeerEvent {
    Opened,
    Bytes(Vec<u8>),
    Writable,
    PublicAddress {
        base: SocketAddr,
        mapped: SocketAddr,
    },
    CandidatesChanged,
    Selected {
        local: SocketAddr,
        remote: SocketAddr,
        local_host: Option<bool>,
    },
    Ended,
    Closed,
}

/// A device's retained WebRTC state. The registry owns its lifetime and routes only sealed bytes.
pub(super) struct Peer {
    rtc: Rtc,
    hmac: &'static dyn Sha1HmacProvider,
    stun: String,
    remote: Option<signaling::Remote>,
    pending: Option<Pending>,
    attempt: Option<Attempt>,
    events: VecDeque<PeerEvent>,
    timeout: Instant,
    warned: bool,
}

struct Pending {
    offer: SdpPendingOffer,
    restart_ufrag: Option<String>,
}

struct Attempt {
    sockets: Sockets,
    discovery: Discovery,
    subscription: Option<SubscriptionId>,
    local: Vec<candidates::Local>,
    channel: Option<ChannelId>,
    opening: Option<ChannelId>,
    progress: Progress,
}

impl Peer {
    /// Configure the provider before the engine draws any ICE or SCTP randomness.
    /// No sockets, timers or DNS work start until an offer.
    pub(super) fn new(stun: String) -> Self {
        let crypto = str0m::crypto::from_feature_flags();
        let hmac = crypto.sha1_hmac_provider;
        let now = Instant::now();
        let rtc = Rtc::builder()
            .set_crypto_provider(Arc::new(crypto))
            .set_sctp_max_buffered_amount(BUFFER)
            .set_sctp_max_message_size(u32::try_from(MAX_MESSAGE).expect("64 KiB fits in u32"))
            .build(now.into_std());
        Self {
            rtc,
            hmac,
            stun,
            remote: None,
            pending: None,
            attempt: None,
            events: VecDeque::new(),
            timeout: now,
            warned: false,
        }
    }

    /// Each new attempt must use the server authorized by this negotiation.
    pub(super) fn stun(&self) -> &str {
        &self.stun
    }

    /// Whether a previous negotiation established the retained peer's identity.
    pub(super) fn has_identity(&self) -> bool {
        self.remote.is_some()
    }

    /// The same deadline applies while the owner waits for carrier capacity.
    pub(super) fn loss_deadline(&self) -> Option<Instant> {
        self.attempt.as_ref()?.progress.deadline
    }

    /// Drive one notification. A transport error requires dropping this peer. Canceling the
    /// wait to handle a command preserves all queued output, transactions and deadlines.
    pub(super) async fn next(&mut self) -> io::Result<PeerEvent> {
        loop {
            if let Some(event) = self.events.pop_front() {
                if matches!(event, PeerEvent::Ended | PeerEvent::Closed) {
                    self.end();
                }
                return Ok(event);
            }
            let deadline = self.loss_deadline();
            let Some(attempt) = self.attempt.as_mut() else {
                return pending().await;
            };
            let mut input = None;
            tokio::select! {
                biased;
                () = loss(deadline) => {
                    self.end();
                    return Ok(PeerEvent::Ended);
                }
                () = sleep_until(self.timeout) => {
                    self.rtc.handle_input(Input::Timeout(Instant::now().into_std()))
                        .map_err(io::Error::other)?;
                }
                request = attempt.discovery.next() => {
                    match request {
                        Ok((server, bytes)) if attempt.sockets.address(server.ip()).is_some() => {
                            let result = attempt.sockets.send(None, server, &bytes);
                            self.sent(result);
                        }
                        Ok(_) => {}
                        Err(error) => tracing::debug!(
                            error = &error as &(dyn Error + 'static),
                            "could not prepare a public address request"
                        ),
                    }
                    continue;
                }
                packet = attempt.sockets.receive() => {
                    let packet = packet?;
                    if !candidates::has_host(&attempt.local, packet.local) {
                        continue;
                    }
                    if let Some(mapped) = attempt.discovery.reply(&packet) {
                        let base = packet.local;
                        self.public_address(base, mapped)?;
                        continue;
                    }
                    let now = Instant::now();
                    // A data-only peer has no media socket. Feed ICE and DTLS alone.
                    let Some(first @ (0..=3 | 20..=63)) = packet.data.first().copied() else {
                        continue;
                    };
                    let Ok(receive) = Receive::new(
                        Protocol::Udp, packet.remote, packet.local, packet.data,
                    ) else { continue };
                    let incoming = Input::Receive(now.into_std(), receive);
                    if !self.rtc.accepts(&incoming) {
                        continue;
                    }
                    self.rtc.handle_input(incoming).map_err(io::Error::other)?;
                    if first >= 20 {
                        input = Some((packet.local, packet.remote, now));
                    } else if let Some(remote) = &self.remote {
                        attempt.progress.binding(&packet, &remote.creds.pass, self.hmac, now);
                    }
                }
            }
            self.drain(input)?;
        }
    }

    /// Write a complete sealed message. On false the caller must keep it until Writable.
    /// Oversize messages, a closed channel and engine errors fail the write.
    pub(super) fn write(&mut self, bytes: &[u8]) -> io::Result<bool> {
        if bytes.len() > MAX_MESSAGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "direct message exceeds 64 KiB",
            ));
        }
        let mut channel = self
            .attempt
            .as_ref()
            .and_then(|attempt| attempt.channel)
            .and_then(|id| self.rtc.channel(id))
            .ok_or(io::ErrorKind::NotConnected)?;
        let written = channel.write(true, bytes).map_err(io::Error::other)?;
        self.drain(None)?;
        Ok(written)
    }

    /// Release the sockets and retire their candidates and data channel. Only a new ICE
    /// negotiation can reactivate this peer.
    pub(super) fn end(&mut self) {
        self.pending = None;
        self.events.clear();
        let Some(attempt) = self.attempt.take() else {
            return;
        };
        if let Some(id) = attempt.channel.or(attempt.opening) {
            self.rtc.direct_api().close_data_channel(id);
            self.drain_retired();
        }
        for local in attempt.local {
            self.rtc.direct_api().invalidate_candidate(&local.candidate);
            self.drain_retired();
        }
    }

    fn drain_retired(&mut self) {
        if let Err(error) = self.drain(None) {
            tracing::debug!(
                error = &error as &(dyn Error + 'static),
                "direct peer closed during retirement"
            );
            self.rtc.disconnect();
        }
    }

    fn drain(&mut self, input: Option<(SocketAddr, SocketAddr, Instant)>) -> io::Result<()> {
        loop {
            match self.rtc.poll_output().map_err(io::Error::other)? {
                Output::Timeout(next) => {
                    self.timeout = Instant::from_std(next);
                    if let Some(event) = self
                        .attempt
                        .as_mut()
                        .and_then(|attempt| attempt.progress.selection())
                    {
                        self.events.push_back(event);
                    }
                    return Ok(());
                }
                Output::Transmit(packet) => {
                    if let Some(attempt) = self.attempt.as_mut()
                        && candidates::has_host(&attempt.local, packet.source)
                    {
                        let result = attempt.sockets.send(
                            Some(packet.source.ip()),
                            packet.destination,
                            &packet.contents,
                        );
                        if result.is_ok() {
                            attempt.progress.sent(&packet);
                        }
                        self.sent(result);
                    }
                    self.rtc.recycle(packet);
                }
                Output::Event(Event::Closed) => {
                    // A terminal close supersedes a disconnect in the same drain.
                    self.events
                        .retain(|event| !matches!(event, PeerEvent::Ended));
                    self.events.push_back(PeerEvent::Closed);
                }
                Output::Event(event) => {
                    if let Some(attempt) = self.attempt.as_mut() {
                        if let Some(event) = attempt.event(&mut self.rtc, event, input) {
                            self.events.push_back(event);
                        }
                    } else if let Event::ChannelOpen(id, _) = event {
                        self.rtc.direct_api().close_data_channel(id);
                    }
                }
            }
        }
    }

    fn sent(&mut self, result: io::Result<()>) {
        if let Err(error) = result
            && !self.warned
        {
            self.warned = true;
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the system refused a direct datagram"
            );
        }
    }
}

impl Attempt {
    fn event(
        &mut self,
        rtc: &mut Rtc,
        event: Event,
        input: Option<(SocketAddr, SocketAddr, Instant)>,
    ) -> Option<PeerEvent> {
        let event = match event {
            Event::IceConnectionStateChange(state) => {
                if state.is_disconnected() {
                    return Some(PeerEvent::Ended);
                }
                if state.is_connected() {
                    self.progress.connected();
                }
                return None;
            }
            Event::Connected => None,
            Event::ChannelOpen(id, _) => {
                if self.channel.is_some() || self.opening.is_some_and(|expected| expected != id) {
                    rtc.direct_api().close_data_channel(id);
                    return None;
                }
                let mut channel = rtc.channel(id)?;
                if !channel.config().is_some_and(|config| {
                    config.ordered && config.reliability == Reliability::Reliable
                }) {
                    rtc.direct_api().close_data_channel(id);
                    return Some(PeerEvent::Ended);
                }
                channel.set_buffered_amount_low_threshold(MAX_MESSAGE);
                self.channel = Some(id);
                self.opening = None;
                Some(PeerEvent::Opened)
            }
            Event::ChannelData(data) if Some(data.id) != self.channel => {
                rtc.direct_api().close_data_channel(data.id);
                return None;
            }
            Event::ChannelData(data) if data.binary && data.data.len() <= MAX_MESSAGE => {
                Some(PeerEvent::Bytes(data.data))
            }
            Event::ChannelData(_) => return Some(PeerEvent::Ended),
            Event::ChannelClose(id) if Some(id) == self.channel || Some(id) == self.opening => {
                return Some(PeerEvent::Ended);
            }
            Event::ChannelBufferedAmountLow(id) if Some(id) == self.channel => {
                return Some(PeerEvent::Writable);
            }
            Event::ChannelClose(_)
            | Event::ChannelBufferedAmountLow(_)
            | Event::Closed
            | Event::MediaAdded(_)
            | Event::MediaData(_)
            | Event::MediaChanged(_)
            | Event::PeerStats(_)
            | Event::MediaIngressStats(_)
            | Event::MediaEgressStats(_)
            | Event::EgressBitrateEstimate(_)
            | Event::KeyframeRequest(_)
            | Event::StreamPaused(_)
            | Event::SenderFeedback(_)
            | Event::RtpPacket(_)
            | Event::AppSpecificFeedback(_)
            | Event::RawPacket(_) => return None,
            _ => return None,
        };
        if let Some((local, remote, when)) = input {
            self.progress.accepted(local, remote, when);
        }
        event
    }
}

/// Before ICE connects there is no local attempt timeout.
pub(super) async fn loss(deadline: Option<Instant>) {
    if let Some(when) = deadline {
        sleep_until(when).await;
    } else {
        pending::<()>().await;
    }
}
