//! Authoritative DNS for the single delegated relay domain. Admission precedes
//! Hickory decoding, including its error path. There is no upstream resolver.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use hickory_server::net::xfer::Protocol;
use hickory_server::proto::op::{LowerQuery, MessageType, Metadata, OpCode, ResponseCode};
use hickory_server::proto::rr::rdata::{NS, SOA, TXT};
use hickory_server::proto::rr::{DNSClass, Name, RData, Record, RecordType};
use hickory_server::proto::serialize::binary::BinEncoder;
use hickory_server::server::Request;
use hickory_server::zone_handler::MessageResponseBuilder;
use sidekicks_contracts::machine::zone::{CHALLENGE_PREFIX, MachineZone, is_machine_label};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::source_limit::SourceLimit;
use super::{Deployment, Result, Store};
use crate::account::challenge;
use crate::account_store::{AccountStoreError, SharedAccountStore as _};
use crate::rate_limit::limiter::read_wall_clock;

/// These records fit a single ordinary question and response. No transfers or updates.
const MAX_QUERY: usize = 4096;
/// Keep room for UDP and the account service even with slow TCP clients.
const MAX_TCP: usize = 48;
/// An idle socket or a partial question cannot hold a slot indefinitely.
const TCP_IDLE: Duration = Duration::from_secs(5);
/// Keep negative answers, address changes and new TXT proofs fresh.
const TTL: u32 = 15;

/// Both sockets share one authority and source budget.
pub(super) struct Listeners {
    udp: UdpSocket,
    tcp: TcpListener,
    authority: Arc<Authority>,
}

struct Authority {
    store: Store,
    limit: SourceLimit,
    zone: Name,
    soa: Record,
    servers: [Name; 2],
    addresses: Vec<IpAddr>,
}

/// Open both transports before publishing readiness. Without an explicit delegation,
/// neither the listener nor the update method is available.
pub(super) async fn bind(config: &Deployment, store: Store) -> Result<Option<Listeners>> {
    let Some(bind) = config.dns_bind() else {
        return Ok(None);
    };
    let domain = MachineZone::relay_domain(&config.host).ok_or("Invalid DNS delegation.")?;
    let zone = Name::from_ascii(format!("{domain}."))?;
    let servers = [zone.prepend_label("ns1")?, zone.prepend_label("ns2")?];
    let soa = SOA::new(
        servers[0].clone(),
        zone.prepend_label("hostmaster")?,
        1,
        300,
        60,
        86_400,
        TTL,
    );
    Ok(Some(Listeners {
        udp: UdpSocket::bind(bind).await?,
        tcp: TcpListener::bind(bind).await?,
        authority: Arc::new(Authority {
            store,
            limit: SourceLimit::default(),
            soa: Record::from_rdata(zone.clone(), TTL, RData::SOA(soa)),
            zone,
            servers,
            addresses: config.public_addresses.clone(),
        }),
    }))
}

/// Dropping this future closes the sockets and all accepted connections.
pub(super) async fn run(listeners: Option<Listeners>) -> Result<()> {
    let Some(Listeners {
        udp,
        tcp,
        authority,
    }) = listeners
    else {
        return std::future::pending().await;
    };
    tokio::select! {
        result = serve_udp(udp, &authority) => result,
        result = serve_tcp(tcp, &authority) => result,
    }
}

async fn serve_udp(socket: UdpSocket, authority: &Authority) -> Result<()> {
    let mut buffer = [0; MAX_QUERY + 1];
    loop {
        let (size, peer) = socket.recv_from(&mut buffer).await?;
        if size <= MAX_QUERY
            && peer.port() != 0
            && authority.limit.admit(peer.ip())
            && let Some(answer) = authority
                .reply(buffer[..size].to_vec(), peer, Protocol::Udp)
                .await
        {
            let _sent = socket.send_to(&answer, peer).await;
        }
    }
}

async fn serve_tcp(listener: TcpListener, authority: &Arc<Authority>) -> Result<()> {
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            Some(result) = clients.join_next() => result?,
            next = listener.accept(), if clients.len() < MAX_TCP => {
                let (socket, peer) = next?;
                let authority = Arc::clone(authority);
                clients.spawn(async move {
                    let _connection = serve_client(socket, peer, &authority).await;
                });
            }
        }
    }
}

async fn serve_client(
    mut socket: TcpStream,
    peer: SocketAddr,
    authority: &Authority,
) -> io::Result<()> {
    loop {
        let request = timeout(TCP_IDLE, async {
            let size = usize::from(socket.read_u16().await?);
            if size > MAX_QUERY || !authority.limit.admit(peer.ip()) {
                return Ok::<_, io::Error>(None);
            }
            let mut message = vec![0; size];
            socket.read_exact(&mut message).await?;
            Ok(Some(message))
        })
        .await??;
        let Some(request) = request else {
            return Ok(());
        };
        let Some(answer) = authority.reply(request, peer, Protocol::Tcp).await else {
            return Ok(());
        };
        let length = u16::try_from(answer.len()).expect("Hickory limits a message to 65535 bytes");
        timeout(TCP_IDLE, async {
            socket.write_u16(length).await?;
            socket.write_all(&answer).await
        })
        .await??;
    }
}

