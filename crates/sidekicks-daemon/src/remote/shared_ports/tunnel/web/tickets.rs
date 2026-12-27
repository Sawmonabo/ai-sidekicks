//! The issuing channel supplies the device identity. The TLS connection supplies
//! only a bearer value, which cannot select another host, port, share or grant.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};

use secrecy::{ExposeSecret as _, SecretString};
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::framing::incoming::MAX_OPEN_LANES;
use sidekicks_contracts::preview::port::{PREVIEW_PORT_TICKET_BYTES, PreviewPortPath};
use sidekicks_contracts::wire::integer::Port;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_ipc::stream::subscriptions::subscription_limit_reached;
use sidekicks_std::mutex_lock::lock;
use subtle::ConstantTimeEq as _;

use super::{Authority, SharedPort};

const LIFETIME: Duration = Duration::from_secs(60);

/// Pending tickets and browser sessions belong to one listening grant.
#[derive(Default)]
pub(in super::super) struct Tickets {
    by_device: Mutex<HashMap<(Port, PeerId), Access>>,
}

struct Access {
    share: Weak<SharedPort>,
    host: String,
    authority: Authority,
    pending: Vec<Ticket>,
    // All tabs of this device for this share use the same session cookie.
    cookie: Option<SecretString>,
}

struct Ticket {
    digest: blake3::Hash,
    path: Option<PreviewPortPath>,
    issued: Instant,
    wall: SystemTime,
}

impl Ticket {
    // A clock step back must not extend a ticket. On platforms where sleep
    // suspends the monotonic clock, time asleep counts too.
    fn current(&self) -> bool {
        self.issued.elapsed() < LIFETIME && self.wall.elapsed().is_ok_and(|age| age < LIFETIME)
    }
}

impl Access {
    fn matches(&self, shared: &Arc<SharedPort>, host: &str) -> bool {
        self.host == host
            && self.share.ptr_eq(&Arc::downgrade(shared))
            && !shared.closed.is_cancelled()
            && self.authority.active()
    }
}

impl Tickets {
    pub(super) fn issue(
        &self,
        shared: &Arc<SharedPort>,
        host: &str,
        authority: Authority,
        path: Option<PreviewPortPath>,
    ) -> Result<SecretString, HandlerError> {
        let token = random()?;
        let mut entries = lock(&self.by_device);
        let mut outstanding = 0;
        entries.retain(|(_, device), access| {
            if !access.authority.active()
                || access
                    .share
                    .upgrade()
                    .is_none_or(|grant| grant.closed.is_cancelled())
            {
                return false;
            }
            access.pending.retain(Ticket::current);
            if device == authority.peer.id() {
                outstanding += access.pending.len();
            }
            access.cookie.is_some() || !access.pending.is_empty()
        });
        if outstanding >= MAX_OPEN_LANES {
            return Err(subscription_limit_reached().into());
        }
        let key = (shared.port, authority.peer.id().clone());
        let access = entries.entry(key).or_insert_with(|| Access {
            share: Arc::downgrade(shared),
            host: host.to_owned(),
            authority,
            pending: Vec::new(),
            cookie: None,
        });
        if !access.matches(shared, host) {
            return Err(super::closed());
        }
        access.pending.push(Ticket {
            path,
            digest: blake3::hash(token.expose_secret().as_bytes()),
            issued: Instant::now(),
            wall: SystemTime::now(),
        });
        Ok(token)
    }

    // Consume under the same lock that makes the cookie visible. Never use
    // the ticket itself as a cookie, even on the first opening.
    pub(super) fn redeem(
        &self,
        shared: &Arc<SharedPort>,
        host: &str,
        token: &str,
    ) -> Option<(SecretString, Option<PreviewPortPath>)> {
        let digest = blake3::hash(token.as_bytes());
        let mut entries = lock(&self.by_device);
        for access in entries
            .values_mut()
            .filter(|entry| entry.matches(shared, host))
        {
            if let Some(index) = access
                .pending
                .iter()
                .position(|ticket| bool::from(ticket.digest.as_bytes().ct_eq(digest.as_bytes())))
            {
                let ticket = access.pending.swap_remove(index);
                if !ticket.current() {
                    return None;
                }
                if access.cookie.is_none() {
                    access.cookie = Some(random().ok()?);
                }
                return Some((access.cookie.clone()?, ticket.path));
            }
        }
        None
    }

    pub(super) fn authorize(
        &self,
        shared: &Arc<SharedPort>,
        host: &str,
        cookie: &str,
    ) -> Option<Authority> {
        lock(&self.by_device).values().find_map(|access| {
            let expected = access.cookie.as_ref()?.expose_secret().as_bytes();
            (bool::from(expected.ct_eq(cookie.as_bytes())) && access.matches(shared, host))
                .then(|| access.authority.clone())
        })
    }
}

fn random() -> Result<SecretString, HandlerError> {
    let mut bytes = [0; PREVIEW_PORT_TICKET_BYTES];
    getrandom::fill(&mut bytes).map_err(|error| HandlerError::Internal(Box::new(error)))?;
    Ok(base16ct::lower::encode_string(&bytes).into())
}
