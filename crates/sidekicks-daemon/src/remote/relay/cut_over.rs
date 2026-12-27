//! One ordered connection over two independently sealed carriers. The relay leg
//! keeps rekeying in the socket loop even while only the data channel moves lanes.

use std::future::pending;
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use futures::SinkExt as _;
use futures::channel::mpsc;
use futures::future::BoxFuture;
use sidekicks_client::transport::link::Link;
use sidekicks_contracts::jsonrpc::framing::FramingError;
use sidekicks_contracts::jsonrpc::framing::frame::Frame;
use sidekicks_store::machine::identity_key::MachineIdentity;
use tokio::sync::mpsc as queue;
use tokio::time::{Instant, sleep_until};

use self::hold::Hold;
use super::devices::Activity;
use super::gateway::{Leg, Write};
use crate::remote::channel::{Channel, ChannelFrame, Peer, Received};
use crate::remote::direct::{Command, DevicePeer, DirectPipe, Role};

mod hold;

pub(super) struct Transfer<'a> {
    pub(super) local: &'a Arc<MachineIdentity>,
    pub(super) peer: &'a Peer,
    pub(super) role: Role,
    pub(super) incoming: mpsc::Sender<Result<Frame, FramingError>>,
    pub(super) outgoing: queue::Receiver<Write>,
    pub(super) device: DevicePeer,
    pub(super) activity: Option<&'a Activity>,
    pub(super) link: &'a OnceLock<Link>,
    pub(super) legs: &'a mut queue::Receiver<Leg>,
    pub(super) relay: &'a mut Option<Leg>,
}

pub(super) enum Boundary {
    /// Drop this connection. The next initialization can reuse the sealed relay.
    Restart(Option<Frame>),
    /// The relay cannot serve a new connection until its own recovery completes.
    Close,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Relay,
    Holding,
    Direct,
}

struct Direct {
    pipe: DirectPipe,
    channel: Channel,
}

enum Event {
    Relay(Option<ChannelFrame>),
    Replacement(Leg),
    Opening(Option<DirectPipe>),
    Direct(Option<Bytes>),
    Deadline,
    Accepted(bool),
    Write(Write),
    Closed,
}

