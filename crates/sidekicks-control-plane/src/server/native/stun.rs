//! The direct path asks the same relay for its own observed UDP mapping.
//! No credentials, alternate destinations or relay allocations are accepted.

use std::net::SocketAddr;

use stun_types::attribute::{Attribute as _, XorMappedAddress};
use stun_types::message::{
    BINDING, Message, MessageClass, MessageHeader, MessageWrite, MessageWriteExt as _,
    MessageWriteVec,
};
use tokio::net::UdpSocket;

use super::Result;
use super::source_limit::SourceLimit;

/// One extra byte distinguishes an oversized, truncated datagram from a full request.
const REQUEST_LIMIT: usize = 1200;

/// Only answer the source of the request. Failure to deliver one datagram
/// does not affect the next caller. A listener failure reaches the host.
pub(super) async fn serve(socket: UdpSocket, limits: SourceLimit) -> Result<()> {
    let mut buffer = [0; REQUEST_LIMIT + 1];
    loop {
        let (len, peer) = socket.recv_from(&mut buffer).await?;
        if len <= REQUEST_LIMIT
            && peer.port() != 0
            && limits.admit(peer.ip().to_canonical())
            && let Some(reply) = binding(&buffer[..len], peer)
        {
            let _sent = socket.send_to(&reply, peer).await;
        }
    }
}

/// Require a whole binding request, including its magic cookie. Preserve the
/// transaction id and return only the address observed by this socket.
fn binding(bytes: &[u8], peer: SocketAddr) -> Option<Vec<u8>> {
    let header = MessageHeader::from_bytes(bytes).ok()?;
    if bytes.len() != MessageHeader::LENGTH + usize::from(header.data_length()) {
        return None;
    }
    let request = Message::from_bytes(bytes).ok()?;
    if !request.has_class(MessageClass::Request)
        || !request.has_method(BINDING)
        || request
            .iter_attributes()
            .any(|(_, attribute)| attribute.get_type().comprehension_required())
    {
        return None;
    }
    let observed = SocketAddr::new(peer.ip().to_canonical(), peer.port());
    let mapped = XorMappedAddress::new(observed, request.transaction_id());
    let mut response = Message::builder_success(&request, MessageWriteVec::new());
    response.add_attribute(&mapped).ok()?;
    Some(response.finish())
}