#[derive(Default)]
struct Records {
    answers: Vec<Record>,
    glue: Vec<Record>,
}

impl Authority {
    async fn reply(&self, bytes: Vec<u8>, peer: SocketAddr, protocol: Protocol) -> Option<Vec<u8>> {
        let request = Request::from_bytes(bytes, peer, protocol).ok()?;
        let info = request.request_info().ok()?;
        if info.metadata.message_type != MessageType::Query {
            return None;
        }
        // Copy the caller's RD bit, with RA always clear. No query can cause recursion.
        let mut metadata = Metadata::response_from_request(info.metadata);
        let records = match self.records(info.query, metadata.op_code).await {
            Ok(records) => records,
            Err(code) => {
                metadata.response_code = code;
                Records::default()
            }
        };
        metadata.authoritative = matches!(
            metadata.response_code,
            ResponseCode::NoError | ResponseCode::NXDomain
        );
        let negative = (metadata.authoritative && records.answers.is_empty()).then_some(&self.soa);
        let response = MessageResponseBuilder::from_message_request(&request).build(
            metadata,
            &records.answers,
            [],
            negative,
            &records.glue,
        );
        let mut encoded = Vec::with_capacity(512);
        let mut encoder = BinEncoder::new(&mut encoded);
        if protocol == Protocol::Udp {
            // No EDNS payload negotiation. Hickory sets TC for a TCP retry on overflow.
            encoder.set_max_size(512);
        }
        response.destructive_emit(&mut encoder).ok()?;
        Some(encoded)
    }

    async fn records(
        &self,
        query: &LowerQuery,
        op: OpCode,
    ) -> std::result::Result<Records, ResponseCode> {
        let name = &query.original().name;
        let kind = query.query_type();
        if op != OpCode::Query
            || query.query_class() != DNSClass::IN
            || matches!(kind, RecordType::AXFR | RecordType::IXFR | RecordType::ANY)
            || !self.zone.zone_of(name)
        {
            return Err(ResponseCode::Refused);
        }
        let mut records = Records::default();
        if name == &self.zone {
            match kind {
                RecordType::SOA => records.answers.push(self.soa.clone()),
                RecordType::NS => {
                    for server in &self.servers {
                        records.answers.push(Record::from_rdata(
                            name.clone(),
                            TTL,
                            RData::NS(NS(server.clone())),
                        ));
                        records.glue.extend(self.address_records(server));
                    }
                }
                _ => self.add_addresses(name, kind, &mut records),
            }
            return Ok(records);
        }
        if self.servers.contains(name) {
            self.add_addresses(name, kind, &mut records);
            return Ok(records);
        }

        // Match DNS labels directly. An escaped dot in a label is never a separator.
        let lower = name.to_lowercase();
        let mut labels = lower.iter().take(
            lower
                .iter()
                .len()
                .checked_sub(self.zone.iter().len())
                .ok_or(ResponseCode::Refused)?,
        );
        let label = labels
            .next_back()
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .filter(|label| is_machine_label(label))
            .ok_or(ResponseCode::NXDomain)?;
        let prefix = labels.next();
        if labels.next().is_some() {
            return Err(ResponseCode::NXDomain);
        }
        let wants_txt = prefix == Some(CHALLENGE_PREFIX.as_bytes()) && kind == RecordType::TXT;
        let label = label.to_owned();
        let proof = self
            .store
            .run_step(move |store| {
                let Some((_, id)) = challenge::enabled_machine(store, &label)? else {
                    return Ok::<_, AccountStoreError>(None);
                };
                Ok(Some(if wants_txt {
                    challenge::proof(store, &id)?
                } else {
                    None
                }))
            })
            .await
            .map_err(|_| ResponseCode::ServFail)?
            .ok_or(ResponseCode::NXDomain)?;

        if let Some(proof) = proof {
            let now = read_wall_clock().map_err(|_| ResponseCode::ServFail)?;
            let seconds = proof.challenge_expires_at - now.as_second();
            if seconds > 0 {
                // A partial last second can be answered but must not be cached.
                let whole = seconds - i64::from(now.subsec_nanosecond() > 0);
                let ttl = u32::try_from(whole).unwrap_or(TTL).min(TTL);
                let txt = TXT::new(vec![proof.challenge_value.as_str().to_owned()]);
                records
                    .answers
                    .push(Record::from_rdata(name.clone(), ttl, RData::TXT(txt)));
            }
        } else if prefix.is_some() && prefix != Some(CHALLENGE_PREFIX.as_bytes()) {
            self.add_addresses(name, kind, &mut records);
        }
        Ok(records)
    }

    fn address_records(&self, name: &Name) -> impl Iterator<Item = Record> {
        self.addresses
            .iter()
            .map(move |ip| Record::from_rdata(name.clone(), TTL, RData::from(*ip)))
    }

    fn add_addresses(&self, name: &Name, kind: RecordType, records: &mut Records) {
        records.answers.extend(
            self.address_records(name)
                .filter(|record| record.record_type() == kind),
        );
    }
}