impl Transfer<'_> {
    pub(super) async fn drive(mut self, first: Option<Frame>) -> Boundary {
        let mut phase = Phase::Relay;
        let mut hold = Hold::default();
        if let Some(first) = first
            && (!hold.received(&first) || self.incoming.send(Ok(first)).await.is_err())
        {
            return Boundary::Close;
        }
        let mut opening = true;
        let mut direct: Option<Direct> = None;
        let mut writing: Option<BoxFuture<'static, bool>> = None;
        loop {
            let switched = phase == Phase::Direct;
            let writing_direct =
                switched || (self.role == Role::Offerer && phase == Phase::Holding);
            let deadline = direct.as_ref().map(Direct::deadline);
            let writable = !writing_direct
                || direct
                    .as_ref()
                    .is_some_and(|active| active.channel.writable());
            let event = tokio::select! {
                frame = relay_frame(self.relay) => Event::Relay(frame),
                Some(leg) = self.legs.recv(), if switched => Event::Replacement(leg),
                pipe = self.device.openings.recv(), if opening => Event::Opening(pipe),
                message = direct_message(&mut direct) => Event::Direct(message),
                () = async {
                    if let Some(at) = deadline {
                        sleep_until(at).await;
                    }
                }, if deadline.is_some() => Event::Deadline,
                result = accepted(&mut writing) => Event::Accepted(result),
                write = self.outgoing.recv(), if writable && writing.is_none() => {
                    write.map_or(Event::Closed, Event::Write)
                }
            };
            let command = match event {
                Event::Closed => return Boundary::Close,
                Event::Replacement(leg) => {
                    if leg.peer.channel_key() != self.peer.channel_key() {
                        leg.close().await;
                        return Boundary::Close;
                    }
                    // Merely restoring the backup never starts a second gateway.
                    *self.relay = Some(leg);
                    continue;
                }
                Event::Relay(None) => {
                    *self.relay = None;
                    if switched {
                        continue;
                    }
                    return Boundary::Restart(None);
                }
                Event::Relay(Some(ChannelFrame::Lane(frame))) => {
                    if switched {
                        // The device is opening a new connection on the retained relay.
                        return match self.role {
                            Role::Answerer => Boundary::Restart(Some(frame)),
                            Role::Offerer => Boundary::Close,
                        };
                    }
                    if !hold.received(&frame) || self.incoming.send(Ok(frame)).await.is_err() {
                        return Boundary::Close;
                    }
                    continue;
                }
                Event::Relay(Some(ChannelFrame::CutOver)) => {
                    if phase != Phase::Holding
                        || direct
                            .as_ref()
                            .is_none_or(|active| active.pipe.incoming.is_closed())
                    {
                        self.reject();
                        return Boundary::Close;
                    }
                    for frame in hold.drain() {
                        if self.incoming.send(Ok(frame)).await.is_err() {
                            return Boundary::Close;
                        }
                    }
                    if self.role == Role::Answerer
                        && !self.relay_write(ChannelFrame::CutOver, &mut hold).await
                    {
                        return Boundary::Close;
                    }
                    phase = Phase::Direct;
                    let active = direct
                        .as_ref()
                        .expect("a ready generation owns this marker");
                    let switched = Command::CutOver(Arc::clone(&active.pipe.generation));
                    if self.device.commands.send(switched).await.is_err()
                        || active.pipe.incoming.is_closed()
                    {
                        return Boundary::Restart(None);
                    }
                    continue;
                }
                Event::Opening(Some(pipe)) => {
                    if pipe.incoming.is_closed() {
                        continue;
                    }
                    if let Some(prior) = &direct {
                        if !prior.pipe.incoming.is_closed() {
                            // The registry filters stale ids. Never replace a live generation.
                            continue;
                        }
                        if switched {
                            return Boundary::Restart(None);
                        }
                        if writing_direct {
                            return Boundary::Close;
                        }
                        phase = Phase::Relay;
                        hold.discard();
                    }
                    let generation = Arc::clone(&pipe.generation);
                    match Direct::begin(pipe, self.local, self.peer, self.role).await {
                        Some(started) => {
                            direct = Some(started);
                            continue;
                        }
                        None => {
                            let _closed = self
                                .device
                                .commands
                                .send(Command::Discard(generation))
                                .await;
                            direct = None;
                            continue;
                        }
                    }
                }
                Event::Opening(None) => {
                    opening = false;
                    None
                }
                Event::Direct(None) | Event::Accepted(false) => None,
                Event::Accepted(true) => {
                    writing = None;
                    if let Some(activity) = self.activity {
                        activity.sent();
                    }
                    continue;
                }
                Event::Deadline => {
                    let active = direct.as_mut().expect("a direct peer owns this deadline");
                    if finish(&mut writing).await && active.renew().await {
                        continue;
                    }
                    Some(Command::Discard(Arc::clone(&active.pipe.generation)))
                }
                Event::Direct(Some(message)) => {
                    if let Some(activity) = self.activity {
                        activity.received();
                    }
                    let active = direct.as_mut().expect("a live pipe supplied this message");
                    if active.pipe.incoming.is_closed() {
                        continue;
                    }
                    match active.channel.receive(&message).await {
                        Ok(Received::Send(reply)) => {
                            if active.pipe.send(reply).await.is_ok() {
                                continue;
                            }
                            Some(Command::Discard(Arc::clone(&active.pipe.generation)))
                        }
                        Ok(Received::Ready { reply }) => {
                            let initial = phase == Phase::Relay;
                            // Ready precedes the last KK write. The peer can send its
                            // marker immediately after accepting that message.
                            if initial {
                                phase = Phase::Holding;
                            }
                            if let Some(reply) = reply
                                && (!finish(&mut writing).await
                                    || active.pipe.send(reply).await.is_err())
                            {
                                Some(Command::Discard(Arc::clone(&active.pipe.generation)))
                            } else {
                                if initial
                                    && self.role == Role::Offerer
                                    && !self.relay_write(ChannelFrame::CutOver, &mut hold).await
                                {
                                    return Boundary::Close;
                                }
                                continue;
                            }
                        }
                        Ok(Received::Message(ChannelFrame::Lane(frame))) => {
                            if switched {
                                if self.incoming.send(Ok(frame)).await.is_err() {
                                    return Boundary::Close;
                                }
                            } else {
                                let windows = self.link.get().map_or(1, Link::receive_windows);
                                if !hold.push(frame, windows) {
                                    self.reject();
                                    return Boundary::Close;
                                }
                            }
                            continue;
                        }
                        Ok(Received::Message(ChannelFrame::CutOver)) => {
                            self.reject();
                            Some(Command::End(Arc::clone(&active.pipe.generation)))
                        }
                        Err(_) => {
                            self.reject();
                            Some(Command::Discard(Arc::clone(&active.pipe.generation)))
                        }
                    }
                }
                Event::Write(Write { frame, sent }) => {
                    if !switched {
                        hold.sent(&frame);
                    }
                    let frame = ChannelFrame::Lane(frame);
                    if !writing_direct {
                        if !self.relay_write(frame, &mut hold).await {
                            return Boundary::Close;
                        }
                        let _gone = sent.send(());
                        continue;
                    }
                    let active = direct.as_mut().expect("direct carrier is writable");
                    if let Ok(bytes) = active.channel.send(frame) {
                        // Keep reading while SCTP waits for its low-water event.
                        // A lane write completes only on this generation's receipt.
                        let send = active.pipe.send(bytes);
                        writing = Some(Box::pin(async move {
                            send.await.is_ok() && sent.send(()).is_ok()
                        }));
                        continue;
                    }
                    Some(Command::Discard(Arc::clone(&active.pipe.generation)))
                }
            };
            if let Some(command) = command {
                let _closed = self.device.commands.send(command).await;
            }
            direct = None;
            writing = None;
            if switched {
                return Boundary::Restart(None);
            }
            if writing_direct {
                // Our marker went out but the peer's marker did not arrive.
                // An old relay reply cannot enter a fresh initialization.
                return Boundary::Close;
            }
            phase = Phase::Relay;
            hold.discard();
        }
    }

    async fn relay_write(&mut self, frame: ChannelFrame, hold: &mut Hold) -> bool {
        let Some(leg) = self.relay.as_mut() else {
            return false;
        };
        let sent = leg.write(frame);
        if self.role == Role::Answerer {
            return sent.await;
        }

        // While we wait for a relay rekey reply, the other end may still
        // have old-key data in flight. Drain it so it cannot block that reply.
        // A valid response marker follows the receipt of our own marker.
        tokio::pin!(sent);
        loop {
            tokio::select! {
                biased;
                accepted = &mut sent => return accepted,
                next = leg.incoming.recv() => {
                    let Some(ChannelFrame::Lane(frame)) = next else { return false };
                    if !hold.received(&frame) || self.incoming.send(Ok(frame)).await.is_err() {
                        return false;
                    }
                }
            }
        }
    }

    fn reject(&self) {
        if let Some(activity) = self.activity {
            activity.refused();
        }
    }
}

