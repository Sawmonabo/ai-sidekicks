//! One sealed message holds exactly one channel control or a whole lane frame.

use bytes::{Bytes, BytesMut};
use sidekicks_contracts::channel::{CHANNEL_MESSAGE_BYTES, CHANNEL_TAG_BYTES, ChannelKind};
use sidekicks_contracts::jsonrpc::framing::frame::FrameCodec;
use snow::TransportState;
use tokio_util::codec::{Decoder as _, Encoder as _};

use super::handshake::{Binding, Pending};
use super::{ChannelError, ChannelFrame, Received};

pub(super) struct Transport {
    pub(super) binding: Binding,
    current: TransportState,
    pending: Option<Pending>,
}

impl Transport {
    pub(super) fn new(binding: Binding, current: TransportState) -> Self {
        Self {
            binding,
            current,
            pending: None,
        }
    }

    pub(super) fn initiates(&self) -> bool {
        self.current.is_initiator()
    }

    pub(super) fn writable(&self) -> bool {
        self.pending.is_none()
    }

    pub(super) async fn renew(&mut self) -> Result<Bytes, ChannelError> {
        if !self.initiates() || !self.writable() {
            return Err(ChannelError::Expired);
        }
        let (pending, first) = self.binding.begin(ChannelKind::Rekey).await?;
        self.pending = Some(pending);
        self.seal(&first)
    }

    pub(super) async fn receive(&mut self, sealed: &[u8]) -> Result<Received, ChannelError> {
        let mut message = BytesMut::zeroed(sealed.len());
        let length = self.current.read_message(sealed, &mut message)?;
        message.truncate(length);
        let first = message.first().ok_or(ChannelError::InvalidFrame)?;
        match ChannelKind::from_repr(*first) {
            Some(ChannelKind::Handshake) => Err(ChannelError::InvalidFrame),
            Some(ChannelKind::Rekey) => {
                if self.initiates() != self.pending.is_some() {
                    return Err(ChannelError::InvalidFrame);
                }
                let (next, answer) = self
                    .binding
                    .complete(self.pending.take(), ChannelKind::Rekey, &message)
                    .await?;
                // On the machine, seal the answer as the last write under the old keys.
                // On the device this read was the last old-key read. No dual-key window.
                let reply = answer.map(|response| self.seal(&response)).transpose()?;
                self.current = next;
                Ok(Received::Ready { reply })
            }
            Some(ChannelKind::CutOver) if message.len() == 1 => {
                Ok(Received::Message(ChannelFrame::CutOver))
            }
            Some(ChannelKind::CutOver) => Err(ChannelError::InvalidFrame),
            None => {
                let frame = FrameCodec
                    .decode(&mut message)?
                    .ok_or(ChannelError::InvalidFrame)?;
                if !message.is_empty() {
                    return Err(ChannelError::InvalidFrame);
                }
                Ok(Received::Message(ChannelFrame::Lane(frame)))
            }
        }
    }

    pub(super) fn send(&mut self, frame: ChannelFrame) -> Result<Bytes, ChannelError> {
        if !self.writable() {
            return Err(ChannelError::InvalidFrame);
        }
        match frame {
            ChannelFrame::CutOver => self.seal(&[ChannelKind::CutOver as u8]),
            ChannelFrame::Lane(frame) => {
                let mut message = BytesMut::new();
                FrameCodec.encode(frame, &mut message)?;
                self.seal(&message)
            }
        }
    }

    fn seal(&mut self, message: &[u8]) -> Result<Bytes, ChannelError> {
        if message.len() > CHANNEL_MESSAGE_BYTES - CHANNEL_TAG_BYTES {
            return Err(ChannelError::InvalidFrame);
        }
        let mut sealed = BytesMut::zeroed(message.len() + CHANNEL_TAG_BYTES);
        let length = self.current.write_message(message, &mut sealed)?;
        sealed.truncate(length);
        Ok(sealed.freeze())
    }
}
