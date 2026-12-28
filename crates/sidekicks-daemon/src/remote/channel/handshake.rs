//! A fresh KK handshake uses the same public binding on every renewal. No call carries data
//! before transport mode. The initial and renewal messages differ only in framing.

use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use sidekicks_contracts::channel::{CHANNEL_TAG_BYTES, ChannelKind, ChannelProfile};
use sidekicks_store::machine::identity_key::MachineIdentity;
use snow::{Builder, HandshakeState, TransportState};

use super::resolver::Resolver;
use super::{ChannelError, Peer};

// Each KK message carries one X25519 ephemeral public key and a tag over the empty payload.
const KK_BYTES: usize = 32 + CHANNEL_TAG_BYTES;

pub(super) struct Binding {
    pub(super) peer: Peer,
    local: Arc<MachineIdentity>,
    profile: ChannelProfile,
    prologue: Bytes,
}

pub(super) struct Pending(Box<HandshakeState>);

enum Role {
    Initiator,
    Responder,
}

impl Binding {
    pub(super) fn new(
        local: Arc<MachineIdentity>,
        peer: Peer,
        profile: ChannelProfile,
        offer: &[u8],
        answer: &[u8],
    ) -> Self {
        // Keep exactly the bytes exchanged, including the peer's spacing and preference order.
        let mut prologue = BytesMut::with_capacity(offer.len() + answer.len());
        prologue.extend_from_slice(offer);
        prologue.extend_from_slice(answer);
        Self {
            local,
            peer,
            profile,
            prologue: prologue.freeze(),
        }
    }

    pub(super) async fn begin(&self, kind: ChannelKind) -> Result<(Pending, Bytes), ChannelError> {
        let mut handshake = self.build(Role::Initiator).await?;
        let first = write(&mut handshake, kind)?;
        Ok((Pending(handshake), first))
    }

    pub(super) async fn complete(
        &self,
        pending: Option<Pending>,
        kind: ChannelKind,
        message: &[u8],
    ) -> Result<(TransportState, Option<Bytes>), ChannelError> {
        if message.len() != 1 + KK_BYTES || message[0] != kind as u8 {
            return Err(ChannelError::InvalidFrame);
        }
        let mut handshake = match pending {
            Some(Pending(handshake)) => handshake,
            None => self.build(Role::Responder).await?,
        };
        if handshake.read_message(&message[1..], &mut [])? != 0 {
            return Err(ChannelError::InvalidFrame);
        }
        let answer = if handshake.is_initiator() {
            None
        } else {
            Some(write(&mut handshake, kind)?)
        };
        Ok((handshake.into_transport_mode()?, answer))
    }

    async fn build(&self, role: Role) -> Result<Box<HandshakeState>, ChannelError> {
        let params = self.profile.name().parse()?;
        let handshake = self
            .local
            .with_channel_secret(|secret| {
                let builder = Builder::with_resolver(params, Box::new(Resolver))
                    .local_private_key(secret)?
                    .remote_public_key(&self.peer.key)?
                    .prologue(&self.prologue)?;
                match role {
                    Role::Initiator => builder.build_initiator(),
                    Role::Responder => builder.build_responder(),
                }
                .map(Box::new)
            })
            .await??;
        Ok(handshake)
    }
}

fn write(handshake: &mut HandshakeState, kind: ChannelKind) -> Result<Bytes, ChannelError> {
    let mut frame = BytesMut::zeroed(1 + KK_BYTES);
    frame[0] = kind as u8;
    if handshake.write_message(&[], &mut frame[1..])? != KK_BYTES {
        return Err(ChannelError::InvalidFrame);
    }
    Ok(frame.freeze())
}