impl Direct {
    async fn begin(
        pipe: DirectPipe,
        local: &Arc<MachineIdentity>,
        peer: &Peer,
        role: Role,
    ) -> Option<Self> {
        let channel = match role {
            Role::Offerer => {
                let (channel, offer) = Channel::offer(Arc::clone(local), peer.clone()).ok()?;
                pipe.send(offer).await.ok()?;
                channel
            }
            Role::Answerer => Channel::listen(Arc::clone(local), peer.clone()),
        };
        Some(Self { pipe, channel })
    }

    fn deadline(&self) -> Instant {
        self.channel.deadline()
    }

    async fn renew(&mut self) -> bool {
        match self.channel.on_deadline().await {
            Ok(Some(message)) => self.pipe.send(message).await.is_ok(),
            Ok(None) => true,
            Err(_) => false,
        }
    }
}

async fn relay_frame(leg: &mut Option<Leg>) -> Option<ChannelFrame> {
    let Some(leg) = leg else {
        return pending().await;
    };
    tokio::select! {
        biased;
        () = leg.end.cancelled() => None,
        frame = leg.incoming.recv() => frame,
    }
}

async fn direct_message(direct: &mut Option<Direct>) -> Option<Bytes> {
    let Some(active) = direct else {
        return pending().await;
    };
    active.pipe.incoming.recv().await
}

async fn accepted(writing: &mut Option<BoxFuture<'static, bool>>) -> bool {
    let Some(receipt) = writing else {
        return pending().await;
    };
    receipt.await
}

async fn finish(writing: &mut Option<BoxFuture<'static, bool>>) -> bool {
    match writing.take() {
        Some(receipt) => receipt.await,
        None => true,
    }
}
