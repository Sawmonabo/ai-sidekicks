//! The relay supplies one STUN authority. Discover at most one mapping per address family
//! from the actual peer sockets. A failure here leaves host candidates available.

use std::future::pending;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use futures::future::BoxFuture;
use stun_types::attribute::XorMappedAddress;
use stun_types::message::{
    BINDING, Message, MessageClass, MessageHeader, MessageType, MessageWrite, MessageWriteVec,
    TransactionId,
};
use tokio::net::lookup_host;
use tokio::time::{Instant, sleep_until};

use super::sockets::Datagram;

// RFC 8489 section 6.2.1, in multiples of the initial retransmission timeout. The final
// interval is the response window after the seventh transmission.
const INTERVALS: [u32; 7] = [1, 2, 4, 8, 16, 32, 16];
const INITIAL_TIMEOUT: Duration = Duration::from_millis(500);

/// DNS and the transactions belong to the current sockets and network reading.
pub(super) struct Discovery {
    lookup: Option<BoxFuture<'static, io::Result<Vec<Transaction>>>>,
    requests: Vec<Transaction>,
}

struct Transaction {
    server: SocketAddr,
    id: TransactionId,
    data: Vec<u8>,
    next: Instant,
    sent: usize,
}

impl Discovery {
    /// Start a new discovery. The peer can continue ICE while DNS is outstanding.
    pub(super) fn new(authority: String) -> Self {
        Self {
            lookup: Some(Box::pin(resolve(authority))),
            requests: Vec::new(),
        }
    }

    /// Return the next due request. Canceling this wait preserves the DNS lookup and schedule.
    pub(super) async fn next(&mut self) -> io::Result<(SocketAddr, Vec<u8>)> {
        if let Some(lookup) = &mut self.lookup {
            let result = lookup.await;
            self.lookup = None;
            self.requests = result?;
        }
        loop {
            let Some((index, request)) = self
                .requests
                .iter_mut()
                .enumerate()
                .min_by_key(|(_, request)| request.next)
            else {
                return pending().await;
            };
            sleep_until(request.next).await;
            if let Some(&factor) = INTERVALS.get(request.sent) {
                request.next = Instant::now() + INITIAL_TIMEOUT * factor;
                request.sent += 1;
                return Ok((request.server, request.data.clone()));
            }
            self.requests.swap_remove(index);
        }
    }

    /// Consume one matching reply, keeping the socket's actual destination as the base.
    pub(super) fn reply(&mut self, packet: &Datagram<'_>) -> Option<SocketAddr> {
        let index = self
            .requests
            .iter()
            .position(|request| request.sent != 0 && request.server == packet.remote)?;
        let request = &self.requests[index];
        let header = MessageHeader::from_bytes(packet.data).ok()?;
        if header.transaction_id() != request.id
            || header.get_type() != MessageType::from_class_method(MessageClass::Success, BINDING)
            || packet.data.len() != MessageHeader::LENGTH + usize::from(header.data_length())
            || (request.sent == INTERVALS.len() && Instant::now() >= request.next)
        {
            return None;
        }
        let message = Message::from_bytes(packet.data).ok()?;
        let mapped = message
            .attribute::<XorMappedAddress>()
            .ok()?
            .addr(request.id);
        if mapped.is_ipv4() != packet.local.is_ipv4() || mapped.port() == 0 {
            return None;
        }
        self.requests.swap_remove(index);
        Some(mapped)
    }
}

async fn resolve(authority: String) -> io::Result<Vec<Transaction>> {
    let mut requests = Vec::with_capacity(2);
    for server in lookup_host(authority).await? {
        if requests
            .iter()
            .any(|other: &Transaction| other.server.is_ipv4() == server.is_ipv4())
        {
            continue;
        }
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        let id = TransactionId::from(u128::from_be_bytes(random));
        let data = Message::builder(
            MessageType::from_class_method(MessageClass::Request, BINDING),
            id,
            MessageWriteVec::new(),
        )
        .finish();
        requests.push(Transaction {
            server,
            id,
            data,
            next: Instant::now(),
            sent: 0,
        });
        if requests.len() == 2 {
            break;
        }
    }
    Ok(requests)
}
