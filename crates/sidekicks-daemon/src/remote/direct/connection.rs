//! Select direct signaling, traffic, discovery and lease events in one device task. Replacing
//! a subscription ends its watcher. Only a new data channel replaces the carrier queues.

use std::error::Error;
use std::future::pending;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use sidekicks_contracts::channel::direct_path::{ChannelDirectPathState, ChannelPath};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::SubscriptionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::NetworkReading;
use str0m::Candidate;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::local_names::LocalNames;
use super::local_network::SelectedPair;
use super::peer::{Peer, PeerEvent, loss, parse_offer};
use super::port_mapping::{self, MappingTarget};
use super::remote_candidates::RemoteCandidates;
use super::{Command, DevicePeer, DirectPipe, LocalOffer, Write};

pub(super) struct Connection {
    stun: String,
    peer: Peer,
    commands: mpsc::Receiver<Command>,
    openings: mpsc::Sender<DirectPipe>,
    path: watch::Sender<ChannelPath>,
    names: Arc<LocalNames>,
    network: watch::Receiver<NetworkReading>,
    remote: RemoteCandidates,
    role: Option<Role>,
    channel: Option<Channel>,
    selected: Option<SelectedPair>,
    public: Option<(SocketAddr, SocketAddr)>,
    direct: bool,
}

enum Role {
    Answerer(watch::Sender<ChannelDirectPathState>),
    Offerer {
        current: watch::Sender<LocalOffer>,
        accepted: Option<SubscriptionId>,
        restarts_due: u64,
    },
}

struct Channel {
    incoming: mpsc::Sender<Bytes>,
    writes: mpsc::Receiver<Write>,
    pending: Option<Write>,
}

impl Connection {
    pub(super) fn new(
        stun: String,
        retained: Option<Peer>,
        names: Arc<LocalNames>,
        mut network: watch::Receiver<NetworkReading>,
    ) -> (DevicePeer, Self) {
        network.mark_unchanged();
        let (commands, requests) = mpsc::channel(1);
        let (openings, opened) = mpsc::channel(1);
        let (path, reading) = watch::channel(ChannelPath::Relay);
        let controls = DevicePeer {
            commands,
            openings: opened,
            path: reading,
        };
        let connection = Self {
            peer: retained.unwrap_or_else(|| Peer::new(stun.clone())),
            stun,
            commands: requests,
            openings,
            path,
            names,
            network,
            remote: RemoteCandidates::default(),
            role: None,
            channel: None,
            selected: None,
            public: None,
            direct: false,
        };
        (controls, connection)
    }

    pub(super) async fn run(mut self, end: CancellationToken) -> Option<Peer> {
        let (desired, targets) = watch::channel(None);
        let (published, updates) = watch::channel(None);
        let drive = async {
            let result = tokio::select! {
                () = end.cancelled() => Ok(()),
                result = self.drive(&desired, updates) => result,
            };
            self.peer.end();
            self.channel = None;
            self.path.send_replace(ChannelPath::Relay);
            drop(desired);
            self.remote.replace(None).await;
            result
        };
        let (result, ()) = tokio::join!(drive, port_mapping::maintain(targets, published));
        match result {
            Ok(()) if self.peer.has_identity() && !self.awaiting_answer() => Some(self.peer),
            Ok(()) => None,
            Err(error) => {
                tracing::debug!(
                    error = &error as &(dyn Error + 'static),
                    "direct peer ended"
                );
                None
            }
        }
    }

    async fn drive(
        &mut self,
        desired: &watch::Sender<Option<MappingTarget>>,
        mut updates: watch::Receiver<Option<(MappingTarget, SocketAddr)>>,
    ) -> io::Result<()> {
        loop {
            tokio::select! {
                command = self.commands.recv() => match command {
                    Some(command) => self.command(command).await?,
                    None => return Ok(()),
                },
                change = self.network.changed() => {
                    if change.is_err() {
                        return Err(io::ErrorKind::ConnectionAborted.into());
                    }
                    self.network_changed().await?;
                }
                lookup = self.remote.next(), if self.remote.pending() => {
                    if let Some((id, candidate)) = lookup {
                        self.add_candidate(id, candidate)?;
                    }
                }
                update = updates.changed() => {
                    if update.is_err() {
                        return Err(io::ErrorKind::ConnectionAborted.into());
                    }
                    if let Some(target) = *desired.borrow() {
                        let address = updates.borrow_and_update()
                            .filter(|(owner, _)| *owner == target)
                            .map(|(_, address)| address);
                        self.peer.mapped(target.base, address)?;
                    }
                }
                event = self.peer.next() => match event? {
                    PeerEvent::Closed => return Err(io::ErrorKind::ConnectionAborted.into()),
                    PeerEvent::Ended => self.end().await?,
                    PeerEvent::Opened => {
                        let (incoming, messages) = mpsc::channel(1);
                        let (writes, queued) = mpsc::channel(1);
                        let pipe = DirectPipe { incoming: messages, writes };
                        tokio::select! {
                            () = loss(self.peer.loss_deadline()) => self.end().await?,
                            ready = self.openings.send(pipe) => {
                                if ready.is_err() {
                                    return Ok(());
                                }
                                self.channel = Some(Channel { incoming, writes: queued, pending: None });
                            }
                        }
                    }
                    PeerEvent::Bytes(bytes) => {
                        if let Some(channel) = &self.channel {
                            let delivered = tokio::select! {
                                () = loss(self.peer.loss_deadline()) => false,
                                result = channel.incoming.send(Bytes::from(bytes)) => result.is_ok(),
                            };
                            if !delivered {
                                self.end().await?;
                            }
                        }
                    }
                    PeerEvent::Writable => self.flush()?,
                    PeerEvent::PublicAddress { base, mapped } => {
                        if base.is_ipv4() && mapped.is_ipv4() {
                            self.public = Some((base, mapped));
                        }
                    }
                    PeerEvent::CandidatesChanged => self.publish_candidates(),
                    PeerEvent::Selected { local, remote, local_host } => {
                        self.selected = Some(SelectedPair { local, remote, local_host });
                    }
                },
                write = next_write(&mut self.channel) => {
                    if let Some(write) = write {
                        self.channel.as_mut().expect("write from this channel").pending = Some(write);
                        self.flush()?;
                    } else {
                        self.end().await?;
                    }
                }
            }
            self.update_target(desired)?;
            self.update_path();
        }
    }

    async fn command(&mut self, command: Command) -> io::Result<()> {
        match command {
            Command::Subscribe { id, request, reply } => {
                let Ok(offer) = parse_offer(request.offer.as_str()) else {
                    drop(reply.send(Err(RefusalCode::ChannelDirectPathOfferInvalid)));
                    return Ok(());
                };
                if !self.peer.is_restart(&offer) {
                    if self.direct {
                        drop(reply.send(Err(RefusalCode::ChannelDirectPathAlreadyDirect)));
                        return Ok(());
                    }
                    if self.peer.has_identity() || self.peer.active() {
                        self.end().await?;
                        self.peer = Peer::new(self.stun.clone());
                    }
                }
                let result = self.peer.answer(id, offer, &self.network.borrow());
                match result {
                    Ok(state) => {
                        self.selected = None;
                        self.remote.replace(Some(id)).await;
                        let (sender, initial) = watch::channel(state);
                        self.role = Some(Role::Answerer(sender));
                        if reply.send(Ok(initial)).is_err() {
                            self.end().await?;
                        }
                    }
                    Err(error) => {
                        drop(reply.send(Err(RefusalCode::ChannelDirectPathOfferInvalid)));
                        if error.kind() != io::ErrorKind::InvalidInput {
                            return Err(error);
                        }
                    }
                }
            }
            Command::Candidate(request) => {
                self.candidate(request.subscription_id, request.candidate.as_str())?;
            }
            Command::Offer(reply) => {
                if self.role.is_none() {
                    let request = self.peer.offer(&self.network.borrow())?;
                    let (current, initial) = watch::channel(LocalOffer {
                        sequence: 0,
                        request,
                        candidates: self.peer.candidates(),
                    });
                    self.role = Some(Role::Offerer {
                        current,
                        accepted: None,
                        restarts_due: 0,
                    });
                    if reply.send(initial).is_err() {
                        return Err(io::ErrorKind::BrokenPipe.into());
                    }
                }
            }
            Command::Answer {
                sequence,
                id,
                state,
            } => {
                self.accept(sequence, id, state).await?;
            }
            Command::CutOver if self.channel.is_some() => self.direct = true,
            Command::CutOver => return Err(io::ErrorKind::NotConnected.into()),
            Command::End => self.end().await?,
            Command::Discard => return Err(io::ErrorKind::ConnectionAborted.into()),
        }
        Ok(())
    }

    async fn accept(
        &mut self,
        sequence: u64,
        id: SubscriptionId,
        state: ChannelDirectPathState,
    ) -> io::Result<()> {
        let Some(Role::Offerer {
            current,
            accepted,
            restarts_due,
        }) = &mut self.role
        else {
            return Ok(());
        };
        if sequence != current.borrow().sequence || accepted.is_some_and(|old| old != id) {
            return Ok(());
        }
        if accepted.is_none() {
            self.peer.accept_answer(id, &state)?;
            self.selected = None;
            self.remote.replace(Some(id)).await;
            *accepted = Some(id);
        }
        // One new offer responds to all remote requests already in this snapshot. It
        // replaces the subscription, so later states for the old sequence are inert.
        if state.restart_requests.get() != 0 {
            *restarts_due = (*restarts_due).max(1);
        }
        for candidate in state.candidates {
            self.candidate(id, candidate.as_str())?;
        }
        self.restart_if_ready().await
    }

    fn candidate(&mut self, id: SubscriptionId, line: &str) -> io::Result<()> {
        if let Some(candidate) = self.remote.parse(id, line, &self.names) {
            self.add_candidate(id, candidate)?;
        }
        Ok(())
    }

    fn add_candidate(&mut self, id: SubscriptionId, candidate: Candidate) -> io::Result<()> {
        let (kind, addr) = (candidate.kind(), candidate.addr());
        if !self.remote.contains(&candidate) && self.peer.add_remote(id, candidate)? {
            self.remote.accepted(kind, addr);
        }
        Ok(())
    }

    fn awaiting_answer(&self) -> bool {
        matches!(self.role, Some(Role::Offerer { accepted: None, .. }))
    }

    async fn network_changed(&mut self) -> io::Result<()> {
        self.public = None;
        self.selected = None;
        self.peer.network_changed(&self.network.borrow())?;
        match &mut self.role {
            Some(Role::Answerer(sender)) => {
                let candidates = self.peer.candidates();
                sender.send_modify(|state| {
                    state.candidates = candidates;
                    state.restart_requests = SafeInt::new(state.restart_requests.get() + 1)
                        .expect("network changes each separated by a quiet second");
                });
            }
            Some(Role::Offerer { restarts_due, .. }) => {
                *restarts_due += 1;
                self.restart_if_ready().await?;
            }
            None => {}
        }
        Ok(())
    }

    async fn restart_if_ready(&mut self) -> io::Result<()> {
        let Some(Role::Offerer {
            current,
            accepted,
            restarts_due,
        }) = &mut self.role
        else {
            return Ok(());
        };
        if accepted.is_some() && *restarts_due != 0 {
            *accepted = None;
            *restarts_due -= 1;
            self.remote.replace(None).await;
            let request = self.peer.offer(&self.network.borrow())?;
            current.send_modify(|offer| {
                offer.request = request;
                offer.sequence += 1;
                offer.candidates = self.peer.candidates();
            });
        }
        Ok(())
    }

    fn publish_candidates(&self) {
        match &self.role {
            Some(Role::Answerer(sender)) => {
                sender.send_if_modified(|state| {
                    update(&mut state.candidates, self.peer.candidates())
                });
            }
            Some(Role::Offerer { current, .. }) => {
                current.send_if_modified(|offer| {
                    update(&mut offer.candidates, self.peer.candidates())
                });
            }
            None => {}
        }
    }

    fn update_target(&mut self, desired: &watch::Sender<Option<MappingTarget>>) -> io::Result<()> {
        let target = self.public.and_then(|(base, mapped)| {
            MappingTarget::for_peer(
                &self.network.borrow(),
                base,
                mapped,
                self.remote.public_ipv4(),
            )
        });
        let prior = *desired.borrow();
        if prior != target {
            if let Some(prior) = prior {
                self.peer.mapped(prior.base, None)?;
            }
            desired.send_replace(target);
        }
        Ok(())
    }

    fn update_path(&self) {
        let path = if self.direct {
            self.selected.map_or(ChannelPath::DirectInternet, |pair| {
                pair.path(&self.network.borrow(), self.remote.is_host(pair.remote))
            })
        } else {
            ChannelPath::Relay
        };
        self.path.send_if_modified(|old| update(old, path));
    }

    async fn end(&mut self) -> io::Result<()> {
        self.peer.end();
        self.public = None;
        self.selected = None;
        self.channel = None;
        self.direct = false;
        self.remote.replace(None).await;
        if self.awaiting_answer() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        self.publish_candidates();
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(channel) = &mut self.channel
            && let Some(write) = channel.pending.take()
        {
            if self.peer.write(&write.bytes)? {
                if write.accepted.send(()).is_err() {
                    tracing::debug!("caller dropped a direct write after acceptance");
                }
            } else {
                channel.pending = Some(write);
            }
        }
        Ok(())
    }
}

async fn next_write(channel: &mut Option<Channel>) -> Option<Write> {
    match channel {
        Some(Channel {
            writes,
            pending: None,
            ..
        }) => writes.recv().await,
        Some(channel) => {
            channel.incoming.closed().await;
            None
        }
        None => pending().await,
    }
}

fn update<T: PartialEq>(current: &mut T, next: T) -> bool {
    if *current == next {
        return false;
    }
    *current = next;
    true
}
